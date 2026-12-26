# litellm-blood

A proof of concept of LiteLLM's `/v1/messages` to Bedrock Converse request path, written twice with the same behavior, once in [Blood](https://github.com/anomalyco/blood) (`blood/`) and once in Rust (`rust/`), so the two can be benchmarked against each other. It is not a port of the LiteLLM proxy and it is not meant for production.

Both gateways read the same `config.json`, accept the same requests, send the same Converse body upstream, and write the same log line. `bench/parity.py` checks that on 23 cases, 6 of them streaming.

A second POC, the gateway core of litellm-rust rebuilt in Blood and Rust and benchmarked the same way, is in
[gateway/](gateway/README.md).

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
bench/stream.py latency    # one benchmark scenario (latency, capacity, edge, inflight, unary), appends to bench/results.jsonl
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

The single-reactor numbers are kept in `bench/results-one-reactor.jsonl`.

### Rust coalesces frames and uses mimalloc

With Blood fixed, the Rust gateway fell over at 4,000 short streams per second while Blood held 8,000. That was also wiring, in two places, and both are fixed.

The first was one write per event. hyper's client hands the response body over one frame at a time and decodes the next frame only after the last one was taken, so 100 frames that arrived in three socket reads still became 100 separate writes to the client. `strace -c` over 2,000 requests counted 214,451 `writev` calls for Rust against 6,089 `sendto` calls for Blood, which forwards whatever one read produced in one write. The gateway now keeps taking frames that are already buffered, up to 16 KB, before it writes, and the same 2,000 requests cost 8,013 `writev` calls.

The second was the allocator. Request bodies over 128 KB go to `mmap` and `munmap` in glibc malloc, and with 4 threads doing that the requests queue on the kernel's memory map lock. On 350 KB bodies alone at 1,000 per second, p99 was 728 ms and the gateway used 3.5 ms of CPU per request. With mimalloc as the global allocator, p99 is 12 ms and CPU is about 2 ms per request. mimalloc keeps more memory, so Rust's memory numbers went up by about a third.

Either change alone is not enough. With only mimalloc the gateway still queued at 6,000 per second. Everything below was rerun with both changes and with Blood on one reactor per core. The numbers from before the Rust changes are kept in `bench/results-before-rust-tuning.jsonl`, and the last section says what moved.

### Streaming at a fixed rate

400 requests per second, 1 second to the first token, then 100 frames at 50 per second, so about 1,200 streams are open. 10 runs of 10 seconds per case, 4,000 requests each, zero errors on both sides. Latencies are milliseconds added over the mock, median of the runs. The interval is Blood minus Rust.

| Cores | Metric | Blood | Rust | 95% interval | Winner |
|---|---|---|---|---|---|
| 4 | Time to first byte, p50 | 0.5 | 0.3 | +0.0 to +0.5 | Rust |
| 4 | Time to first byte, p99 | 1.0 | -1.3 | -7.8 to +9.9 | Not shown |
| 4 | Whole stream, p50 | -16.6 | -6.3 | -19.3 to +6.7 | Not shown |
| 4 | Whole stream, p99 | -39.1 | -3.2 | -110.3 to -0.9 | Blood |
| 4 | CPU ms per request | 3.5 | 2.6 | +0.6 to +1.0 | Rust |
| 4 | Peak memory, MB | 95 | 370 | -279 to -265 | Blood |
| 2 | Time to first byte, p50 | 1.7 | 0.5 | +0.7 to +2.5 | Rust |
| 2 | Time to first byte, p99 | 24.8 | 16.5 | -22.0 to +25.4 | Not shown |
| 2 | Whole stream, p99 | -12.2 | -11.5 | -62.7 to +92.7 | Not shown |
| 2 | CPU ms per request | 3.1 | 2.3 | +0.7 to +1.1 | Rust |
| 1 | Time to first byte, p50 | 10.5 | 1.5 | +5.8 to +20.7 | Rust |
| 1 | Time to first byte, p99 | 90.8 | 48.0 | -0.4 to +130.5 | Not shown |
| 1 | Whole stream, p99 | 60.0 | -22.4 | -15.5 to +163.9 | Not shown |
| 1 | CPU ms per request | 2.3 | 1.8 | +0.4 to +0.7 | Rust |

