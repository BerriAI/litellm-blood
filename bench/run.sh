#!/usr/bin/env bash
# Benchmarks the Blood and Rust gateways against the same mock Bedrock upstream and prints a Markdown table.
# Usage: bench/run.sh
#   env: RUNS=5 DURATION=10s CONNS="64 256" DELAYS="0 20" BODIES="small large"
#        GATEWAY_CPUS=0-3 LOAD_CPUS=4-5 MOCK_CPUS=6-7 WORKERS=4 BLOOD_WORKERS=190 RAW=/tmp/bench-raw.tsv
#
# Each gateway is pinned to GATEWAY_CPUS with taskset, so both get the same cores whatever their thread count.
# The load generator and the mock upstream are pinned to other cores.
# Blood handles each request on a blocking worker thread, so its in-flight upstream calls are capped at its
# worker count. It is measured with WORKERS threads (same as Rust) and with BLOOD_WORKERS threads.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
runs=${RUNS:-5}
duration=${DURATION:-10s}
conns=${CONNS:-"64 256"}
delays=${DELAYS:-"0 20"}
bodies=${BODIES:-"small large"}
gateway_cpus=${GATEWAY_CPUS:-0-3}
load_cpus=${LOAD_CPUS:-4-5}
mock_cpus=${MOCK_CPUS:-6-7}
workers=${WORKERS:-4}
blood_workers=${BLOOD_WORKERS:-190}
raw=${RAW:-/tmp/bench-raw.tsv}
export AWS_ACCESS_KEY_ID=AKIDBENCH AWS_SECRET_ACCESS_KEY=bench-secret AWS_REGION=us-east-1
export GATEWAY_CONFIG="$root/config.json" BEDROCK_BASE_URL=http://127.0.0.1:9000
ulimit -n 65536 2>/dev/null || true
pids=()
cleanup() { for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT

wait_port() { for _ in $(seq 100); do (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return 0; sleep 0.1; done; echo "port $1 never opened" >&2; exit 1; }
wait_free() { while (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; do sleep 0.1; done; }
load() { BENCH_BODY="bench/$1.json" taskset -c "$load_cpus" wrk -t2 -c"$2" -d"$3" -s bench/post.lua "http://127.0.0.1:$4/v1/messages"; }

: > "$raw"
for delay in $delays; do
  PORT=9000 DELAY_MS=$delay taskset -c "$mock_cpus" bin/mock-bedrock & mock=$!; pids+=("$mock"); wait_port 9000
  for body in $bodies; do
    for c in $conns; do
      for run in $(seq "$runs"); do
        for spec in "blood $workers" "blood $blood_workers" "rust $workers"; do
          read -r gw w <<<"$spec"
          port=8080; [ "$gw" = rust ] && port=8081
          wait_free $port
          PORT=$port WORKERS=$w LOG_FILE="/tmp/bench-$gw.jsonl" taskset -c "$gateway_cpus" "bin/gateway-$gw" 2>/dev/null & pid=$!; pids+=("$pid"); wait_port $port
          : > "/tmp/bench-$gw.jsonl"
          load "$body" "$c" 2s $port >/dev/null
          ticks0=$(awk '{print $14+$15}' "/proc/$pid/stat")
          out=$(load "$body" "$c" "$duration" $port | grep '^RESULT')
          ticks1=$(awk '{print $14+$15}' "/proc/$pid/stat")
          read -r _ rps p50 p90 p99 max errs <<<"$out"
          rss=$(awk '/VmHWM/ {printf "%.0f", $2/1024}' "/proc/$pid/status")
          cores=$(awk -v t=$((ticks1 - ticks0)) -v hz="$(getconf CLK_TCK)" -v d="${duration%s}" 'BEGIN {printf "%.2f", t/hz/d}')
          kill "$pid"; wait "$pid" 2>/dev/null || true
          printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$delay" "$body" "$c" "$gw" "$w" "$rps" "$p50" "$p90" "$p99" "$max" "$errs" "$rss" "$cores" >> "$raw"
        done
      done
    done
  done
  kill "$mock"; wait "$mock" 2>/dev/null || true
done
python3 bench/summarize.py "$raw"
