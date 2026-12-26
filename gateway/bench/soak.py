"""Soak: both gateways take the same streaming load for MINUTES (default 10) while their memory is sampled.

Usage: gateway/bench/soak.py [OUT]    env: MINUTES=10 RATE=200
Blood runs on cores 0-1 and Rust on cores 2-3 at the same time, each with its own mock and load generator, so
this measures memory growth and errors under load, not latency.
"""
import json, os, subprocess, sys, time, urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
MINUTES, RATE = float(os.environ.get("MINUTES", "10")), int(os.environ.get("RATE", "200"))
SIDES = {"blood": ("0,1", 4000, 9100), "rust": ("2,3", 4001, 9101)}

def rss_mb(pid):
    for line in open(f"/proc/{pid}/status"):
        if line.startswith("VmRSS"):
            return int(line.split()[1]) / 1024

body = json.load(open(os.path.join(ROOT, "bench/small.json")))
body["stream"] = True
json.dump(body, open("/tmp/bench-stream-small.json", "w"))
large = json.load(open(os.path.join(ROOT, "bench/large.json")))
large["stream"] = True
json.dump(large, open("/tmp/bench-stream-large.json", "w"))

procs, loads = {}, {}
for gw, (cpus, port, mock_port) in SIDES.items():
    mock = subprocess.Popen(["taskset", "-c", "6-7", "bin/mock-provider"], cwd=ROOT, env={**os.environ, "PORT": str(mock_port), "DELAY_MS": "1000", "CHUNK_GAP_MS": "20", "STREAM_CHUNKS": "100"})
    env = {**os.environ, "PORT": str(port), "REACTORS": "2", "TOKIO_WORKER_THREADS": "2", "GATEWAY_CONFIG": os.path.join(ROOT, "gateway/config.yaml"),
           "ANTHROPIC_UPSTREAM_KEY": "ant-up", "OPENAI_UPSTREAM_KEY": "oai-up", "PROVIDER_BASE_URL": f"http://127.0.0.1:{mock_port}", "MCP_UPSTREAM_URL": f"http://127.0.0.1:{mock_port}/mcp"}
    procs[gw] = (subprocess.Popen(["taskset", "-c", cpus, f"bin/lite-{gw}"], cwd=ROOT, env=env, stderr=subprocess.DEVNULL), mock)
time.sleep(1)
for gw, (cpus, port, _) in SIDES.items():
    env = {**os.environ, "URL": f"http://127.0.0.1:{port}/v1/messages", "RATE": str(RATE), "DURATION_S": str(MINUTES * 60), "WARMUP_S": "0",
           "BODIES": "/tmp/bench-stream-small.json:7,/tmp/bench-stream-large.json:3", "TIMEOUT_S": "120", "API_KEY": "sk-bench-master"}
    loads[gw] = subprocess.Popen(["taskset", "-c", "4-5", "bin/loadgen"], cwd=ROOT, env=env, stdout=subprocess.PIPE)

samples = {gw: [] for gw in SIDES}
while any(load.poll() is None for load in loads.values()):
    time.sleep(10)
    for gw in SIDES:
        samples[gw].append(round(rss_mb(procs[gw][0].pid), 1))
time.sleep(1)
report = {}
for gw, (_, port, _) in SIDES.items():
    result = json.loads(loads[gw].communicate()[0])
    rss = samples[gw]
    report[gw] = {"requests": result["scheduled"], "ok": result["ok"], "errors": result["errors"], "dropped": result["dropped"], "peak_in_flight": result["peak_in_flight"],
                  "rss_mb_minute_2": max(rss[6:12]), "rss_mb_last_minute": max(rss[-6:]), "rss_mb_samples": rss,
                  "ttfb_ms": result["first_byte_ms"], "total_ms": result["total_ms"]}
    for proc in procs[gw]:
        proc.terminate()
out = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "gateway/bench/soak.json")
json.dump(report, open(out, "w"), indent=1)
print(json.dumps(report, indent=1))