A negative number means the run finished ahead of the direct baseline. The baseline's own p99 moved by tens of milliseconds between runs on a 3.3 second stream, so the whole-stream rows carry that much noise, and the one Blood win there sits inside it. Per-chunk overhead is the whole-stream row. Over 100 frames neither gateway adds a delay that can be told apart from the other. CPU per frame is 35 microseconds for Blood and 26 for Rust at 4 cores, including the request's share of parsing and signing.

### More streams in flight

2 seconds to the first token, then 100 frames 80 ms apart, so each stream is open for 10 seconds. 4 cores, 3 runs of 15 seconds, zero errors.

| Open streams | Metric | Blood | Rust | 95% interval | Winner |
|---|---|---|---|---|---|
| 4,000 (400 per second) | Time to first byte added, p50 | 0.9 ms | 0.3 ms | +0.3 to +0.7 | Rust |
| 4,000 | Time to first byte added, p99 | 0.8 ms | -7.4 ms | -4.1 to +9.4 | Not shown |
| 4,000 | Whole stream added, p99 | -93.5 ms | -88.5 ms | -47.0 to +49.4 | Not shown |
| 4,000 | CPU ms per request | 4.7 | 3.0 | +1.3 to +1.8 | Rust |
| 4,000 | Peak memory | 194 MB | 780 MB | -588 to -579 | Blood |
| 8,000 (800 per second) | Time to first byte added, p50 | 4.7 ms | 0.9 ms | +2.2 to +5.3 | Rust |
| 8,000 | Time to first byte added, p99 | 77.6 ms | 6.9 ms | +38.4 to +160.2 | Rust |
| 8,000 | Whole stream added, p99 | 163.2 ms | 68.0 ms | +2.6 to +225.1 | Rust |
| 8,000 | CPU ms per request | 4.1 | 3.0 | +0.7 to +1.8 | Rust |
| 8,000 | Peak memory | 364 MB | 1,545 MB | -1,218 to -1,165 | Blood |

At 4,000 open streams the two are level apart from half a millisecond at the median. At 8,000 Rust has the lower tail, on 3 runs.

### Capacity with an instant upstream

No upstream delay and no gap between frames, so the gateway is the only thing slowing a request down. 4 cores, runs of 6 seconds, same body mix. 3 runs per rate up to 4,000 per second, and 10 runs each at 6,000 and 8,000 (`bench/stream.py edge`), because both gateways are at their limit there and vary from run to run. p99 is for the whole stream, in milliseconds added over the mock, median of the runs. No run of either gateway had an error.

| Rate per second | Blood p99 | Rust p99 | Interval | Blood CPU ms per request | Rust CPU ms per request |
|---|---|---|---|---|---|
| 1,000 | 20.5 | 7.8 | -6 to +38 | 0.8 | 0.9 |
| 2,000 | 3.4 | 3.9 | -20 to +40 | 0.8 | 0.7 |
| 3,000 | 5.8 | 3.6 | -210 to +51 | 0.7 | 0.6 |
| 4,000 | 16.0 | 4.2 | -1 to +48 | 0.6 | 0.6 |
| 6,000 | 886 | 252 | -392 to +1,447 | 0.7 | 0.6 |
| 8,000 | 2,514 | 7,283 | -9,016 to +22 | 0.5 | 0.5 |

Both gateways keep up through 4,000 short streams per second on 4 cores, and both start to queue at 6,000. Neither is shown to be ahead at any rate. CPU per request is the same. At 6,000 per second 3 of Blood's 10 runs and 4 of Rust's stayed under 100 ms, and at 8,000 it was 1 run each. When they queue, Rust holds more memory (3,471 MB against 764 MB at 8,000).

An earlier version of this table had Blood holding 8,000 per second with 84 ms added at p99. That came from 3 runs, two of which happened to stay ahead of the load. With 10 runs it does not hold.

### Non-streaming, 1 second upstream

Blood holds a worker thread for each non-streaming call. Here it gets 47 workers on each of 4 reactors, 188 in total on the same 4 cores, close to the 190 one pool allowed on this machine. 3 runs of 10 seconds.

| Rate per second | Blood | Rust |
|---|---|---|
| 150 | 0 errors, 0.9 ms added at p50, 8.3 ms at p99 | 0 errors, 0.5 ms added at p50, 3.4 ms at p99 |
| 1,000 | 0 errors, but requests queue behind 188 threads and the median took 35 seconds | 0 errors, 0.2 ms added at p50 |

