# Benchmark: litellm-rust gateway core, Blood vs Rust

Measured 2026-12-26 on one 16 core Intel Xeon VM (63 GB), Blood 0.0.23, Rust release build (fat LTO, one
codegen unit, mimalloc, upstream frames that arrive together coalesced into one write), both gateways built by
`build.sh`. The upstream is `bin/mock-provider` on loopback over plain HTTP, so these numbers say nothing about
TLS or a real provider.

An earlier version of this file was measured on 8 cores with a Rust build that wrote once per upstream frame.
Every case was rerun with the current build; where a verdict changed it is said below.

## Method

- Same cores for both: the gateway is pinned to 1, 2 or 4 cores with `taskset`; Blood runs one reactor per
  core (`REACTORS`), Rust one tokio worker per core (`TOKIO_WORKER_THREADS`). The mock and the load generator
  are pinned to other cores (`GATEWAY_CPUS=0,1,2,3 LOAD_CPUS=4-9 MOCK_CPUS=10-15`; the soak
  uses its own fixed cores).
- `bench/parity.py` passed 36/36 on the binaries that were benchmarked.
- Open loop: `bin/loadgen` sends at a fixed arrival rate whatever the response time is.
- Runs are interleaved (direct to the mock, Blood, Rust, shuffled per round), 10 runs for the main cases and
  3 for the secondary ones.
- Latency is reported as what the gateway added: the run's percentile minus the median of the same percentile
  measured straight against the mock at the same rate.
- A side wins a metric only when the bootstrap 95% interval on the difference of medians excludes zero and
  the gap is over 10%.
- Bodies are the 6:3:1 mix of small, tool heavy and long context requests from `bench/`.

Raw rows are in `results.jsonl`, the soak in `soak.json`. `analyze.py` prints the full tables (every
percentile, ranges, error counts); the tables below are cut from its output.

