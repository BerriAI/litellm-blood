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

To run one gateway by hand, start `bin/mock-bedrock` (`PORT`, `DELAY_MS`, `CHUNK_GAP_MS`, `STREAM_CHUNKS`) and then `bin/gateway-blood` or `bin/gateway-rust`. Both read `PORT`, `WORKERS`, `GATEWAY_CONFIG`, `BEDROCK_BASE_URL`, `AWS_REGION`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and `LOG_FILE`. The keys in `config.json` are the SHA-256 of `bench-key`, `tiny-budget-key`, and `blocked-key`.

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

One 8 vCPU Intel Xeon VM with 31 GB of RAM (Linux 6.8, Blood 0.0.23 with clang 18.1.8, rustc 1.101.0). Gateway on cores 0 to 3 (or the first 1 or 2 of them), load generator on cores 4 and 5, mock on cores 6 and 7. Each run starts a fresh gateway. Both gateways get as many worker threads as cores. Blood also has one reactor thread, pinned to the same cores.

Every number below comes from `bench/results.jsonl`, `bench/soak.json`, and `bench/wrk-results.tsv`. `bench/RESULTS.md` has the full tables.

### Streaming at a fixed rate

400 requests per second, 1 second to the first token, then 100 frames at 50 per second, so about 1,200 streams are open. 10 runs of 10 seconds per case, 4,000 requests each, zero errors on both sides. Latencies are milliseconds added over the mock, median of the runs. The interval is Blood minus Rust.

| Cores | Metric | Blood | Rust | 95% interval | Winner |
|---|---|---|---|---|---|
| 4 | Time to first byte, p50 | 17.7 | 0.5 | +10.5 to +37.8 | Rust |
| 4 | Time to first byte, p99 | 104.8 | 4.3 | +80.7 to +140.5 | Rust |
| 4 | Whole stream, p50 | 36.0 | 6.6 | +1.4 to +88.4 | Rust |
| 4 | Whole stream, p99 | 104.4 | 16.9 | +25.0 to +161.3 | Rust |
| 4 | CPU ms per request | 2.8 | 2.5 | +0.0 to +0.5 | Rust |
| 4 | Peak memory, MB | 83 | 279 | -199 to -194 | Blood |
| 2 | Time to first byte, p50 | 9.7 | 0.6 | +5.2 to +12.9 | Rust |
| 2 | Time to first byte, p99 | 85.3 | 11.6 | +51.3 to +91.7 | Rust |
| 2 | Whole stream, p99 | 63.9 | 30.0 | -0.8 to +68.1 | Not shown |
| 2 | CPU ms per request | 2.6 | 2.2 | +0.2 to +0.5 | Rust |
| 1 | Time to first byte, p50 | 11.7 | 2.2 | +4.4 to +16.2 | Rust |
| 1 | Time to first byte, p99 | 93.8 | 56.5 | -28.5 to +82.9 | Not shown |
| 1 | Whole stream, p99 | 84.8 | 41.3 | -38.7 to +80.9 | Not shown |
| 1 | CPU ms per request | 2.3 | 2.0 | +0.3 to +0.5 | Rust |

Per-chunk overhead can be read from the two latency rows. The whole stream is 100 frames, and at 4 cores Blood finishes it 36 ms later than the mock at the median where Rust finishes 6.6 ms later. About half of Blood's delay is already there at the first byte. CPU per frame is 28 microseconds for Blood and 25 for Rust, including the request's share of parsing and signing.

### More streams in flight

400 requests per second, 2 seconds to the first token, then 100 frames 80 ms apart, so about 4,000 streams are open for 10 seconds each. 4 cores, 3 runs of 15 seconds, zero errors.

| Metric | Blood | Rust | 95% interval | Winner |
|---|---|---|---|---|
| Time to first byte added, p50 | 164.5 ms | 0.8 ms | +151.5 to +170.1 | Rust |
| Time to first byte added, p99 | 471.2 ms | 10.7 ms | +426.3 to +481.4 | Rust |
| Whole stream added, p99 | 453.8 ms | 50.3 ms | +270.7 to +483.5 | Rust |
| CPU ms per request | 2.9 | 3.4 | -0.6 to -0.1 | Blood |
| Peak memory | 193 MB | 614 MB | | Blood |

Blood's delay grows with the number of open streams, from about 18 ms at 1,200 to about 165 ms at 4,000. During this scenario one Blood thread sat at 93% of a core and its 4 workers were nearly idle. `pkg/http` relays every stream on a single reactor thread, so Blood's streaming path does not use the other cores, however many it is given. Rust spread the same work across its threads.

### Capacity with an instant upstream

No upstream delay and no gap between frames, so the gateway is the only thing slowing a request down. 4 cores, 3 runs of 6 seconds per rate, same body mix. p99 is for the whole stream, in milliseconds added over the mock.