Blood's non-streaming path cannot have more upstream calls in flight than it has worker threads. Rust's has no such cap. Sending non-streaming calls through the same relay as streams would remove the cap, and this POC does not do that.

The earlier closed-loop `wrk` run of the non-streaming path with no upstream delay is in `bench/RESULTS.md`. It predates both the reactor change and the Rust changes. With both gateways on the same 4 cores, Rust did about 40k requests per second against 19k for Blood on the small body, and the two were level on the 44 KB body at 64 connections.

### Soak and correctness

`bench/soak.py` ran both gateways for 10 minutes at 200 streaming requests per second each (about 700 streams open), Blood on cores 0 and 1 with 2 reactors and Rust on cores 2 and 3 at the same time.

| | Blood | Rust |
|---|---|---|
| Requests, errors | 120,000, 0 | 120,000, 0 |
| Success log lines | 120,000 | 120,000 |
| Sum of logged costs, key spend | 243.18, 243.18 | 243.18, 243.18 |
| Memory in minute 2, last minute | 35.7 MB, 36.8 MB | 130.1 MB, 132.4 MB |

Neither gateway lost a request, a log line, or any spend, and neither grew in memory after the second minute. Every benchmark run above also had at least one success log line per successful request.

### Verdict

For streaming traffic, which is most of what a LiteLLM gateway serves, this evidence does not show Blood to be better than Rust, or Rust better than Blood, on latency or capacity. Blood uses much less memory, and Rust uses less CPU on long streams.

Rust is ahead on median time to first byte at every core count, by 0.2 ms at 4 cores and 9 ms at 1 core. It uses about 25% less CPU per request when streams are long and slow, and it has the lower tail at 8,000 open streams. Blood uses a quarter of Rust's memory in every streaming case. Tail latency at 1,200 and 4,000 open streams, and capacity on short fast streams, cannot be told apart.

Rust wins non-streaming calls with a slow upstream, because Blood blocks a thread per call there.

By the plan's rule (interval excludes zero and gap over 10%), Blood is better on memory, Rust is better on median time to first byte, CPU for long streams, and the tail at 8,000 open streams, and the rest is not shown either way.

### What the two fixes moved

4 cores, milliseconds added over the mock.

| Case | Blood, one reactor | Blood, one reactor per core |
|---|---|---|
| 1,200 open streams, time to first byte p50 | 17.7 | 0.5 |
| 1,200 open streams, time to first byte p99 | 104.8 | 1.0 |
| 4,000 open streams, time to first byte p50 | 164.5 | 0.9 |
| 4,000 open streams, time to first byte p99 | 471.2 | 0.8 |
| Capacity, 2,000 per second, p99 | 112 | 3.4 |
| Capacity, 4,000 per second, p99 | 2,172 | 16.0 |

| Case | Rust before | Rust with coalescing and mimalloc |
|---|---|---|
| Capacity, 4,000 per second, p99 | 7,521 | 4.2 |
| Capacity, 4,000 per second, CPU ms per request | 1.0 | 0.6 |
| Capacity, 6,000 per second, errors | 13,543 of 108,000 | 0 |
| Capacity, 8,000 per second, errors | 80,346 of 144,000 | 0 |
| 1,200 open streams, CPU ms per request | 2.3 | 2.6 |
| 1,200 open streams, peak memory, MB | 279 | 370 |

### Limits of this result

Everything ran against a local mock on loopback, on one shared VM. No request went to real Bedrock, so TLS and real network latency are not in these numbers. The capacity, in-flight, and non-streaming scenarios have 3 runs each, so only their large gaps should be trusted. Blood's HTTP package closes the client connection after every event stream, so each Blood stream in these runs paid for a new loopback connection and each Rust stream reused one. Over a real network with TLS that would cost Blood more than it does here. The Blood gateway closes the client connection after each stream because `pkg/http` does that for relayed streams, while Rust keeps it alive, and the load generator reconnects as needed. The Rust gateway uses the system allocator and was not tuned for memory. Neither side was profiled beyond swapping Rust's SHA-256 for `ring`.

## Layout

`blood/main.blood` is the Blood gateway and `blood/main_tests.blood` holds its tests. `rust/src/main.rs` is the Rust gateway and `rust/src/bin/mock_bedrock.rs` is the mock upstream. `rust/src/bin/loadgen.rs` is the open-loop load generator. `bench/` holds the parity check, the benchmark scripts, the request bodies, and the raw results.
