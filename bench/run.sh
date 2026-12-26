#!/usr/bin/env bash
# Benchmarks the Blood and Rust gateways against the same mock Bedrock upstream.
# Usage: bench/run.sh    (env: DURATION=15s CONNS="16 64 256" DELAYS="0 20" BODIES="small large" WORKERS=4 BLOOD_WORKERS=190)
# Blood handles each request on a blocking worker thread, so its in-flight upstream calls are capped at its
# worker count. It is measured at WORKERS (same thread count as Rust) and at BLOOD_WORKERS (its per-pool maximum here).
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
duration=${DURATION:-15s}
conns=${CONNS:-"16 64 256"}
delays=${DELAYS:-"0 20"}
bodies=${BODIES:-"small large"}
workers=${WORKERS:-4}
blood_workers=${BLOOD_WORKERS:-190}
export AWS_ACCESS_KEY_ID=AKIDBENCH AWS_SECRET_ACCESS_KEY=bench-secret AWS_REGION=us-east-1
export GATEWAY_CONFIG="$root/config.json" BEDROCK_BASE_URL=http://127.0.0.1:9000
ulimit -n 65536 2>/dev/null || true
pids=()
cleanup() { for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT

wait_port() { for _ in $(seq 100); do (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return 0; sleep 0.1; done; echo "port $1 never opened" >&2; exit 1; }
wait_free() { while (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; do sleep 0.1; done; }

printf '| upstream delay | body | connections | gateway | req/s | p50 ms | p99 ms | max ms | errors | peak RSS MB | CPU s |\n'
printf '|---|---|---|---|---|---|---|---|---|---|---|\n'
for delay in $delays; do
  PORT=9000 DELAY_MS=$delay bin/mock-bedrock & mock=$!; pids+=("$mock"); wait_port 9000
  for body in $bodies; do
    for c in $conns; do
      for run in "blood $workers" "blood $blood_workers" "rust $workers"; do
        read -r gw w <<<"$run"
        port=8080; [ "$gw" = rust ] && port=8081
        wait_free $port
        PORT=$port WORKERS=$w LOG_FILE="/tmp/bench-$gw.jsonl" "bin/gateway-$gw" 2>/dev/null & pid=$!; pids+=("$pid"); wait_port $port
        : > "/tmp/bench-$gw.jsonl"
        BENCH_BODY="bench/$body.json" wrk -t4 -c"$c" -d2s -s bench/post.lua "http://127.0.0.1:$port/v1/messages" >/dev/null
        out=$(BENCH_BODY="bench/$body.json" wrk -t4 -c"$c" -d"$duration" -s bench/post.lua "http://127.0.0.1:$port/v1/messages" | grep '^RESULT')
        read -r _ rps p50 p99 max errs <<<"$out"
        rss=$(awk '/VmHWM/ {printf "%.0f", $2/1024}' "/proc/$pid/status")
        cpu=$(awk -v hz="$(getconf CLK_TCK)" '{printf "%.1f", ($14+$15)/hz}' "/proc/$pid/stat")
        kill "$pid"; wait "$pid" 2>/dev/null || true
        printf '| %s ms | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |\n' "$delay" "$body" "$c" "$gw ($w threads)" "$rps" "$p50" "$p99" "$max" "$errs" "$rss" "$cpu"
      done
    done
  done
  kill "$mock"; wait "$mock" 2>/dev/null || true
done
