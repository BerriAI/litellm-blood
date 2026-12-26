# litellm-blood-poc

A proof of concept of LiteLLM's `/v1/messages` to Bedrock Converse request path, written twice with the same behavior, once in [Blood](https://github.com/anomalyco/blood) (`blood/`) and once in Rust (`rust/`), so the two can be benchmarked against each other. It is not a port of the LiteLLM proxy and it is not meant for production.

Both gateways read the same `config.json`, accept the same requests, send the same Converse body upstream, and write the same log line. `bench/parity.py` checks that on 23 cases, 6 of them streaming.

## What the hot path does

Each `POST /v1/messages` request goes through these steps in both gateways.

| Step | Implemented | Notes |
|---|---|---|
| Auth | Yes | `x-api-key` or `Authorization: Bearer`, SHA-256 hashed and looked up in an in-memory key table. Blocked keys, per-key model allowlists, and per-key max budget are enforced. |
| Request translation | Yes | Anthropic messages to Converse. Covers string and block content, `system`, text, base64 images, `tool_use`, `tool_result`, `tools`, `tool_choice`, `max_tokens`, `temperature`, `top_p`, `stop_sequences`, `top_k`, and `cache_control` cache points. |
| SigV4 signing | Yes | Signed per request from `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`. The parity mock recomputes the signature and rejects a wrong one. |
| Upstream call | Yes | Pooled keep-alive HTTP client to `BEDROCK_BASE_URL`. |
| Response translation | Yes | Converse to Anthropic message, including tool use, stop reason, and usage with cache tokens. |
| Cost tracking | Yes | Cost from per-model token prices, added to the key's in-memory spend, and returned in `x-litellm-response-cost` and `x-litellm-key-spend`. The budget check reads that spend. |
| Streaming | Yes | `stream: true` calls ConverseStream. The gateway parses the AWS event stream frames (both checksums verified), and writes Anthropic server-sent events as they arrive: `message_start`, text and tool `content_block_*` events, `message_delta` with the stop reason and usage, and `message_stop`. Cost, spend, and the log line are settled when the stream ends. A stream that Bedrock cuts short or corrupts is aborted and logged as a failure. |
| Logging | Yes | One JSON line per request that reached Bedrock (model, tokens, cost, key metadata, timing) sent over a channel to a background writer, off the request path. |

These parts of the real LiteLLM hot path are not implemented in either gateway.

| Missing | What it means for the numbers |
|---|---|
| Database and Redis (keys, spend, and budgets live in memory, loaded from `config.json`) | No cache miss, DB lookup, or spend write-back cost is included. |
| Team, user, and org budgets, rate limits (RPM, TPM), and parallel request limits | Auth is cheaper than in LiteLLM. |
| Router (load balancing, fallbacks, retries, cooldowns) | One model maps to one Bedrock model ID. |
| Callbacks other than the JSONL log (Langfuse, Datadog, OTEL, Prometheus), guardrails, and hooks | Logging is cheaper than in LiteLLM. |
| Thinking blocks, documents, URL images, `metadata`, and other less common message fields | An unknown block type returns 400. |
| AWS credential chains (IAM roles, STS, session tokens, profiles) | Only static keys are supported. |
| A call to real Bedrock | Everything was run against the mock upstream. TLS to AWS was not exercised. Blood's TLS and crypto are documented as pre-alpha and unaudited. |

## Build and run

You need Blood 0.0.23 with clang, a Rust toolchain, and Python 3. Only `bench/run.sh` needs `wrk`.

```sh
./build.sh                 # set BLOOD_CC=clang-18 if clang is not on PATH
python3 bench/parity.py    # same requests through both gateways, exits non-zero on any difference
bench/stream.py latency    # one benchmark scenario (latency, capacity, inflight, unary), appends to bench/results.jsonl
bench/analyze.py           # tables and confidence intervals from bench/results.jsonl
bench/soak.py              # 10 minute soak of both gateways
bench/run.sh               # the older closed-loop wrk benchmark, non-streaming
```

To run one gateway by hand, start `bin/mock-bedrock` (`PORT`, `DELAY_MS`, `CHUNK_GAP_MS`, `STREAM_CHUNKS`) and then `bin/gateway-blood` or `bin/gateway-rust`. `gateway-blood` also reads `REACTORS` (reactor threads, default 1), and its `WORKERS` is blocking worker threads per reactor. Both read `PORT`, `WORKERS`, `GATEWAY_CONFIG`, `BEDROCK_BASE_URL`, `AWS_REGION`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and `LOG_FILE`. The keys in `config.json` are the SHA-256 of `bench-key`, `tiny-budget-key`, and `blocked-key`.

