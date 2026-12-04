#!/usr/bin/env bash
set -euo pipefail
if [[ $EUID -ne 0 ]]; then
  echo "Run with sudo: sudo $0" >&2
  exit 1
fi
ROOT="$(cd -- "$(dirname -- "$0")/../.." && pwd)"
[[ -x "$ROOT/target/release/bot" ]] || { echo "Missing target/release/bot; run build-release.sh as the build user first." >&2; exit 1; }
[[ -x "$ROOT/target/release/scan_multi" ]] || { echo "Missing target/release/scan_multi; run build-release.sh as the build user first." >&2; exit 1; }

install -d -o root -g root -m 0755 /opt/solana-hft/bin
install -d -o solana-hft -g solana-hft -m 0750 /var/lib/solana-hft
install -d -o root -g root -m 0755 /etc/solana-hft
install -o root -g root -m 0755 "$ROOT/target/release/bot" /opt/solana-hft/bin/bot
install -o root -g root -m 0755 "$ROOT/target/release/scan_multi" /opt/solana-hft/bin/scan_multi
install -o root -g root -m 0644 "$ROOT/deploy/vps/solana-hft-scanner-devnet.service" /etc/systemd/system/solana-hft-scanner-devnet.service
if [[ ! -f /etc/solana-hft/scanner.devnet.env ]]; then
  install -o root -g solana-hft -m 0640 "$ROOT/deploy/vps/scanner.devnet.env.example" /etc/solana-hft/scanner.devnet.env
fi
systemctl daemon-reload
systemctl restart solana-hft
systemctl --no-pager --full status solana-hft
echo "Devnet scanner installed but not enabled. Configure /etc/solana-hft/scanner.devnet.env, then:"
echo "  sudo systemctl enable --now solana-hft-scanner-devnet"
