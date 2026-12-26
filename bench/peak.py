"""Summarizes bench/peak.jsonl (the `peak-stream` case of stream.py): per gateway and rate, how many runs held.

A run holds its rate when no request failed or was dropped and total p99 stayed under 1 s. `quiet` counts only
the runs where the hypervisor took under 10% of the gateway's core (steal), which is what the peak is read from.

Usage: bench/peak.py [RAW]
"""
import json, os, statistics, sys
from collections import defaultdict

raw = sys.argv[1] if len(sys.argv) > 1 else os.path.join(os.path.dirname(os.path.abspath(__file__)), "peak.jsonl")
cases = defaultdict(list)
for line in open(raw):
    row = json.loads(line)
    cases[(row["gateway"], row["rate"])].append(row)

def held(row):
    return row["errors"] + row["dropped"] == 0 and row["total_ms"]["p99"] < 1000

print("| gateway | rate/s | runs | held | quiet runs | quiet held | cpu ms/req (held) | total p99 ms, quiet runs |")
print("|---|---|---|---|---|---|---|---|")
for (gateway, rate), rows in sorted(cases.items()):
    quiet = [r for r in rows if r.get("steal_cores", 0) < 0.10]
    cpu = [r["cpu_cores"] * 1000 / rate for r in rows if held(r) and "cpu_cores" in r]
    print(f"| {gateway} | {rate:.0f} | {len(rows)} | {sum(map(held, rows))} | {len(quiet)} | {sum(map(held, quiet))} | "
          f"{statistics.median(cpu):.2f} |" if cpu else f"| {gateway} | {rate:.0f} | {len(rows)} | {sum(map(held, rows))} | {len(quiet)} | {sum(map(held, quiet))} | - |",
          ", ".join(f"{r['total_ms']['p99']:.0f}" for r in quiet) or "-", "|")
