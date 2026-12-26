# Benchmark: litellm-rust gateway core, Blood vs Rust

Measured 2026-12-26 on one 8 core Intel Xeon VM (31 GB), Blood 0.0.23, Rust release build (fat LTO, one
codegen unit, mimalloc), both gateways built by `gateway/build.sh`. The upstream is `bin/mock-provider` on
loopback over plain HTTP, so these numbers say nothing about TLS or a real provider.

## Method

The method is the one in the root README and `bench/RESULTS.md`:

- Same cores for both: the gateway is pinned to 1, 2 or 4 cores with `taskset`; Blood runs one reactor per
  core (`REACTORS`), Rust one tokio worker per core (`TOKIO_WORKER_THREADS`). The mock and the load generator
  are pinned to the other cores.
- `gateway/bench/parity.py` passed 36/36 on the binaries that were benchmarked.
- Open loop: `bin/loadgen` sends at a fixed arrival rate whatever the response time is.
- Runs are interleaved (direct to the mock, Blood, Rust, shuffled per round), 10 runs for the main cases and
  3 for the secondary ones.
- Latency is reported as what the gateway added: the run's percentile minus the median of the same percentile
  measured straight against the mock at the same rate.
- A side wins a metric only when the bootstrap 95% interval on the difference of medians excludes zero and
  the gap is over 10%.
- Bodies are the 7:2:1 mix of small, tool heavy and long context requests from `bench/`.

Raw rows are in `results.jsonl`, the soak in `soak.json`. `analyze.py` prints the full tables (every
percentile, ranges, error counts); the tables below are cut from its output.

No request failed or was dropped in any run reported below.

## Verdict

- **Memory: Blood.** 66% to 85% less resident memory in every case (74 MB against 402 MB at 400 streams/s
  on 4 cores; 22.9 MB against 131.7 MB at the end of the 10 minute soak).
- **CPU: split.** With a paced stream (20 ms between chunks) Rust used less CPU per request: 3.3 ms against
  4.3 ms on 4 cores, 2.9 ms against 5.2 ms with 10 second streams. With an instant upstream Blood used less:
  0.5 ms against 1.2 ms per request at 1,000 to 3,000 requests/s.
- **Latency: no winner on 4 cores for streaming.** Added time to first byte and added total time show no
  difference at 400 streams/s on 4 cores, on `/v1/messages` and on `/v1/responses`. On 1 core Rust wins time
  to first byte clearly (3 ms added against 57 ms): Blood needs the whole core at that rate (2.5 ms CPU per
  request at 400/s). On 2 cores Rust wins p50 by about 3 ms. Non-streaming at 1,000 requests/s goes to Blood
  at p99 (3 ms added against 20 ms).
- **Capacity: no winner shown.** Over 10 runs each at 2,500, 3,000 and 3,500 requests/s neither side's
  latency was distinguishable. The harness itself runs out near there (see Limits), so this benchmark does not
  find either gateway's ceiling.

## Streaming and non-streaming with a 1 second upstream: added latency (ms)

`latency`: `/v1/messages` streaming, 400/s, 100 chunks 20 ms apart, 10 runs per core count. `responses`: the
same on `/v1/responses`, 3 runs. `inflight`: 2 second upstream, 100 chunks 80 ms apart (about 4,200 and 8,400
streams open at once), 3 runs. `unary`: non-streaming, 3 runs.

