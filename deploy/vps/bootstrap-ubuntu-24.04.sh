#!/usr/bin/env bash
set -euo pipefail

if [[ $EUID -ne 0 ]]; then
  echo "Run with sudo: sudo $0" >&2
  exit 1
fi

apt-get update
DEBIAN_FRONTEND=noninteractive apt-get install -y \
  build-essential clang cmake pkg-config libssl-dev ca-certificates curl git jq \
  protobuf-compiler libudev-dev

BUILD_USER="${SUDO_USER:-}"
if [[ -z "$BUILD_USER" || "$BUILD_USER" == "root" ]]; then
  echo "Run this script through sudo from the non-root account that owns the checkout." >&2
  exit 1
fi

if ! sudo -u "$BUILD_USER" -H bash -lc 'command -v rustup >/dev/null 2>&1'; then
  sudo -u "$BUILD_USER" -H sh -c 'curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable --component rustfmt --component clippy'
fi
sudo -u "$BUILD_USER" -H bash -lc 'rustup update stable && rustup component add rustfmt clippy'

id -u solana-hft >/dev/null 2>&1 || useradd --system --home /var/lib/solana-hft --create-home --shell /usr/sbin/nologin solana-hft
install -d -o solana-hft -g solana-hft -m 0750 /opt/solana-hft/bin
install -d -o solana-hft -g solana-hft -m 0750 /var/lib/solana-hft/data
install -d -o root -g solana-hft -m 0750 /etc/solana-hft

SCRIPT_DIR="$(cd -- "$(dirname -- "$0")" && pwd)"
install -m 0644 "$SCRIPT_DIR/solana-hft.service" /etc/systemd/system/solana-hft.service
if [[ ! -f /etc/solana-hft/config.json ]]; then
  install -o root -g solana-hft -m 0640 "$SCRIPT_DIR/config.shadow.example.json" /etc/solana-hft/config.json
fi
if [[ ! -f /etc/solana-hft/bot.env ]]; then
  install -o root -g solana-hft -m 0640 "$SCRIPT_DIR/bot.env.example" /etc/solana-hft/bot.env
fi
systemctl daemon-reload
systemctl enable solana-hft.service

echo "Bootstrap complete. Edit /etc/solana-hft/config.json and bot.env, then build and install the release binary."
echo "Do not start the service until REPLACE_* values are configured."
