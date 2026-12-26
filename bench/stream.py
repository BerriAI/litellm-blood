"""Open-loop benchmark of the lite gateways (the litellm-rust port). Appends one JSON line per run to the raw file.

Usage: bench/stream.py SCENARIO [RAW]    scenarios are listed in SCENARIOS below.

Each run starts a fresh gateway pinned to the first N of GATEWAY_CPUS (default 0-3), with the mock provider
on MOCK_CPUS (6-7) and bin/loadgen on LOAD_CPUS (4-5). Runs of one scenario are shuffled, so the two
gateways and the direct-to-mock baseline are interleaved in random order.
"""
import json, os, random, subprocess, sys, time, urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GATEWAY_CPUS = os.environ.get("GATEWAY_CPUS", "0,1,2,3").split(",")
LOAD_CPUS, MOCK_CPUS = os.environ.get("LOAD_CPUS", "4-5"), os.environ.get("MOCK_CPUS", "6-7")
MIX = "bench/small.json:6,bench/large.json:3,bench/huge.json:1"
SCALE = float(os.environ.get("SCALE", "1"))

# stream: 100 text frames after `delay` ms, `gap` ms apart. rates in requests per second.
SCENARIOS = {
    # 3 s streams (1 s to first token, then 50 tokens/s), about 1,200 in flight
    "latency": dict(stream=True, delay=1000, gap=20, rates=[400], cores=[1, 2, 4], runs=10, seconds=10, warmup=4),
    # instant upstream, rising rate: where does each gateway stop keeping up
    "capacity": dict(stream=True, delay=0, gap=0, rates=[1000, 2000, 3000, 4000, 6000, 8000], cores=[4], runs=3, seconds=6, warmup=2),
    # the two rates where both gateways start to queue, with enough runs to see how often each one does
    "edge": dict(stream=True, delay=0, gap=0, rates=[2500, 3000, 3500], cores=[4], runs=10, seconds=6, warmup=2),
    # 10 s streams, about 4,000 in flight
    "inflight": dict(stream=True, delay=2000, gap=80, rates=[400, 800], cores=[4], runs=3, seconds=15, warmup=11),
    # non-streaming with a 1 s upstream
    "unary": dict(stream=False, delay=1000, gap=0, rates=[150, 1000], cores=[4], runs=3, seconds=10, warmup=3),
    # the same 3 s streams through /v1/responses (OpenAI Responses route, master key only)
    "responses": dict(stream=True, path="/v1/responses", model="gpt-5", delay=1000, gap=20, rates=[400], cores=[4], runs=3, seconds=10, warmup=4),
    # one worker on one core, instant upstream, rising rate: the most one reactor (or tokio worker) carries.
    # Needs more cores than the 8 the cases above ran on, so the mock and the load generator stay ahead:
    # GATEWAY_CPUS=0 LOAD_CPUS=4-9 MOCK_CPUS=10-15 on 16 cores. `direct` runs only at the top rate, and
    # requests time out after 15 s so a run far past the ceiling ends.
    "peak-stream": dict(stream=True, delay=0, gap=0, rates=[1500, 2000, 2500, 3000, 3500, 4000, 4500, 5000], cores=[1], runs=5, seconds=8, warmup=2, direct_rates=[5000], timeout=15),
    "smoke": dict(stream=True, delay=100, gap=2, rates=[200], cores=[4], runs=1, seconds=3, warmup=1),
}

def ensure_huge():
    path = os.path.join(ROOT, "bench/huge.json")
    if not os.path.exists(path):
        body = json.load(open(os.path.join(ROOT, "bench/large.json")))
        body["messages"] = body["messages"] * 8
        json.dump(body, open(path, "w"))

def bodies(stream, model, mix=MIX):
    out = []
    for spec in mix.split(","):
        path, weight = spec.rsplit(":", 1)
        body = json.load(open(os.path.join(ROOT, path)))
        body["model"] = model
        if stream:
            body["stream"] = True
        path = f"/tmp/lite-{model}-{'stream' if stream else 'unary'}-" + os.path.basename(path)
        json.dump(body, open(path, "w"))
        out.append(f"{path}:{weight}")
    return ",".join(out)

def wait_port(port, up=True):
    for _ in range(200):
        try:
            urllib.request.urlopen(f"http://127.0.0.1:{port}/health", timeout=0.2).close()
            alive = True
        except urllib.error.HTTPError:
            alive = True
        except OSError:
            alive = False
        if alive == up:
            return
        time.sleep(0.05)
    raise SystemExit(f"port {port} did not {'open' if up else 'close'}")

def cpu_seconds(pid):
    fields = open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")

def steal_seconds(cpus):
    """CPU time the hypervisor took from these cores (the steal column of /proc/stat)."""
    names = {f"cpu{c}" for c in cpus}
    return sum(int(line.split()[8]) for line in open("/proc/stat") if line.split()[0] in names) / os.sysconf("SC_CLK_TCK")