| scenario | rate/s | cores | metric | Blood | Rust | Blood minus Rust (95% interval) | verdict |
|---|---|---|---|---|---|---|---|
| inflight | 400 | 4 | ttfb p50 | 0.8 | 0.4 | -0.2 to +0.7 | no difference shown |
| inflight | 400 | 4 | ttfb p99 | 17.4 | 3.2 | -53.4 to +27.3 | no difference shown |
| inflight | 400 | 4 | total p99 | 33.2 | -9.6 | -236.4 to +76.3 | no difference shown |
| inflight | 800 | 4 | ttfb p50 | 2.6 | 0.3 | +1.4 to +6.7 | Rust |
| inflight | 800 | 4 | ttfb p99 | -16.6 | -23.3 | -16.7 to +85.1 | no difference shown |
| inflight | 800 | 4 | total p99 | -114.8 | -68.0 | -93.4 to +420.4 | no difference shown |
| latency | 400 | 1 | ttfb p50 | 56.9 | 3.0 | +48.3 to +74.5 | Rust |
| latency | 400 | 1 | ttfb p99 | 105.2 | 21.1 | -80.8 to +166.1 | no difference shown |
| latency | 400 | 1 | total p99 | -33.9 | -45.4 | -215.9 to +189.2 | no difference shown |
| latency | 400 | 2 | ttfb p50 | 3.1 | 0.3 | +0.2 to +6.8 | Rust |
| latency | 400 | 2 | ttfb p99 | 20.0 | -4.2 | -3.6 to +38.9 | no difference shown |
| latency | 400 | 2 | total p99 | -26.1 | -94.1 | -44.1 to +239.2 | no difference shown |
| latency | 400 | 4 | ttfb p50 | -0.3 | 0.5 | -2.4 to +1.7 | no difference shown |
| latency | 400 | 4 | ttfb p99 | -2.4 | 0.2 | -30.3 to +8.7 | no difference shown |
| latency | 400 | 4 | total p99 | -37.4 | -23.7 | -87.6 to +127.0 | no difference shown |
| responses | 400 | 4 | ttfb p50 | 0.3 | -0.0 | -3.1 to +0.8 | no difference shown |
| responses | 400 | 4 | ttfb p99 | 5.0 | 4.5 | -45.0 to +4.9 | no difference shown |
| responses | 400 | 4 | total p99 | -7.2 | -4.3 | -297.9 to +25.4 | no difference shown |
| unary | 150 | 4 | ttfb p50 | 0.4 | 0.4 | -0.0 to +0.3 | no difference shown |
| unary | 150 | 4 | ttfb p99 | 2.7 | 3.4 | -1.8 to +16.2 | no difference shown |
| unary | 150 | 4 | total p99 | 2.7 | 3.4 | -1.8 to +16.2 | no difference shown |
| unary | 1000 | 4 | ttfb p50 | 0.3 | 0.7 | -2.2 to -0.1 | Blood |
| unary | 1000 | 4 | ttfb p99 | 3.0 | 19.6 | -29.3 to -12.3 | Blood |
| unary | 1000 | 4 | total p99 | 3.0 | 19.6 | -29.1 to -12.5 | Blood |

## The same cases: CPU and memory

| scenario | rate/s | cores | metric | Blood | Rust | Blood minus Rust (95% interval) | verdict |
|---|---|---|---|---|---|---|---|
| inflight | 400 | 4 | cpu ms/req | 5.2 | 2.9 | +1.7 to +2.9 | Rust |
| inflight | 400 | 4 | rss MB | 158.8 | 841.2 | -686.1 to -670.9 | Blood |
| inflight | 800 | 4 | cpu ms/req | 4.4 | 2.7 | +1.5 to +2.0 | Rust |
| inflight | 800 | 4 | rss MB | 302.1 | 1653.9 | -1355.9 to -1336.5 | Blood |
| latency | 400 | 1 | cpu ms/req | 2.5 | 2.1 | +0.3 to +0.5 | Rust |
| latency | 400 | 1 | rss MB | 60.4 | 395.5 | -341.7 to -328.5 | Blood |
| latency | 400 | 2 | cpu ms/req | 3.6 | 2.5 | +0.7 to +1.3 | Rust |
| latency | 400 | 2 | rss MB | 66.1 | 401.1 | -339.1 to -331.0 | Blood |
| latency | 400 | 4 | cpu ms/req | 4.3 | 3.3 | +0.7 to +1.6 | Rust |
| latency | 400 | 4 | rss MB | 74.0 | 401.6 | -335.1 to -324.2 | Blood |
| responses | 400 | 4 | cpu ms/req | 4.2 | 2.8 | -0.0 to +1.7 | no difference shown |
| responses | 400 | 4 | rss MB | 76.0 | 404.7 | -336.4 to -324.9 | Blood |
| unary | 150 | 4 | cpu ms/req | 0.6 | 0.7 | -0.2 to +0.1 | no difference shown |
| unary | 150 | 4 | rss MB | 30.3 | 153.9 | -126.3 to -114.3 | Blood |
| unary | 1000 | 4 | cpu ms/req | 0.5 | 0.6 | -0.3 to +0.0 | no difference shown |
| unary | 1000 | 4 | rss MB | 103.3 | 695.0 | -603.3 to -559.8 | Blood |

## Instant upstream, 4 cores

Streaming with no upstream delay. `capacity` is 3 runs per rate, `edge` 10 runs per rate.

