#!/usr/bin/env python3
"""
Probe WebSocket endpoints from an operator .env and write WS_URL + WS_FALLBACK_URLS.
Reads existing KEY=value lines only; never prints API keys (hosts logged).
Run on the VPS against /opt/solana-hft/.env — do not commit secrets into the repo.
"""
from __future__ import annotations

import json
import re
import socket
import ssl
import sys
import urllib.parse
from pathlib import Path

WS_SOURCE_KEYS = (
    "HELIUS_WS_URL",
    "HELIUS_WSS_URL",
    "HELIUS_WS_URL_1",
    "HELIUS_WS_URL_2",
    "SOLAMI_WS_URL",
    "SOLANA_WS_PRIMARY",
    "SOLANA_WS_URL",
    "SOLANA_WS_1_URL",
    "SOLANA_WS_2_URL",
    "SOLANA_WS_3_URL",
    "SOLANA_WS_FALLBACK_1",
    "SOLANA_WS_FALLBACK_2",
    "SOLANA_MAINNET_PUBLIC_WS",
    "SOLANA_PUBLICNODE_WS",
    "ALCHEMY_WS_URL",
    "WS_URL",
)

FALLBACK_CSV_KEY = "WS_FALLBACK_URLS"

# Host substrings excluded from auto-wiring (non–Solana JSON-RPC pubsub or test hooks).
EXCLUDED_HOST_FRAGMENTS = (
    "pumpdev",
    "pumpportal",
)


def parse_env(path: Path) -> dict[str, str]:
    out: dict[str, str] = {}
    for line in path.read_text().splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, value = line.split("=", 1)
        out[key] = value.strip().strip('"').strip("'")
    return out


def host_of(url: str) -> str:
    parsed = urllib.parse.urlparse(url)
    return parsed.netloc or url[:48]


def tier(url: str) -> int:
    host = host_of(url).lower()
    if "helius" in host:
        return 0
    if "solami" in host:
        return 1
    return 2


def collect_urls(env: dict[str, str]) -> list[str]:
    ordered: list[str] = []
    seen: set[str] = set()
    for key in WS_SOURCE_KEYS:
        value = env.get(key, "").strip()
        if not value or not value.startswith(("ws://", "wss://")):
            continue
        if any(x in host_of(value).lower() for x in EXCLUDED_HOST_FRAGMENTS):
            continue
        if value not in seen:
            seen.add(value)
            ordered.append(value)
    csv = env.get(FALLBACK_CSV_KEY, "")
    for part in csv.split(","):
        value = part.strip()
        if value.startswith(("ws://", "wss://")) and value not in seen:
            seen.add(value)
            ordered.append(value)
    return ordered


def probe_slot_subscribe(url: str, timeout_s: float = 8.0) -> bool:
    try:
        import websocket  # type: ignore
    except ImportError:
        return probe_slot_subscribe_raw(url, timeout_s)

    try:
        ws = websocket.create_connection(url, timeout=timeout_s)
        ws.send(json.dumps({"jsonrpc": "2.0", "id": 1, "method": "slotSubscribe"}))
        raw = ws.recv()
        ws.close()
        return '"result"' in raw or "subscription" in raw
    except Exception:
        return False


def probe_slot_subscribe_raw(url: str, timeout_s: float) -> bool:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme not in ("ws", "wss"):
        return False
    host = parsed.hostname
    port = parsed.port or (443 if parsed.scheme == "wss" else 80)
    if not host:
        return False
    path = parsed.path or "/"
    if parsed.query:
        path = f"{path}?{parsed.query}"
    request = (
        f"GET {path} HTTP/1.1\r\n"
        f"Host: {host}\r\n"
        "Upgrade: websocket\r\n"
        "Connection: Upgrade\r\n"
        "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
        "Sec-WebSocket-Version: 13\r\n"
        "\r\n"
    ).encode()
    try:
        sock = socket.create_connection((host, port), timeout=timeout_s)
        if parsed.scheme == "wss":
            ctx = ssl.create_default_context()
            sock = ctx.wrap_socket(sock, server_hostname=host)
        sock.sendall(request)
        sock.settimeout(timeout_s)
        header = sock.recv(4096)
        sock.close()
        return b"101" in header.split(b"\r\n", 1)[0]
    except Exception:
        return False


def merge_keys(path: Path, updates: dict[str, str]) -> None:
    text = path.read_text()
    out: list[str] = []
    seen: set[str] = set()
    for line in text.splitlines():
        if "=" in line and not line.strip().startswith("#"):
            key = line.split("=", 1)[0]
            if key in updates:
                out.append(f"{key}={updates[key]}")
                seen.add(key)
                continue
        out.append(line)
    for key, value in updates.items():
        if key not in seen:
            out.append(f"{key}={value}")
    path.write_text("\n".join(out) + "\n")


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: wire_ws_fallbacks.py /path/to/.env", file=sys.stderr)
        return 2
    path = Path(sys.argv[1])
    env = parse_env(path)
    candidates = collect_urls(env)
    if not candidates:
        print("no ws:// or wss:// URLs found in env", file=sys.stderr)
        return 1

    working: list[str] = []
    for url in sorted(candidates, key=lambda u: (tier(u), host_of(u))):
        if any(x in host_of(url).lower() for x in EXCLUDED_HOST_FRAGMENTS):
            continue
        ok = probe_slot_subscribe(url)
        print(f"probe host={host_of(url)} ok={ok}")
        if ok:
            working.append(url)

    if not working:
        print("no working WebSocket endpoints; leaving .env unchanged", file=sys.stderr)
        return 1

    working.sort(key=lambda u: (tier(u), host_of(u)))

    deduped: list[str] = []
    seen_hosts: set[str] = set()
    for url in working:
        host = host_of(url).lower()
        if host in seen_hosts:
            continue
        seen_hosts.add(host)
        deduped.append(url)

    primary = deduped[0]
    fallbacks = deduped[1:]
    merge_keys(
        path,
        {
            "WS_URL": primary,
            FALLBACK_CSV_KEY: ",".join(fallbacks),
        },
    )
    print(
        f"set WS_URL host={host_of(primary)} "
        f"fallbacks={len(fallbacks)} hosts={[host_of(u) for u in fallbacks]}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())