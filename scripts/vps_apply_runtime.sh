#!/bin/bash
# Run on VPS only. Updates WS fallbacks, Telegram interval, restarts bot.
set -euo pipefail
ENV_FILE="${1:-/opt/solana-hft/.env}"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
python3 "${SCRIPT_DIR}/wire_ws_fallbacks.py" "$ENV_FILE" || true
python3 "${SCRIPT_DIR}/merge_env_keys.py" /dev/stdin "$ENV_FILE" <<'EOF'
TELEGRAM_REPORT_INTERVAL_SECS=300
EOF
sudo systemctl restart solana-hft
sleep 4
systemctl is-active solana-hft
grep -E '^(WS_URL|WS_FALLBACK_URLS|TELEGRAM_REPORT_INTERVAL_SECS)=' "$ENV_FILE" | cut -d= -f1
echo "--- recent log ---"
tail -5 /opt/solana-hft/logs/bot.log