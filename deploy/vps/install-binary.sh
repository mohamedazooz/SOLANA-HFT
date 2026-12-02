#!/usr/bin/env bash
set -euo pipefail
if [[ $EUID -ne 0 ]]; then
  echo "Run with sudo: sudo $0" >&2
  exit 1
fi
ROOT="$(cd -- "$(dirname -- "$0")/../.." && pwd)"
[[ -x "$ROOT/target/release/bot" ]] || { echo "Missing target/release/bot; run build-release.sh as the build user first." >&2; exit 1; }
install -o root -g root -m 0755 "$ROOT/target/release/bot" /opt/solana-hft/bin/bot
systemctl restart solana-hft
systemctl --no-pager --full status solana-hft