def rss_mb(pid, field="VmHWM"):
    for line in open(f"/proc/{pid}/status"):
        if line.startswith(field):
            return int(line.split()[1]) / 1024
    return 0

def start_gateway(gw, cores):
    env = {**os.environ, "PORT": "4000", "REACTORS": str(cores), "TOKIO_WORKER_THREADS": str(cores),
           "GATEWAY_CONFIG": os.path.join(ROOT, "config.yaml"), "ANTHROPIC_UPSTREAM_KEY": "ant-up", "OPENAI_UPSTREAM_KEY": "oai-up",
           "PROVIDER_BASE_URL": "http://127.0.0.1:9100", "MCP_UPSTREAM_URL": "http://127.0.0.1:9100/mcp"}
    proc = subprocess.Popen(["taskset", "-c", ",".join(GATEWAY_CPUS[:cores]), f"bin/lite-{gw}"], env=env, cwd=ROOT, stderr=subprocess.DEVNULL)
    wait_port(4000)
    return proc

def stop(proc):
    proc.terminate()
    proc.wait()

def loadgen(url, rate, seconds, warmup, body_spec, timeout=120):
    env = {**os.environ, "URL": url, "RATE": str(rate), "DURATION_S": str(seconds), "WARMUP_S": str(warmup), "BODIES": body_spec, "TIMEOUT_S": str(timeout), "API_KEY": "sk-bench-master"}
    return subprocess.Popen(["taskset", "-c", LOAD_CPUS, "bin/loadgen"], env=env, cwd=ROOT, stdout=subprocess.PIPE)

def one_run(name, sc, gw, cores, rate):
    stream = sc["stream"]
    path = sc.get("path", "/v1/messages")
    proc = None
    if gw == "direct":
        url = "http://127.0.0.1:9100" + path
    else:
        proc = start_gateway(gw, cores)
        url = "http://127.0.0.1:4000" + path
    load = loadgen(url, rate, sc["seconds"], sc["warmup"], bodies(stream, sc.get("model", "claude-sonnet"), sc.get("mix", MIX)), sc.get("timeout", 120))
    time.sleep(sc["warmup"] + 0.05)
    cpu0, steal0 = (cpu_seconds(proc.pid) if proc else 0), steal_seconds(GATEWAY_CPUS[:cores])
    time.sleep(sc["seconds"])
    cpu1, steal1 = (cpu_seconds(proc.pid) if proc else 0), steal_seconds(GATEWAY_CPUS[:cores])
    result = json.loads(load.communicate()[0])
    row = {"scenario": name, "gateway": gw, "cores": cores, "rate": rate, **result}
    if proc:
        time.sleep(0.5)
        row.update(cpu_cores=(cpu1 - cpu0) / sc["seconds"], steal_cores=(steal1 - steal0) / sc["seconds"], rss_mb=rss_mb(proc.pid), threads=len(os.listdir(f"/proc/{proc.pid}/task")))
        stop(proc)
        wait_port(4000, up=False)
    return row

def main():
    name = sys.argv[1]
    raw = sys.argv[2] if len(sys.argv) > 2 else os.path.join(ROOT, "bench/results.jsonl")
    sc = dict(SCENARIOS[name])
    ensure_huge()
    frames = "100"
    mock = subprocess.Popen(["taskset", "-c", MOCK_CPUS, "bin/mock-provider"], cwd=ROOT,
                            env={**os.environ, "PORT": "9100", "DELAY_MS": str(sc["delay"]), "CHUNK_GAP_MS": str(sc["gap"]), "STREAM_CHUNKS": frames})
    time.sleep(0.5)
    plan = [(gw, cores, int(rate * SCALE)) for gw in ("blood", "rust") for cores in sc["cores"] for rate in sc["rates"] for _ in range(sc["runs"])]
    plan += [("direct", 0, int(rate * SCALE)) for rate in sc.get("direct_rates", sc["rates"]) for _ in range(sc["runs"])]
    random.Random(name).shuffle(plan)
    try:
        with open(raw, "a") as out:
            for i, (gw, cores, rate) in enumerate(plan):
                row = one_run(name, sc, gw, cores, rate)
                out.write(json.dumps(row) + "\n")
                out.flush()
                print(f"{i + 1}/{len(plan)} {gw} {cores}c {rate}/s ok={row['ok']} err={row['errors']} ttfb p50={row['first_byte_ms']['p50']:.1f} p99={row['first_byte_ms']['p99']:.1f} total p50={row['total_ms']['p50']:.1f} p99={row['total_ms']['p99']:.1f} cpu={row.get('cpu_cores', 0):.2f} steal={row.get('steal_cores', 0):.2f} rss={row.get('rss_mb', 0):.0f}", flush=True)
    finally:
        stop(mock)

main()
