"""Open-loop benchmark of both gateways. Appends one JSON line per run to the raw file.

Usage: bench/stream.py SCENARIO [RAW]    scenarios are listed in SCENARIOS below.

Each run starts a fresh gateway pinned to the first N of GATEWAY_CPUS (default 0-3), with the mock Bedrock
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
    "edge": dict(stream=True, delay=0, gap=0, rates=[6000, 8000], cores=[4], runs=10, seconds=6, warmup=2),
    # 10 s streams, about 4,000 in flight
    "inflight": dict(stream=True, delay=2000, gap=80, rates=[400, 800], cores=[4], runs=3, seconds=15, warmup=11),
    # non-streaming with a 1 s upstream. Blood holds a worker thread per unary call, so it gets 190 of them.
    "unary": dict(blood_workers=190, stream=False, delay=1000, gap=0, rates=[150, 1000], cores=[4], runs=3, seconds=10, warmup=3),
    "smoke": dict(stream=True, delay=100, gap=2, rates=[200], cores=[4], runs=1, seconds=3, warmup=1),
}

def ensure_huge():
    path = os.path.join(ROOT, "bench/huge.json")
    if not os.path.exists(path):
        body = json.load(open(os.path.join(ROOT, "bench/large.json")))
        body["messages"] = body["messages"] * 8
        json.dump(body, open(path, "w"))

def bodies(stream):
    out = []
    for spec in MIX.split(","):
        path, weight = spec.rsplit(":", 1)
        if stream:
            body = json.load(open(os.path.join(ROOT, path)))
            body["stream"] = True
            path = "/tmp/bench-stream-" + os.path.basename(path)
            json.dump(body, open(path, "w"))
        out.append(f"{path}:{weight}")
    return ",".join(out)

def wait_port(port, up=True):
    for _ in range(200):
        try:
            urllib.request.urlopen(f"http://127.0.0.1:{port}/healthz", timeout=0.2).close()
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

def rss_mb(pid, field="VmHWM"):
    for line in open(f"/proc/{pid}/status"):
        if line.startswith(field):
            return int(line.split()[1]) / 1024
    return 0

def start_gateway(gw, cores, log, workers):
    env = {**os.environ, "PORT": "8080", "WORKERS": str(workers), "REACTORS": str(cores), "LOG_FILE": log, "GATEWAY_CONFIG": os.path.join(ROOT, "config.json"),
           "BEDROCK_BASE_URL": "http://127.0.0.1:9000", "AWS_ACCESS_KEY_ID": "AKIDBENCH", "AWS_SECRET_ACCESS_KEY": "bench-secret", "AWS_REGION": "us-east-1"}
    open(log, "w").close()
    proc = subprocess.Popen(["taskset", "-c", ",".join(GATEWAY_CPUS[:cores]), f"bin/gateway-{gw}"], env=env, cwd=ROOT, stderr=subprocess.DEVNULL)
    wait_port(8080)
    return proc

def stop(proc):
    proc.terminate()
    proc.wait()

def loadgen(url, rate, seconds, warmup, body_spec):
    env = {**os.environ, "URL": url, "RATE": str(rate), "DURATION_S": str(seconds), "WARMUP_S": str(warmup), "BODIES": body_spec, "TIMEOUT_S": "120"}
    return subprocess.Popen(["taskset", "-c", LOAD_CPUS, "bin/loadgen"], env=env, cwd=ROOT, stdout=subprocess.PIPE)

def check_log(log, ok):
    """Log lines and spend must account for every successful request."""
    lines = [json.loads(line) for line in open(log)]
    good = [l for l in lines if l["status"] == "success"]
    return {"log_lines": len(lines), "log_success": len(good), "log_cost": sum(l["response_cost"] for l in good)}

def one_run(name, sc, gw, cores, rate):
    stream = sc["stream"]
    log = f"/tmp/bench-{gw}.jsonl"
    proc = None
    if gw == "direct":
        url = "http://127.0.0.1:9000/model/m/" + ("converse-stream" if stream else "converse")
    else:
        proc = start_gateway(gw, cores, log, max(1, sc.get("blood_workers", cores) // cores) if gw == "blood" else cores)
        url = "http://127.0.0.1:8080/v1/messages"
    load = loadgen(url, rate, sc["seconds"], sc["warmup"], bodies(stream))
    time.sleep(sc["warmup"] + 0.05)
    cpu0 = cpu_seconds(proc.pid) if proc else 0
    time.sleep(sc["seconds"])
    cpu1 = cpu_seconds(proc.pid) if proc else 0
    result = json.loads(load.communicate()[0])
    row = {"scenario": name, "gateway": gw, "cores": cores, "rate": rate, **result}
    if proc:
        time.sleep(0.5)
        row.update(cpu_cores=(cpu1 - cpu0) / sc["seconds"], rss_mb=rss_mb(proc.pid), **check_log(log, result["ok"]))
        stop(proc)
        wait_port(8080, up=False)
    return row

def main():
    name = sys.argv[1]
    raw = sys.argv[2] if len(sys.argv) > 2 else os.path.join(ROOT, "bench/results.jsonl")
    sc = dict(SCENARIOS[name])
    ensure_huge()
    frames = "100"
    mock = subprocess.Popen(["taskset", "-c", MOCK_CPUS, "bin/mock-bedrock"], cwd=ROOT,
                            env={**os.environ, "PORT": "9000", "DELAY_MS": str(sc["delay"]), "CHUNK_GAP_MS": str(sc["gap"]), "STREAM_CHUNKS": frames})
    time.sleep(0.5)
    plan = [(gw, cores, int(rate * SCALE)) for gw in ("blood", "rust") for cores in sc["cores"] for rate in sc["rates"] for _ in range(sc["runs"])]
    plan += [("direct", 0, int(rate * SCALE)) for rate in sc["rates"] for _ in range(sc["runs"])]
    random.Random(name).shuffle(plan)
    try:
        with open(raw, "a") as out:
            for i, (gw, cores, rate) in enumerate(plan):
                row = one_run(name, sc, gw, cores, rate)
                out.write(json.dumps(row) + "\n")
                out.flush()
                print(f"{i + 1}/{len(plan)} {gw} {cores}c {rate}/s ok={row['ok']} err={row['errors']} ttfb p50={row['first_byte_ms']['p50']:.1f} p99={row['first_byte_ms']['p99']:.1f} total p50={row['total_ms']['p50']:.1f} p99={row['total_ms']['p99']:.1f} cpu={row.get('cpu_cores', 0):.2f} rss={row.get('rss_mb', 0):.0f}", flush=True)
    finally:
        stop(mock)

main()
