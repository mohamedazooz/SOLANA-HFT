#!/usr/bin/env python3
"""One-shot Telegram test from operator .env (no secrets printed)."""
import json
import sys
import urllib.parse
import urllib.request
from pathlib import Path


def load_env(path: Path) -> dict[str, str]:
    env: dict[str, str] = {}
    for line in path.read_text().splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        env[k] = v.strip().strip('"')
    return env


def main() -> int:
    path = Path(sys.argv[1] if len(sys.argv) > 1 else "/opt/solana-hft/.env")
    env = load_env(path)
    token = env.get("TELEGRAM_BOT_TOKEN", "")
    chat = env.get("TELEGRAM_CHAT_ID", "")
    if not token or not chat:
        print("telegram_disabled missing_token_or_chat_id")
        return 1
    interval = env.get("TELEGRAM_REPORT_INTERVAL_SECS", "300")
    text = (
        f"SOLANA-HFT VPS check: bot env ok. "
        f"Report interval={interval}s. "
        f"Expect full 5m summaries while the bot stays up."
    )
    url = f"https://api.telegram.org/bot{token}/sendMessage"
    body = json.dumps(
        {"chat_id": chat, "text": text, "disable_web_page_preview": True}
    ).encode()
    req = urllib.request.Request(
        url, data=body, headers={"Content-Type": "application/json"}, method="POST"
    )
    try:
        with urllib.request.urlopen(req, timeout=10) as resp:
            ok = json.load(resp).get("ok", False)
    except Exception as exc:
        print(f"telegram_send_failed {type(exc).__name__}")
        return 1
    print("telegram_send_ok" if ok else "telegram_send_rejected")
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())