No request failed or was dropped in any run reported below, except where a table or its text says so
(the peak runs past each gateway's ceiling, and Rust at 8,000/s on 4 cores).

## Verdict

- **Memory: Blood.** 71% to 99% less resident memory in every case (73 MB against 423 MB at 400 streams/s
  on 4 cores).
- **CPU: Blood with an instant upstream, no difference with a paced one.** With an instant upstream Blood
  used 0.4 to 0.5 ms per request against 0.7 to 0.8 ms at 3,000 and 3,500 requests/s over 10 runs each. With
  a paced stream (20 ms between chunks) no difference is shown on 1, 2 or 4 cores (4.0 ms against 3.8 ms on
  4 cores). With 10 second streams at 400/s Rust used less (4.7 ms against 7.1 ms); at 800/s no difference.
  The earlier file gave paced CPU to Rust (3.3 ms against 4.3 ms); that did not repeat.
- **Latency with a paced stream: no winner on 4 cores.** Added time to first byte and added total time show
  no difference at 400 streams/s on 4 cores on `/v1/messages`; on `/v1/responses` Rust's p99 time to first
  byte was 2 ms lower over 3 runs. On 1 core Rust wins time to first byte
  clearly (8 ms added against 59 ms): Blood needs the whole core at that rate (2.5 ms CPU per request at
  400/s). On 2 cores Rust wins p50 by about 1.5 ms. Non-streaming shows no latency difference at 150 or
  1,000 requests/s; the earlier file gave p99 at 1,000/s to Blood (3 ms against 20 ms), and that did not
  repeat.
- **Capacity on 4 cores: Blood.** Blood held 8,000 requests/s with under 1 ms added to median time to first
  byte and no failed request in 3 runs. Rust added 6 ms at 4,000/s and 13 ms at 6,000/s (one run of three
  queued for seconds), and at 8,000/s queued for about 19 s and failed 53,605 of 144,000 requests. From
  2,500 to 3,500/s over 10 runs each, Blood's p99 time to first byte was lower at 3,000 and 3,500/s and
  otherwise no difference is shown.
- **Peak per worker: Blood.** One Blood worker held 4,500 requests/s, one Rust worker 2,500, each on one
  core (see the next section for the conditions).

## Peak per worker

**One Blood worker (1 reactor on 1 core) held 4,500 streaming requests/s and did not hold 5,000. One Rust
worker (1 tokio worker on the same core) held 2,500 and did not hold 3,000.** CPU per request in the runs that
held: about 0.20 ms for Blood at 4,500/s, 0.31 ms for Rust at 2,500/s.

Conditions, which the number does not hold without:

- Measured 2026-12-26 on one 16 core Intel Xeon VM (63 GB). Gateway pinned to core 0, load generator on
  cores 4-9, mock provider on cores 10-15 (`GATEWAY_CPUS=0 LOAD_CPUS=4-9 MOCK_CPUS=10-15 bench/stream.py
  peak-stream bench/peak.jsonl`).
- `/v1/messages` streaming, the 6:3:1 body mix, mock upstream on loopback with no delay and no gap between its
  100 chunks. No TLS, no real provider, no network.
- Open loop, 8 second runs after 2 seconds of warmup, rates in steps of 500/s, 5 runs per gateway and rate,
  Blood and Rust interleaved in shuffled order. Requests time out after 15 s.
- A run holds its rate when no request failed or was dropped and total p99 stayed under 1 s.
- The VM's host took between 3% and 47% of the gateway's core from run to run (steal, recorded per run as
  `steal_cores`), and a run that lost much of its core queued at rates the same gateway held in other runs.
  The peak is read from the quiet runs, where steal was under 10%: all 3 quiet Blood runs at 4,500/s held, and
  both quiet Rust runs at 2,500/s. That is few runs; the true ceilings lie between the rate held and the next
  step up.
- The mock and the load generator were not the limit: straight against the mock at 5,000/s all 5 runs
  finished with no errors.
- The Rust gateway here coalesces upstream frames that arrive together into one write. Without that it
  wrote about 26 times per stream and one worker failed at 900/s; that build is not what is reported.

`bench/peak.py` prints this from `peak.jsonl`:

| gateway | rate/s | runs | held | quiet runs | quiet held | cpu ms/req (held) | total p99 ms, quiet runs |
|---|---|---|---|---|---|---|---|
| blood | 1500 | 5 | 5 | 3 | 3 | 0.25 | 13, 11, 10 |
| blood | 2000 | 5 | 4 | 2 | 2 | 0.28 | 18, 24 |
| blood | 2500 | 5 | 5 | 2 | 2 | 0.27 | 15, 14 |
| blood | 3000 | 5 | 4 | 1 | 1 | 0.25 | 113 |
| blood | 3500 | 5 | 3 | 2 | 2 | 0.22 | 144, 282 |
| blood | 4000 | 5 | 0 | 0 | 0 | - | - |
| blood | 4500 | 5 | 3 | 3 | 3 | 0.20 | 719, 70, 184 |
| blood | 5000 | 5 | 0 | 1 | 0 | - | 3144 |
| direct | 5000 | 5 | 5 | 5 | 5 | - | 88, 19, 18, 15, 13 |
| rust | 1500 | 5 | 4 | 1 | 1 | 0.43 | 86 |
| rust | 2000 | 5 | 2 | 3 | 2 | 0.34 | 101, 133, 1505 |
| rust | 2500 | 5 | 2 | 2 | 2 | 0.31 | 74, 100 |
| rust | 3000 | 5 | 0 | 1 | 0 | - | 7767 |
| rust | 3500 | 5 | 0 | 0 | 0 | - | - |
| rust | 4000 | 5 | 0 | 2 | 0 | - | 15177, 13897 |
| rust | 4500 | 5 | 0 | 3 | 0 | - | 13777, 14075, 15093 |
| rust | 5000 | 5 | 0 | 1 | 0 | - | 14725 |

## Streaming and non-streaming with a 1 second upstream: added latency (ms)

`latency`: `/v1/messages` streaming, 400/s, 100 chunks 20 ms apart, 10 runs per core count. `responses`: the
same on `/v1/responses`, 3 runs. `inflight`: 2 second upstream, 100 chunks 80 ms apart (about 4,200 and 8,400
streams open at once), 3 runs. `unary`: non-streaming, 3 runs.

| scenario | rate/s | cores | metric | Blood | Rust | Blood minus Rust (95% interval) | verdict |
|---|---|---|---|---|---|---|---|
| inflight | 400 | 4 | ttfb p50 | 9.7 | 2.1 | -0.6 to +8.1 | no difference shown |
| inflight | 400 | 4 | ttfb p99 | 39.4 | 11.4 | -19.2 to +60.4 | no difference shown |
| inflight | 400 | 4 | total p99 | 48.0 | 43.5 | -25.3 to +272.3 | no difference shown |
| inflight | 800 | 4 | ttfb p50 | 44.6 | 8.1 | +6.8 to +72.6 | Rust |
| inflight | 800 | 4 | ttfb p99 | 265.6 | 43.2 | -69.7 to +261.0 | no difference shown |
| inflight | 800 | 4 | total p99 | 292.7 | 54.7 | -224.6 to +295.4 | no difference shown |
| latency | 400 | 1 | ttfb p50 | 58.6 | 7.6 | +39.7 to +86.5 | Rust |
| latency | 400 | 1 | ttfb p99 | 117.6 | 90.4 | -108.4 to +98.5 | no difference shown |
| latency | 400 | 1 | total p99 | 59.2 | 34.9 | -128.4 to +92.2 | no difference shown |
| latency | 400 | 2 | ttfb p50 | 4.1 | 2.6 | +0.2 to +3.7 | Rust |
| latency | 400 | 2 | ttfb p99 | 24.2 | 20.9 | -3.2 to +67.4 | no difference shown |
| latency | 400 | 2 | total p99 | -3.2 | 5.5 | -37.3 to +31.6 | no difference shown |
| latency | 400 | 4 | ttfb p50 | 0.8 | 0.8 | -0.6 to +1.5 | no difference shown |
| latency | 400 | 4 | ttfb p99 | 9.0 | 5.8 | -0.9 to +8.0 | no difference shown |
| latency | 400 | 4 | total p99 | -9.1 | 4.2 | -40.2 to +13.0 | no difference shown |
| responses | 400 | 4 | ttfb p50 | 0.8 | 1.0 | -0.5 to +0.4 | no difference shown |
| responses | 400 | 4 | ttfb p99 | 8.2 | 6.0 | +1.2 to +3.5 | Rust |
| responses | 400 | 4 | total p99 | -4.8 | 4.1 | -31.2 to +30.1 | no difference shown |
| unary | 150 | 4 | ttfb p50 | 0.5 | 0.8 | -0.5 to +0.1 | no difference shown |
| unary | 150 | 4 | ttfb p99 | 2.9 | 6.4 | -7.2 to +0.2 | no difference shown |
| unary | 150 | 4 | total p99 | 2.9 | 6.4 | -7.2 to +0.2 | no difference shown |
| unary | 1000 | 4 | ttfb p50 | 0.6 | 0.5 | -0.3 to +0.7 | no difference shown |
| unary | 1000 | 4 | ttfb p99 | 4.1 | 2.9 | -3.3 to +3.0 | no difference shown |
| unary | 1000 | 4 | total p99 | 4.2 | 2.9 | -3.3 to +3.0 | no difference shown |

## The same cases: CPU and memory

| scenario | rate/s | cores | metric | Blood | Rust | Blood minus Rust (95% interval) | verdict |
|---|---|---|---|---|---|---|---|
| inflight | 400 | 4 | cpu ms/req | 7.1 | 4.7 | +0.5 to +3.3 | Rust |
| inflight | 400 | 4 | rss MB | 161.1 | 886.6 | -728.2 to -710.1 | Blood |
| inflight | 800 | 4 | cpu ms/req | 4.6 | 4.2 | -0.0 to +1.2 | no difference shown |
| inflight | 800 | 4 | rss MB | 312.9 | 1756.7 | -1466.9 to -1424.2 | Blood |
| latency | 400 | 1 | cpu ms/req | 2.5 | 2.3 | +0.0 to +0.3 | no difference shown |
| latency | 400 | 1 | rss MB | 60.4 | 411.9 | -356.8 to -345.9 | Blood |
| latency | 400 | 2 | cpu ms/req | 3.4 | 3.1 | +0.0 to +0.5 | no difference shown |
| latency | 400 | 2 | rss MB | 65.8 | 412.9 | -356.4 to -343.7 | Blood |
| latency | 400 | 4 | cpu ms/req | 4.0 | 3.8 | -0.2 to +1.4 | no difference shown |
| latency | 400 | 4 | rss MB | 73.1 | 423.1 | -355.2 to -344.1 | Blood |
| responses | 400 | 4 | cpu ms/req | 3.9 | 3.8 | -0.3 to +0.4 | no difference shown |
| responses | 400 | 4 | rss MB | 75.6 | 410.2 | -336.3 to -331.4 | Blood |
| unary | 150 | 4 | cpu ms/req | 0.6 | 0.9 | -0.4 to -0.0 | Blood |
| unary | 150 | 4 | rss MB | 31.3 | 141.1 | -116.3 to -104.9 | Blood |
| unary | 1000 | 4 | cpu ms/req | 0.6 | 0.6 | -0.1 to +0.1 | no difference shown |
| unary | 1000 | 4 | rss MB | 104.5 | 671.1 | -569.2 to -564.9 | Blood |

## Instant upstream, 4 cores

Streaming with no upstream delay. `capacity` is 3 runs per rate, `edge` 10 runs per rate.

| scenario | rate/s | cores | metric | Blood | Rust | Blood minus Rust (95% interval) | verdict |
|---|---|---|---|---|---|---|---|
| capacity | 1000 | 4 | ttfb p50 | 0.1 | 0.4 | -1.7 to -0.2 | Blood |
| capacity | 1000 | 4 | ttfb p99 | -0.4 | 2.0 | -7.9 to +3.6 | no difference shown |
| capacity | 1000 | 4 | total p99 | -0.5 | 1.5 | -7.7 to +4.0 | no difference shown |
| capacity | 1000 | 4 | cpu ms/req | 0.5 | 1.0 | -0.7 to -0.1 | Blood |
| capacity | 1000 | 4 | rss MB | 17.5 | 61.4 | -64.1 to -36.2 | Blood |
| capacity | 2000 | 4 | ttfb p50 | 0.3 | 0.9 | -1.2 to -0.1 | Blood |
| capacity | 2000 | 4 | ttfb p99 | 0.8 | 3.2 | -13.2 to +3.6 | no difference shown |
| capacity | 2000 | 4 | total p99 | 0.3 | 2.5 | -14.5 to +3.1 | no difference shown |
| capacity | 2000 | 4 | cpu ms/req | 0.5 | 0.8 | -0.6 to -0.2 | Blood |
| capacity | 2000 | 4 | rss MB | 20.7 | 85.6 | -73.1 to -42.4 | Blood |
| capacity | 3000 | 4 | ttfb p50 | 0.5 | 0.8 | -2.1 to +2.7 | no difference shown |
| capacity | 3000 | 4 | ttfb p99 | 5.5 | 7.1 | -24.3 to +23.9 | no difference shown |
| capacity | 3000 | 4 | total p99 | 4.9 | 6.2 | -24.5 to +24.1 | no difference shown |
| capacity | 3000 | 4 | cpu ms/req | 0.4 | 0.7 | -0.5 to +0.1 | no difference shown |
| capacity | 3000 | 4 | rss MB | 24.8 | 125.3 | -362.6 to -87.7 | Blood |
| capacity | 4000 | 4 | ttfb p50 | 1.0 | 5.6 | -5.8 to -0.6 | Blood |
| capacity | 4000 | 4 | ttfb p99 | 8.5 | 43.0 | -298.6 to -18.8 | Blood |
| capacity | 4000 | 4 | total p99 | 7.5 | 42.3 | -298.6 to -19.3 | Blood |
| capacity | 4000 | 4 | cpu ms/req | 0.5 | 0.8 | -0.5 to -0.2 | Blood |
| capacity | 4000 | 4 | rss MB | 28.9 | 411.8 | -559.2 to -198.7 | Blood |
| capacity | 6000 | 4 | ttfb p50 | 0.9 | 13.4 | -4220.5 to -7.7 | Blood |
| capacity | 6000 | 4 | ttfb p99 | 12.3 | 306.1 | -8864.1 to -115.1 | Blood |
| capacity | 6000 | 4 | total p99 | 9.0 | 302.5 | -8898.4 to -114.7 | Blood |
| capacity | 6000 | 4 | cpu ms/req | 0.3 | 0.6 | -0.3 to -0.2 | Blood |
| capacity | 6000 | 4 | rss MB | 42.8 | 804.8 | -3903.5 to -622.4 | Blood |
| capacity | 8000 | 4 | ttfb p50 | 0.6 | 19177.4 | -19667.2 to -19117.9 | Blood |
| capacity | 8000 | 4 | ttfb p99 | 0.4 | 21859.5 | -22670.3 to -21594.5 | Blood |
| capacity | 8000 | 4 | total p99 | -9.3 | 21889.3 | -22673.4 to -21602.7 | Blood |
| capacity | 8000 | 4 | cpu ms/req | 0.3 | 0.4 | -0.2 to +0.0 | no difference shown |
| capacity | 8000 | 4 | rss MB | 47.2 | 4070.7 | -4564.5 to -3109.5 | Blood |
| edge | 2500 | 4 | ttfb p50 | 1.0 | 0.8 | -0.7 to +1.2 | no difference shown |
| edge | 2500 | 4 | ttfb p99 | 11.8 | 5.9 | -6.0 to +8.4 | no difference shown |
| edge | 2500 | 4 | total p99 | 11.6 | 5.5 | -6.0 to +8.5 | no difference shown |
| edge | 2500 | 4 | cpu ms/req | 0.6 | 0.8 | -0.3 to +0.0 | no difference shown |
| edge | 2500 | 4 | rss MB | 22.7 | 98.9 | -93.8 to -61.1 | Blood |
| edge | 3000 | 4 | ttfb p50 | 0.8 | 1.2 | -0.9 to +0.1 | no difference shown |
| edge | 3000 | 4 | ttfb p99 | 6.2 | 10.9 | -13.5 to -0.0 | Blood |
| edge | 3000 | 4 | total p99 | 5.7 | 10.1 | -13.8 to +0.2 | no difference shown |
| edge | 3000 | 4 | cpu ms/req | 0.4 | 0.7 | -0.3 to -0.2 | Blood |
| edge | 3000 | 4 | rss MB | 24.0 | 126.5 | -125.4 to -87.7 | Blood |
| edge | 3500 | 4 | ttfb p50 | 0.7 | 1.5 | -1.1 to +0.0 | no difference shown |
| edge | 3500 | 4 | ttfb p99 | 4.1 | 11.4 | -26.4 to -1.7 | Blood |
| edge | 3500 | 4 | total p99 | 2.5 | 9.7 | -26.5 to -1.6 | Blood |
| edge | 3500 | 4 | cpu ms/req | 0.5 | 0.7 | -0.3 to -0.2 | Blood |
| edge | 3500 | 4 | rss MB | 25.5 | 192.4 | -188.9 to -132.4 | Blood |

Straight against the mock, every run at every rate up to 8,000/s finished with no failed request, so the mock
and the load generator were not the limit in these rows.

## Soak

`soak.py`: both gateways at once on 2 cores each, 200 streams/s for 10 minutes (1 second upstream, 100 chunks
20 ms apart).

| | Blood | Rust |
|---|---|---|
| requests | 120,000 | 120,000 |
| errors + dropped | 0 | 0 |
| RSS, minute 2 (MB) | 21.7 | 136.7 |
| RSS, last minute (MB) | 24.7 | 158.7 |
| ttfb p50 / p99 (ms) | 1007.6 / 1040.3 | 1007.7 / 1037.7 |
| total p50 / p99 (ms) | 3400.4 / 3712.2 | 3401.5 / 3707.6 |

Both levelled off by minute 6 (Blood near 25 MB, Rust near 157 MB).

## Limits

- The mock and the load generator share this machine with the gateway. They kept up to 8,000/s here; nothing
  above that was tried, so Blood's ceiling on 4 cores was not found.
- The VM's host takes a varying share of every core (steal, recorded per run as `steal_cores` in the rows
  measured for this version). It widens the intervals and is why the peak is read from quiet runs only.
- Where the added latency is under about 1 ms the relative gap is large but the difference is inside what
  the direct runs vary by; the verdict column still follows the rule above.
- Plain HTTP on loopback to a mock: no TLS, no real provider, no network.
- One machine, one day. The 3 run cases have wide intervals.
- These gateways cover the routes listed in `README.md`, not all of litellm-rust. The Rust build here
  is a rewrite of that subset on the same stack (axum, reqwest, tokio), not litellm-rust's own binary.
