#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd -- "$(dirname -- "$0")/../.." && pwd)"
cd "$ROOT"
export SOLANA_CLUSTER=devnet
export SCAN_DEVNET_SMOKE_ONLY=1
export SCAN_DEVNET_SMOKE_SECONDS="${SCAN_DEVNET_SMOKE_SECONDS:-20}"
cargo run --locked -p bot --bin scan_multi