Unit tests run with `blood test` in `blood/` and `cargo test` in `rust/`.

## Benchmark

### What it would take to say Blood beats Rust here

This is the plan the benchmark was built around.

1. Equal resources. Both gateways are pinned to the same cores with `taskset` and measured at 1, 2, and 4 cores. The load generator and the mock Bedrock run on other cores.
2. Equal effort. The Rust side uses typed, borrowing serde structs and `ring` for SHA-256 and HMAC. `bench/parity.py` must pass before a benchmark counts.
3. Streaming first. Most production traffic streams, so streaming requests are the main workload and non-streaming is a secondary table.
4. Realistic upstream. Model calls take seconds, so the mock waits 1 to 2 seconds before the first token and then sends 100 text frames 20 to 80 ms apart. The gateway has to hold 1,200 to 4,000 streams open.
5. Realistic bodies. Every run sends a mix of 60% small chat requests (155 bytes), 30% tool-heavy requests (44 KB, 60 messages, 12 tools), and 10% long-context requests (300 KB).
6. Open-loop load. `bin/loadgen` starts requests on a fixed schedule whether or not earlier ones finished, and measures from the scheduled start, so a slow gateway cannot hide queueing. It records time to first byte and time to the end of the stream.
7. Added latency. Every scenario is also run straight against the mock. What a gateway added is its percentile minus the direct percentile.
8. Statistics. The main scenario has 10 runs per case, in shuffled order with both gateways and the direct baseline interleaved. The difference of medians gets a bootstrap 95% interval. A side wins a metric only when the interval excludes zero and the gap is over 10%.
9. Cost and stability. CPU time per request, peak memory, and a 10 minute soak that samples memory every 10 seconds.
10. Correctness under load. Zero errors, one success log line per request, and the key's spend equal to the sum of the logged costs.

### Setup

One 8 vCPU Intel Xeon VM with 31 GB of RAM (Linux 6.8, Blood 0.0.23 with clang 18.1.8, rustc 1.101.0). Gateway on cores 0 to 3 (or the first 1 or 2 of them), load generator on cores 4 and 5, mock on cores 6 and 7. Each run starts a fresh gateway. Rust gets as many Tokio worker threads as cores. Blood gets one reactor thread per core, plus one blocking worker thread per reactor that streaming does not use. All of them are pinned to the same cores.

Every number below comes from `bench/results.jsonl`, `bench/soak.json`, and `bench/wrk-results.tsv`. `bench/RESULTS.md` has the full tables.

### Blood runs one reactor per core

The first version of the Blood gateway ran a single `pkg/http` reactor, so every stream was relayed on one thread and the 4 worker threads sat idle (one thread at 93% of a core in `top -H`). That was this POC's wiring, and Blood has no such limit. `pkg/http` binds a worker pool, a stream relay, and a reactor to each other one to one, and scales by running several reactors on `SO_REUSEPORT` listeners. The gateway now starts `REACTORS` of them, each with its own listener, worker pool, relay, and table of open streams, and the benchmark sets `REACTORS` to the number of cores. With 4 reactors the same load spreads over 4 threads at 35% to 45% of a core each.

Everything below was rerun with that change. The single-reactor numbers are kept in `bench/results-one-reactor.jsonl`, and the last section says what moved.

### Streaming at a fixed rate

400 requests per second, 1 second to the first token, then 100 frames at 50 per second, so about 1,200 streams are open. 10 runs of 10 seconds per case, 4,000 requests each, zero errors on both sides. Latencies are milliseconds added over the mock, median of the runs. The interval is Blood minus Rust.

| Cores | Metric | Blood | Rust | 95% interval | Winner |
|---|---|---|---|---|---|
| 4 | Time to first byte, p50 | 0.7 | 0.4 | +0.0 to +0.5 | Rust |
| 4 | Time to first byte, p99 | 8.9 | 5.2 | -13.0 to +14.0 | Not shown |
| 4 | Whole stream, p50 | 6.4 | -5.0 | -2.4 to +15.0 | Not shown |
| 4 | Whole stream, p99 | -1.3 | 16.1 | -46.3 to +51.7 | Not shown |
| 4 | CPU ms per request | 3.3 | 2.3 | +0.5 to +1.2 | Rust |
| 4 | Peak memory, MB | 96 | 279 | -185 to -179 | Blood |
| 2 | Time to first byte, p50 | 1.5 | 0.3 | +0.6 to +1.5 | Rust |
| 2 | Time to first byte, p99 | 14.7 | 1.5 | +5.4 to +25.6 | Rust |
| 2 | Whole stream, p99 | -5.8 | -18.6 | -22.0 to +100.3 | Not shown |
| 2 | CPU ms per request | 3.0 | 2.0 | +0.8 to +1.1 | Rust |
| 1 | Time to first byte, p50 | 8.9 | 1.9 | +3.3 to +18.8 | Rust |
| 1 | Time to first byte, p99 | 111.1 | 70.0 | -33.4 to +107.7 | Not shown |
| 1 | Whole stream, p99 | 87.5 | 62.5 | -62.9 to +129.7 | Not shown |
| 1 | CPU ms per request | 2.3 | 1.9 | +0.3 to +0.6 | Rust |

