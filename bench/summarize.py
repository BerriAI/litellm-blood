"""Turns the per-run rows bench/run.sh writes into one Markdown row per case, with the median and range over runs."""
import statistics
import sys
from collections import defaultdict

cases = defaultdict(list)
for line in open(sys.argv[1]):
    delay, body, conns, gateway, threads, *numbers = line.split()
    cases[(delay, body, conns, gateway, threads)].append([float(n) for n in numbers])

print("| upstream delay | body | conns | gateway | runs | req/s median (min to max) | spread | p50 ms | p90 ms | p99 ms | worst max ms | errors | peak RSS MB | cores used |")
print("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|")
for (delay, body, conns, gateway, threads), runs in cases.items():
    rps, p50, p90, p99, worst, errors, rss, cores = zip(*runs)
    mid = statistics.median(rps)
    print(
        f"| {delay} ms | {body} | {conns} | {gateway} ({threads} threads) | {len(runs)} "
        f"| {mid:.0f} ({min(rps):.0f} to {max(rps):.0f}) | {(max(rps) - min(rps)) / mid * 100:.0f}% "
        f"| {statistics.median(p50):.1f} | {statistics.median(p90):.1f} | {statistics.median(p99):.1f} | {max(worst):.0f} "
        f"| {sum(errors):.0f} | {max(rss):.0f} | {statistics.median(cores):.2f} |"
    )
