#!/usr/bin/env bash
# Builds bin/gateway-blood, bin/gateway-rust and bin/mock-bedrock.
set -euo pipefail
root=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$root/bin"
(cd "$root/blood" && BLOOD_CC=${BLOOD_CC:-clang} blood build --release -o "$root/bin/gateway-blood")
(cd "$root/rust" && cargo build --release)
cp "$root/rust/target/release/gateway-rust" "$root/rust/target/release/mock-bedrock" "$root/rust/target/release/loadgen" "$root/bin/"
