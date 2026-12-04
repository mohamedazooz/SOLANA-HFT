#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd -- "$(dirname -- "$0")/../.." && pwd)"
cd "$ROOT"

export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
if [[ ${HFT_NATIVE_CPU:-0} == 1 ]]; then
  export RUSTFLAGS="${RUSTFLAGS:-} -C target-cpu=native"
  echo "Building CPU-specialized binaries for this VPS CPU; do not copy them to a different CPU generation."
fi
echo "Rust: $(rustc --version)"
echo "Cargo: $(cargo --version)"
echo "Build jobs: $CARGO_BUILD_JOBS"

cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --all-targets --locked
cargo build --release --locked -p bot --bin bot --bin scan_multi

echo "Build and validation passed."
echo "Engine binary: $ROOT/target/release/bot"
echo "Read-only scanner binary: $ROOT/target/release/scan_multi"
echo "Install with: sudo deploy/vps/install-binary.sh"
