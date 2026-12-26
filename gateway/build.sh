#!/usr/bin/env bash
# Builds bin/lite-blood, bin/lite-rust and bin/mock-provider.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$root/bin"
(cd "$root/gateway/blood" && BLOOD_CC=${BLOOD_CC:-clang} blood build --release -o "$root/bin/lite-blood")
(cd "$root/gateway/rust" && cargo build --release)
cp "$root/gateway/rust/target/release/lite-rust" "$root/gateway/rust/target/release/mock-provider" "$root/bin/"
