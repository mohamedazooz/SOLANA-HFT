#!/usr/bin/env bash
set -euo pipefail
REV="1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1"
ROOT="${CARGO_HOME:-$HOME/.cargo}/git/checkouts"
CHECKOUT=$(find "$ROOT" -maxdepth 3 -type d -name '1532e54' -path '*/dlmm-sdk-*' 2>/dev/null | head -1)
if [[ -z "$CHECKOUT" ]]; then
  echo "dlmm-sdk checkout not found; run cargo fetch -p arb-meteora-dlmm" >&2
  exit 1
fi
cd "$CHECKOUT"
cargo test -p commons --test integration test_swap -- --nocapture
cargo test -p commons --test integration test_swap_exact_out -- --nocapture