A negative number means the run finished slightly ahead of the direct baseline, which is noise of a few milliseconds on a 3.3 second stream. Per-chunk overhead is the whole-stream row. Over 100 frames neither gateway adds a delay that can be told apart from the other at 2 or 4 cores. CPU per frame is 33 microseconds for Blood and 23 for Rust at 4 cores, including the request's share of parsing and signing.

### More streams in flight

2 seconds to the first token, then 100 frames 80 ms apart, so each stream is open for 10 seconds. 4 cores, 3 runs of 15 seconds, zero errors.

| Open streams | Metric | Blood | Rust | 95% interval | Winner |
|---|---|---|---|---|---|
| 4,000 (400 per second) | Time to first byte added, p50 | 0.8 ms | 0.2 ms | +0.3 to +0.6 | Rust |
| 4,000 | Time to first byte added, p99 | 5.2 ms | 1.8 ms | -7.8 to +10.8 | Not shown |
| 4,000 | Whole stream added, p99 | -6.1 ms | 15.3 ms | -34.5 to +13.9 | Not shown |
| 4,000 | CPU ms per request | 4.4 | 2.6 | +1.3 to +2.0 | Rust |
| 4,000 | Peak memory | 193 MB | 611 MB | -426 to -411 | Blood |
| 8,000 (800 per second) | Time to first byte added, p50 | 2.6 ms | 0.6 ms | +0.9 to +3.3 | Rust |
| 8,000 | Time to first byte added, p99 | 59.9 ms | 63.9 ms | -170.6 to +92.1 | Not shown |
| 8,000 | Whole stream added, p99 | 174.5 ms | 135.8 ms | -264.4 to +185.4 | Not shown |
| 8,000 | CPU ms per request | 3.8 | 2.7 | +0.9 to +1.5 | Rust |
| 8,000 | Peak memory | 363 MB | 1,202 MB | -851 to -835 | Blood |

Blood's added time to first byte no longer grows with the number of open streams the way it did on one reactor. Rust is ahead at the median by 0.6 to 2 ms, and the tails cannot be told apart.

### Capacity with an instant upstream

No upstream delay and no gap between frames, so the gateway is the only thing slowing a request down. 4 cores, 3 runs of 6 seconds per rate, same body mix. p99 is for the whole stream, in milliseconds added over the mock, with the 95% interval on Blood minus Rust.

| Rate per second | Blood p99 | Rust p99 | Interval | Blood errors | Rust errors | Blood CPU ms per request | Rust CPU ms per request |
|---|---|---|---|---|---|---|---|
| 1,000 | 0.0 | 0.7 | -43 to +39 | 0 | 0 | 0.7 | 1.5 |
| 2,000 | 1.3 | 13.4 | -67 to -0.1 | 0 | 0 | 0.6 | 1.2 |
| 3,000 | 3.8 | 59.0 | -5,761 to +15 | 0 | 0 | 0.6 | 1.0 |
| 4,000 | -6.0 | 7,521 | -7,728 to -5,386 | 0 | 0 | 0.6 | 1.0 |
| 6,000 | 3.6 | 16,608 | -26,062 to -12,848 | 0 | 13,543 of 108,000 | 0.5 | 0.6 |
| 8,000 | 84.3 | 34,232 | -36,259 to -25,887 | 0 | 80,346 of 144,000 | 0.4 | 0.5 |

Blood sustains 8,000 short streams per second on 4 cores with no errors and under 100 ms added at p99. Rust keeps up to 3,000 and falls behind at 4,000, where it needs a full core-millisecond per request and 4 cores are all it has. Blood spends about half the CPU per request on this path. Memory at 4,000 per second is 33 MB for Blood and 1,570 MB for Rust, because Rust is queueing. The Rust gateway was not profiled for this case, so part of this gap may be recoverable (see the limits).

### Non-streaming, 1 second upstream

