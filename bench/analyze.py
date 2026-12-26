"""Summarizes bench/results.jsonl: per-case medians with ranges, and a bootstrap 95% interval on Blood minus Rust.

Latencies in the second table are what the gateway added: the run's percentile minus the median of the same
percentile measured straight against the mock at the same rate.

Usage: bench/analyze.py [RAW]
"""
import json, os, random, statistics, sys
from collections import defaultdict

raw = sys.argv[1] if len(sys.argv) > 1 else os.path.join(os.path.dirname(os.path.abspath(__file__)), "results.jsonl")
cases = defaultdict(list)
for line in open(raw):
    row = json.loads(line)
    cases[(row["scenario"], row["rate"], row["cores"], row["gateway"])].append(row)

METRICS = {
    "ttfb p50": lambda r: r["first_byte_ms"]["p50"],
    "ttfb p99": lambda r: r["first_byte_ms"]["p99"],
    "ttfb p99.9": lambda r: r["first_byte_ms"]["p999"],
    "total p50": lambda r: r["total_ms"]["p50"],
    "total p99": lambda r: r["total_ms"]["p99"],
    "total p99.9": lambda r: r["total_ms"]["p999"],
    "cpu ms/req": lambda r: r.get("cpu_cores", 0) * 1000 / r["rate"],
    "rss MB": lambda r: r.get("rss_mb", 0),
}

def spread(values):
    return f"{statistics.median(values):.1f} ({min(values):.1f} to {max(values):.1f})"

def interval(blood, rust, rounds=10000):
    """Bootstrap 95% interval on the difference of medians, Blood minus Rust."""
    rng = random.Random(0)
    diffs = sorted(statistics.median(rng.choices(blood, k=len(blood))) - statistics.median(rng.choices(rust, k=len(rust))) for _ in range(rounds))
    return diffs[int(rounds * 0.025)], diffs[int(rounds * 0.975)]

print("| scenario | rate/s | cores | gateway | runs | sent | errors+dropped | log lines = ok | " + " | ".join(METRICS) + " |")
print("|---|---|---|---|---|---|---|---|" + "---|" * len(METRICS))
for (scenario, rate, cores, gateway), rows in sorted(cases.items(), key=lambda kv: (kv[0][0], kv[0][1], kv[0][2], kv[0][3])):
    bad = sum(r["errors"] + r["dropped"] for r in rows)
    logged = "n/a" if gateway == "direct" else ("yes" if all(r["log_success"] >= r["ok"] for r in rows) else "NO")
    print(f"| {scenario} | {rate} | {cores or '-'} | {gateway} | {len(rows)} | {sum(r['scheduled'] for r in rows)} | {bad} | {logged} | " + " | ".join(spread([m(r) for r in rows]) for m in METRICS.values()) + " |")

print("\n| scenario | rate/s | cores | metric (latencies are added ms over direct) | Blood | Rust | Blood minus Rust (95% interval) | relative | verdict |")
print("|---|---|---|---|---|---|---|---|---|")
for (scenario, rate, cores, gateway), blood in sorted(cases.items()):
    rust = cases.get((scenario, rate, cores, "rust"))
    if gateway != "blood" or not rust or min(len(blood), len(rust)) < 3:
        continue
    direct = cases.get((scenario, rate, 0, "direct"), [])
    for name, metric in METRICS.items():
        base = statistics.median(metric(x) for x in direct) if direct and name.startswith(("ttfb", "total")) else 0
        b, r = [metric(x) - base for x in blood], [metric(x) - base for x in rust]
        lo, hi = interval(b, r)
        mb, mr = statistics.median(b), statistics.median(r)
        rel = (mb - mr) / mr * 100 if mr else 0
        verdict = "no difference shown" if lo <= 0 <= hi or abs(rel) < 10 else ("Blood" if hi < 0 else "Rust")
        print(f"| {scenario} | {rate} | {cores} | {name} | {mb:.1f} | {mr:.1f} | {lo:+.1f} to {hi:+.1f} | {rel:+.0f}% | {verdict} |")
