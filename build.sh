#!/usr/bin/env bash
# Builds bin/lite-blood, bin/lite-rust, bin/mock-provider and bin/loadgen.
set -euo pipefail
root=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$root/bin"
(cd "$root/blood" && BLOOD_CC=${BLOOD_CC:-clang} blood build --release -o "$root/bin/lite-blood")
(cd "$root/rust" && cargo build --release)
cp "$root/rust/target/release/lite-rust" "$root/rust/target/release/mock-provider" "$root/rust/target/release/loadgen" "$root/bin/"