| scenario | rate/s | cores | metric | Blood | Rust | Blood minus Rust (95% interval) | verdict |
|---|---|---|---|---|---|---|---|
| capacity | 1000 | 4 | ttfb p50 | 0.1 | -0.7 | +0.1 to +1.3 | Rust |
| capacity | 1000 | 4 | ttfb p99 | 3.1 | -1.6 | -2.0 to +8.9 | no difference shown |
| capacity | 1000 | 4 | total p99 | 1.6 | -2.3 | -6.9 to +9.2 | no difference shown |
| capacity | 1000 | 4 | cpu ms/req | 0.7 | 1.6 | -1.1 to -0.7 | Blood |
| capacity | 1000 | 4 | rss MB | 20.3 | 59.4 | -44.3 to -36.2 | Blood |
| capacity | 2000 | 4 | ttfb p50 | 0.5 | -0.0 | +0.2 to +1.9 | Rust |
| capacity | 2000 | 4 | ttfb p99 | 0.6 | 0.5 | -13.8 to +74.1 | no difference shown |
| capacity | 2000 | 4 | total p99 | -0.4 | 22.4 | -53.7 to +98.5 | no difference shown |
| capacity | 2000 | 4 | cpu ms/req | 0.5 | 1.2 | -0.8 to -0.6 | Blood |
| capacity | 2000 | 4 | rss MB | 28.6 | 93.2 | -75.9 to -26.6 | Blood |
| capacity | 3000 | 4 | ttfb p50 | 1.7 | 57.1 | -308.6 to +2.7 | no difference shown |
| capacity | 3000 | 4 | ttfb p99 | 11.6 | 567.5 | -1467.7 to +7.3 | no difference shown |
| capacity | 3000 | 4 | total p99 | 30.8 | 2783.4 | -5649.2 to -247.3 | Blood |
| capacity | 3000 | 4 | cpu ms/req | 0.5 | 1.3 | -0.9 to -0.6 | Blood |
| capacity | 3000 | 4 | rss MB | 37.2 | 1145.0 | -1661.8 to -196.3 | Blood |
| edge | 2500 | 4 | ttfb p50 | 0.4 | -0.2 | -2.9 to +0.9 | no difference shown |
| edge | 2500 | 4 | ttfb p99 | 3.1 | 3.2 | -63.4 to +23.7 | no difference shown |
| edge | 2500 | 4 | total p99 | 1.0 | 9.8 | -483.0 to +9.2 | no difference shown |
| edge | 2500 | 4 | cpu ms/req | 0.5 | 1.2 | -0.9 to -0.5 | Blood |
| edge | 2500 | 4 | rss MB | 21.6 | 85.4 | -232.4 to -53.3 | Blood |
| edge | 3000 | 4 | ttfb p50 | 0.4 | 0.0 | -463.9 to +1.6 | no difference shown |
| edge | 3000 | 4 | ttfb p99 | 4.5 | 1.1 | -1850.4 to +14.2 | no difference shown |
| edge | 3000 | 4 | total p99 | 1.3 | 10.5 | -6586.6 to +29.2 | no difference shown |
| edge | 3000 | 4 | cpu ms/req | 0.4 | 1.1 | -0.9 to -0.5 | Blood |
| edge | 3000 | 4 | rss MB | 29.4 | 109.4 | -1876.6 to -64.1 | Blood |
| edge | 3500 | 4 | ttfb p50 | 51.1 | 112.9 | -770.0 to +327.6 | no difference shown |
| edge | 3500 | 4 | ttfb p99 | 1118.8 | 1097.8 | -5764.2 to +1764.1 | no difference shown |
| edge | 3500 | 4 | total p99 | 2067.6 | 4151.9 | -9109.0 to +2931.5 | no difference shown |
| edge | 3500 | 4 | cpu ms/req | 0.7 | 1.1 | -0.7 to -0.1 | Blood |
| edge | 3500 | 4 | rss MB | 271.6 | 1435.9 | -1911.3 to +217.1 | no difference shown |

In the 3 run `capacity` case at 3,000/s the Rust gateway used all 4 cores in two of three runs and its total
p99 went to seconds; over the 10 `edge` runs at the same rate that did not repeat often enough to show a
difference. Treat it as unstable for Rust at that rate, not as a measured ceiling.

## Soak

`soak.py`: both gateways at once on 2 cores each, 200 streams/s for 10 minutes (1 second upstream, 100 chunks
20 ms apart).

| | Blood | Rust |
|---|---|---|
| requests | 120,000 | 120,000 |
| errors + dropped | 0 | 0 |
| RSS, minute 2 (MB) | 21.1 | 126.3 |
| RSS, last minute (MB) | 22.9 | 131.7 |
| ttfb p50 / p99 (ms) | 1003.2 / 1021.5 | 1002.9 / 1017.2 |
| total p50 / p99 (ms) | 3217.8 / 3431.5 | 3216.2 / 3424.8 |

Neither grew after the first minutes.

## Limits

- The mock and the load generator share this machine. Straight against the mock, with no gateway, runs start
  to go bad at 3,500/s and requests fail at 6,000/s and 8,000/s. The `capacity` rows at 4,000/s and above are
  kept in `results.jsonl` but are not gateway measurements and are not reported here.
- Where the added latency is under about 1 ms the relative gap is large but the difference is inside what
  the direct runs vary by; the verdict column still follows the rule above.
- Plain HTTP on loopback to a mock: no TLS, no real provider, no network.
- One machine, one day. The 3 run cases have wide intervals.
- These gateways cover the routes listed in `gateway/README.md`, not all of litellm-rust. The Rust build here
  is a rewrite of that subset on the same stack (axum, reqwest, tokio), not litellm-rust's own binary.