| Rate per second | Blood p99 | Rust p99 | Blood errors | Rust errors | Blood CPU ms per request | Rust CPU ms per request |
|---|---|---|---|---|---|---|
| 1,000 | 4.7 | 1.8 | 0 | 0 | 0.7 | 1.5 |
| 2,000 | 112 | 9.5 | 0 | 0 | 0.6 | 1.3 |
| 3,000 | 312 (runs ranged from 21 to 1,639) | 526 (runs ranged from 0 to 7,610) | 0 | 0 | 0.6 | 1.2 |
| 4,000 | 2,172 | 8,352 | 0 | 0 | 0.5 | 1.0 |
| 6,000 | 11,820 | 24,384 | 140 of 108,000 | 25,017 of 108,000 | | |

Rust holds a 10 ms p99 at 2,000 per second and Blood does not hold it past 1,000. Both stop keeping up near 3,000 per second, where runs of the same case differ by more than the gap between the gateways. Past that point Blood degrades more gently, with shorter queues, far fewer failed requests, and about 400 MB against 1.6 GB of memory. Blood spends about half the CPU per request that Rust does on this fast path, so its limit is the single reactor thread and Rust's is total CPU.

### Non-streaming, 1 second upstream

Blood holds a worker thread for each non-streaming call, so here it gets 190 workers on the same 4 cores, which is the most one pool allowed on this machine. 3 runs of 10 seconds.

| Rate per second | Blood | Rust |
|---|---|---|
| 150 | 0 errors, 0.8 ms added at p50, 8.1 ms at p99 | 0 errors, 0.6 ms added at p50, 3.8 ms at p99 |
| 1,000 | 19,872 of 30,000 requests failed, the rest took about 20 seconds | 0 errors, 0.5 ms added at p50, 1.6 ms at p99 |

Blood's non-streaming path cannot have more upstream calls in flight than it has worker threads. Rust's has no such cap.

The earlier closed-loop `wrk` run of the non-streaming path with no upstream delay is in `bench/RESULTS.md`. With both gateways on the same 4 cores and the typed Rust translation, Rust did about 40k requests per second against 19k for Blood on the small body, and the two were level on the 44 KB body at 64 connections (9.3k for Blood, 9.1k for Rust, ranges overlapping).

### Soak and correctness

`bench/soak.py` ran both gateways for 10 minutes at 200 streaming requests per second each (about 700 streams open), Blood on cores 0 and 1 and Rust on cores 2 and 3 at the same time.

| | Blood | Rust |
|---|---|---|
| Requests, errors | 120,000, 0 | 120,000, 0 |
| Success log lines | 120,000 | 120,000 |
| Sum of logged costs, key spend | 243.18, 243.18 | 243.18, 243.18 |
| Memory in minute 2, last minute | 31.1 MB, 32.0 MB | 94.7 MB, 99.4 MB |

Neither gateway lost a request, a log line, or any spend, and neither grew in memory after the second minute. Every benchmark run above also had at least one success log line per successful request.

### Verdict

On this evidence Blood is not better than Rust for a LiteLLM gateway, and for streaming it is worse where it matters most.

Rust wins latency. With realistic stream lengths it adds under 1 ms to the median time to first byte where Blood adds 10 to 165 ms, and the gap widens as more streams are open. The intervals exclude zero at 2 and 4 cores, and at 1 core for the median.

Rust wins concurrency. Blood streams on one reactor thread and runs non-streaming calls on a capped pool of blocking threads. Both are properties of Blood's `pkg/http` today, and adding cores does not help.

Blood wins memory, using about a third of what Rust used in every scenario, and it wins CPU per request on short streams with a fast upstream. It also fails more gently under overload.

Not shown either way at 1 core for tail latency, and at the 3,000 per second capacity point.

### Limits of this result

Everything ran against a local mock on loopback, on one shared VM. No request went to real Bedrock, so TLS and real network latency are not in these numbers. The capacity, in-flight, and non-streaming scenarios have 3 runs each, so only their large gaps should be trusted. Blood is at version 0.0.23 and its HTTP package may gain a multi-threaded relay, which would change the main result. The Blood gateway closes the client connection after each stream because `pkg/http` does that for relayed streams, while Rust keeps it alive, and the load generator reconnects as needed. The Rust gateway uses the system allocator and was not tuned for memory. Neither side was profiled beyond swapping Rust's SHA-256 for `ring`.

## Layout

`blood/main.blood` is the Blood gateway and `blood/main_tests.blood` holds its tests. `rust/src/main.rs` is the Rust gateway and `rust/src/bin/mock_bedrock.rs` is the mock upstream. `rust/src/bin/loadgen.rs` is the open-loop load generator. `bench/` holds the parity check, the benchmark scripts, the request bodies, and the raw results.