Blood holds a worker thread for each non-streaming call. Here it gets 47 workers on each of 4 reactors, 188 in total on the same 4 cores, close to the 190 one pool allowed on this machine. 3 runs of 10 seconds.

| Rate per second | Blood | Rust |
|---|---|---|
| 150 | 0 errors, 1.0 ms added at p50, 5.9 ms at p99 | 0 errors, 0.7 ms added at p50, 1.9 ms at p99 |
| 1,000 | 0 errors, but requests queue behind 188 threads and the median took 35 seconds | 0 errors, 0.3 ms added at p50 |

Blood's non-streaming path cannot have more upstream calls in flight than it has worker threads. Rust's has no such cap. Sending non-streaming calls through the same relay as streams would remove the cap, and this POC does not do that.

The earlier closed-loop `wrk` run of the non-streaming path with no upstream delay is in `bench/RESULTS.md`. It predates the reactor change. With both gateways on the same 4 cores, Rust did about 40k requests per second against 19k for Blood on the small body, and the two were level on the 44 KB body at 64 connections.

### Soak and correctness

`bench/soak.py` ran both gateways for 10 minutes at 200 streaming requests per second each (about 700 streams open), Blood on cores 0 and 1 with 2 reactors and Rust on cores 2 and 3 at the same time.

| | Blood | Rust |
|---|---|---|
| Requests, errors | 120,000, 0 | 120,000, 0 |
| Success log lines | 120,000 | 120,000 |
| Sum of logged costs, key spend | 243.18, 243.18 | 243.18, 243.18 |
| Memory in minute 2, last minute | 36.4 MB, 36.9 MB | 93.4 MB, 98.1 MB |

Neither gateway lost a request, a log line, or any spend, and neither grew in memory after the second minute. Every benchmark run above also had at least one success log line per successful request.

### Verdict

For streaming traffic, which is most of what a LiteLLM gateway serves, this evidence no longer shows a winner on latency, and it favors Blood on capacity and memory.

Latency with realistic stream lengths is close. Rust is ahead on median time to first byte by 0.3 to 2 ms at 2 and 4 cores, and on p99 time to first byte at 2 cores. Every other latency comparison at 2 and 4 cores has an interval that includes zero. Rust uses about 30% less CPU per request when streams are long and slow.

Blood wins capacity on short, fast streams, holding 8,000 per second where Rust stops at about 3,000, with half the CPU per request. Blood wins memory everywhere in streaming, at about a third of Rust's.

Rust wins non-streaming calls with a slow upstream, because Blood blocks a thread per call there.

By the plan's rule (interval excludes zero and gap over 10%), Blood is better on streaming capacity and memory, Rust is better on median time to first byte and CPU for long streams, and tail latency is not shown either way.

### What the reactor change moved

4 cores, Blood only, milliseconds added over the mock.

| Case | One reactor | One reactor per core |
|---|---|---|
| 1,200 open streams, time to first byte p50 | 17.7 | 0.7 |
| 1,200 open streams, time to first byte p99 | 104.8 | 8.9 |
| 1,200 open streams, whole stream p99 | 104.4 | -1.3 |
| 4,000 open streams, time to first byte p50 | 164.5 | 0.8 |
| 4,000 open streams, time to first byte p99 | 471.2 | 5.2 |
| Capacity, 2,000 per second, p99 | 112 | 1.3 |
| Capacity, 4,000 per second, p99 | 2,172 | -6.0 |
| Capacity, 8,000 per second, errors | 13,789 of 144,000 | 0 |
| CPU ms per request, 1,200 open streams | 2.8 | 3.3 |

### Limits of this result

Everything ran against a local mock on loopback, on one shared VM. No request went to real Bedrock, so TLS and real network latency are not in these numbers. The capacity, in-flight, and non-streaming scenarios have 3 runs each, so only their large gaps should be trusted. The capacity result rests on Rust needing twice the CPU per request, and the Rust gateway was not profiled for it. Reusing upstream connections better, a different allocator, or less copying per frame might close some of that gap. The Blood gateway closes the client connection after each stream because `pkg/http` does that for relayed streams, while Rust keeps it alive, and the load generator reconnects as needed. The Rust gateway uses the system allocator and was not tuned for memory. Neither side was profiled beyond swapping Rust's SHA-256 for `ring`.

## Layout

`blood/main.blood` is the Blood gateway and `blood/main_tests.blood` holds its tests. `rust/src/main.rs` is the Rust gateway and `rust/src/bin/mock_bedrock.rs` is the mock upstream. `rust/src/bin/loadgen.rs` is the open-loop load generator. `bench/` holds the parity check, the benchmark scripts, the request bodies, and the raw results.
