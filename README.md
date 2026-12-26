# litellm-blood-poc

A proof of concept of LiteLLM's `/v1/messages` to Bedrock Converse request path, written twice with the same behavior, once in [Blood](https://github.com/blood-lang/blood) (`blood/`) and once in Rust (`rust/`), so the two can be benchmarked against each other. It is not a port of the LiteLLM proxy and it is not meant for production.

Both gateways read the same `config.json`, accept the same requests, send the same Converse body upstream, and write the same log line. `bench/parity.py` checks that on 18 cases.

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
| Logging | Yes | One JSON line per successful request (model, tokens, cost, key metadata, timing) sent over a channel to a background writer, off the request path. |

These parts of the real LiteLLM hot path are not implemented in either gateway.

| Missing | What it means for the numbers |
|---|---|
| Streaming (`stream: true` returns 400) | Only non-streaming requests are measured. |
| Database and Redis (keys, spend, and budgets live in memory, loaded from `config.json`) | No cache miss, DB lookup, or spend write-back cost is included. |
| Team, user, and org budgets, rate limits (RPM, TPM), and parallel request limits | Auth is cheaper than in LiteLLM. |
| Router (load balancing, fallbacks, retries, cooldowns) | One model maps to one Bedrock model ID. |
| Callbacks other than the JSONL log (Langfuse, Datadog, OTEL, Prometheus), guardrails, and hooks | Logging is cheaper than in LiteLLM. |
| Thinking blocks, documents, URL images, `metadata`, and other less common message fields | An unknown block type returns 400. |
| AWS credential chains (IAM roles, STS, session tokens, profiles) | Only static keys are supported. |
| A call to real Bedrock | Everything was run against the mock upstream. TLS to AWS was not exercised. Blood's TLS and crypto are documented as pre-alpha and unaudited. |

## Build and run

You need Blood 0.0.23 with clang, a Rust toolchain, Python 3, and `wrk`.

```sh
./build.sh                 # set BLOOD_CC=clang-18 if clang is not on PATH
python3 bench/parity.py    # same requests through both gateways, exits non-zero on any difference
bench/run.sh               # the benchmark, prints a Markdown table
```

To run one gateway by hand, start `bin/mock-bedrock` (`PORT`, `DELAY_MS`) and then `bin/gateway-blood` or `bin/gateway-rust`. Both read `PORT`, `WORKERS`, `GATEWAY_CONFIG`, `BEDROCK_BASE_URL`, `AWS_REGION`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and `LOG_FILE`. The keys in `config.json` are the SHA-256 of `bench-key`, `tiny-budget-key`, and `blocked-key`.

Unit tests run with `blood test` in `blood/` and `cargo test` in `rust/`.

## Benchmark

`bench/run.sh` drives each gateway with `wrk` (4 threads, a 2 second warmup, then the measured run) against `bin/mock-bedrock`, which returns a fixed Converse response after `DELAY_MS`. `small` is a 155 byte one-turn request and `large` is a 44 KB request with 60 messages and 12 tools. Tune it with `DURATION`, `CONNS`, `DELAYS`, `BODIES`, `WORKERS`, and `BLOOD_WORKERS`.

The two gateways do not share a concurrency model, and that decides how to read the table. The Rust gateway is async on Tokio, so its 4 threads can hold any number of upstream calls in flight. The Blood gateway uses `pkg/http`'s worker pool, where each request holds a worker thread for the whole upstream call, so it can only have as many upstream calls in flight as it has workers. Blood is therefore measured twice, with 4 workers (the same thread count as Rust) and with 190 workers (the most one pool allows on this machine).

These numbers are from one run of `DURATION=10s bench/run.sh` on an 8 vCPU Intel Xeon VM with 31 GB of RAM (Linux 6.8, Blood 0.0.23 with clang 18.1.8, rustc 1.101.0). The load generator and the mock ran on the same machine as the gateway. CPU seconds cover the warmup and the measured run.

| upstream delay | body | connections | gateway | req/s | p50 ms | p99 ms | max ms | errors | peak RSS MB | CPU s |
|---|---|---|---|---|---|---|---|---|---|---|
| 0 ms | small | 16 | blood (4 threads) | 17006 | 0.855 | 10.857 | 41.058 | 0 | 9 | 31.1 |
| 0 ms | small | 16 | blood (190 threads) | 10231 | 1.285 | 30.112 | 79.860 | 0 | 67 | 35.1 |
| 0 ms | small | 16 | rust (4 threads) | 30504 | 0.503 | 3.432 | 18.823 | 0 | 8 | 46.8 |
| 0 ms | small | 64 | blood (4 threads) | 16851 | 3.533 | 14.326 | 33.805 | 0 | 10 | 31.1 |
| 0 ms | small | 64 | blood (190 threads) | 12410 | 4.933 | 16.456 | 39.342 | 0 | 74 | 41.0 |
| 0 ms | small | 64 | rust (4 threads) | 31620 | 1.942 | 8.671 | 50.839 | 0 | 13 | 46.4 |
| 0 ms | small | 256 | blood (4 threads) | 18135 | 13.660 | 24.911 | 58.164 | 0 | 12 | 31.7 |
| 0 ms | small | 256 | blood (190 threads) | 12015 | 20.202 | 677.070 | 1099.596 | 0 | 102 | 41.2 |
| 0 ms | small | 256 | rust (4 threads) | 31256 | 7.739 | 30.566 | 105.101 | 0 | 27 | 45.4 |
| 0 ms | large | 16 | blood (4 threads) | 8751 | 1.676 | 10.395 | 36.263 | 0 | 11 | 45.1 |
| 0 ms | large | 16 | blood (190 threads) | 8518 | 1.703 | 19.710 | 70.100 | 0 | 97 | 56.0 |
| 0 ms | large | 16 | rust (4 threads) | 3861 | 4.012 | 13.065 | 75.883 | 0 | 19 | 43.4 |
| 0 ms | large | 64 | blood (4 threads) | 8868 | 6.587 | 18.200 | 38.000 | 0 | 13 | 45.6 |
| 0 ms | large | 64 | blood (190 threads) | 8602 | 7.015 | 31.066 | 90.471 | 0 | 106 | 58.2 |
| 0 ms | large | 64 | rust (4 threads) | 3620 | 16.746 | 55.551 | 176.496 | 0 | 44 | 43.6 |
| 0 ms | large | 256 | blood (4 threads) | 9471 | 23.773 | 139.677 | 217.297 | 0 | 22 | 45.5 |
| 0 ms | large | 256 | blood (190 threads) | 7865 | 31.442 | 68.629 | 121.848 | 0 | 144 | 54.7 |
| 0 ms | large | 256 | rust (4 threads) | 3069 | 79.004 | 288.208 | 588.967 | 0 | 152 | 43.3 |
| 20 ms | small | 16 | blood (4 threads) | 183 | 86.452 | 97.808 | 165.170 | 0 | 9 | 0.8 |
| 20 ms | small | 16 | blood (190 threads) | 720 | 21.950 | 29.125 | 42.126 | 0 | 56 | 3.0 |
| 20 ms | small | 16 | rust (4 threads) | 698 | 21.874 | 38.108 | 85.816 | 0 | 8 | 3.4 |
| 20 ms | small | 64 | blood (4 threads) | 175 | 348.122 | 688.618 | 780.385 | 0 | 9 | 1.0 |
| 20 ms | small | 64 | blood (190 threads) | 2836 | 21.976 | 32.704 | 44.781 | 0 | 63 | 10.9 |
| 20 ms | small | 64 | rust (4 threads) | 2896 | 21.898 | 26.777 | 33.962 | 0 | 13 | 5.1 |
| 20 ms | small | 256 | blood (4 threads) | 159 | 1391.648 | 1919.363 | 1988.764 | 136 | 12 | 0.9 |
| 20 ms | small | 256 | blood (190 threads) | 7718 | 30.642 | 83.909 | 172.520 | 0 | 83 | 27.1 |
| 20 ms | small | 256 | rust (4 threads) | 9898 | 22.622 | 57.050 | 94.569 | 0 | 31 | 19.8 |
| 20 ms | large | 16 | blood (4 threads) | 177 | 87.812 | 112.099 | 176.922 | 0 | 10 | 2.2 |
| 20 ms | large | 16 | blood (190 threads) | 702 | 22.467 | 27.594 | 38.233 | 0 | 83 | 6.6 |
| 20 ms | large | 16 | rust (4 threads) | 699 | 22.480 | 33.400 | 45.142 | 0 | 22 | 8.3 |
| 20 ms | large | 64 | blood (4 threads) | 175 | 352.222 | 597.581 | 698.255 | 0 | 14 | 1.7 |
| 20 ms | large | 64 | blood (190 threads) | 2759 | 22.397 | 35.803 | 59.933 | 0 | 98 | 24.0 |
| 20 ms | large | 64 | rust (4 threads) | 2504 | 23.775 | 50.638 | 89.924 | 0 | 49 | 36.2 |
| 20 ms | large | 256 | blood (4 threads) | 151 | 1459.812 | 1926.238 | 1991.121 | 144 | 32 | 2.3 |
| 20 ms | large | 256 | blood (190 threads) | 7342 | 33.822 | 54.547 | 1046.080 | 0 | 132 | 53.1 |
| 20 ms | large | 256 | rust (4 threads) | 2636 | 90.242 | 181.186 | 251.119 | 0 | 143 | 43.0 |

What the run shows.

With no upstream delay the gateway's own CPU cost is the limit. Rust handled about 1.8 times the requests of Blood on the small body (about 31k against 17k req/s). On the large body it was the other way round, with Blood at about 8.8k req/s against 3.6k for Rust. Most of the large-body work is JSON, and the Rust gateway parses into `serde_json::Value` and rebuilds a second `Value` tree, while the Blood gateway writes the Converse body straight from views over the parsed input. That is a difference in how this POC was written and a typed, borrowing Rust translation would likely close much of it.

With a 20 ms upstream, which is closer to a real model call, concurrency is the limit. Blood with 4 workers is capped near 4 / 0.022 s, about 180 req/s, and timed out at 256 connections. With 190 workers it matched Rust up to 64 connections. At 256 connections it is capped by its 190 workers on the small body (7.7k against 9.9k req/s), and it is ahead on the large body where Rust's 4 threads are CPU bound (7.3k against 2.6k req/s). Blood with 190 workers was free to use all 8 cores while Rust was held to 4 threads, so compare CPU seconds alongside req/s.

Blood's peak memory grows with the worker count (56 to 144 MB at 190 workers), and Rust's grows with connections and body size (8 to 152 MB).

Treat these as a first reading. It is a single run on a shared VM with a loopback mock, and neither implementation has been profiled or tuned.

## Layout

`blood/main.blood` is the Blood gateway and `blood/main_tests.blood` holds its tests. `rust/src/main.rs` is the Rust gateway and `rust/src/bin/mock_bedrock.rs` is the mock upstream. `bench/` holds the parity check, the benchmark script, and the request bodies.
