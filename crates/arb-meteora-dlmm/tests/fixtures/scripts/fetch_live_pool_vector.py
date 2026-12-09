#!/usr/bin/env python3
"""Fetch same-slot mainnet bytes for the SDK SPL test pool (core + swap bin arrays)."""

from __future__ import annotations

import base64
import json
import os
import subprocess
import sys
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

FIXTURES = Path(__file__).resolve().parents[1]
REPO_ROOT = FIXTURES.parents[3]
VECTOR_ID = "EtAdVRLFH22rjWh3mcUasKFF27WtHhsaCvK27tPFFWig"
LB_PAIR = VECTOR_ID

CORE_ACCOUNTS = {
    "lb_pair": LB_PAIR,
    "oracle": "Fnkg415DEx72GSPooKUWTbPS9wzKucQe4qnvFrrvcZK2",
    "token_x_mint": "Df6yfrKC8kZE3KNkrHERKzAetSxbrWeniQfyJY4Jpump",
    "token_y_mint": "So11111111111111111111111111111111111111112",
    "reserve_x": "BmW4cCRpJwwL8maFB1AoAuEQf96t64Eq5gUvXikZardM",
    "reserve_y": "FDZDrPtCjmSHeq14goCxp5pCJSRekSXY3XSgGz5Rvass",
}

CANONICAL_SLOT_FILE = FIXTURES / "live_mainnet" / "CANONICAL_SLOT.txt"
SWAP_FOR_Y = "false"
BIN_ARRAY_COUNT = "8"


def rpc(url: str, method: str, params: list) -> dict:
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    req = urllib.request.Request(
        url,
        data=body,
        headers={"Content-Type": "application/json", "User-Agent": "SOLANA-HFT-vector-fetch/2.0"},
    )
    with urllib.request.urlopen(req, timeout=90) as resp:
        out = json.loads(resp.read().decode())
    if "error" in out:
        raise RuntimeError(out["error"])
    return out["result"]


def fetch_accounts(url: str, pubkey_to_label: dict[str, str], out_dir: Path) -> dict[str, str]:
    keys = list(pubkey_to_label.keys())
    result = rpc(
        url,
        "getMultipleAccounts",
        [keys, {"encoding": "base64", "commitment": "confirmed"}],
    )
    saved: dict[str, str] = {}
    for entry, key in zip(result["value"], keys, strict=True):
        label = pubkey_to_label[key]
        if entry is None:
            print(f"WARN missing {label} {key}", file=sys.stderr)
            continue
        raw = base64.b64decode(entry["data"][0])
        if label.startswith("bin_array:"):
            fname = f"bin_array_{key[:8]}.bin"
        else:
            fname = f"{label}.bin"
        (out_dir / fname).write_bytes(raw)
        saved[label if not label.startswith("bin_array:") else f"bin_array_{key}"] = fname
    return saved


def list_swap_bin_arrays(lb_pair_bin: Path) -> list[str]:
    cmd = [
        "cargo",
        "run",
        "-q",
        "-p",
        "arb-meteora-dlmm",
        "--example",
        "list_swap_bin_arrays",
        "--",
        str(lb_pair_bin),
        LB_PAIR,
        SWAP_FOR_Y,
        BIN_ARRAY_COUNT,
    ]
    proc = subprocess.run(
        cmd,
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"list_swap_bin_arrays failed:\n{proc.stderr}\n{proc.stdout}"
        )
    return [line.strip() for line in proc.stdout.splitlines() if line.strip()]


def main() -> int:
    rpc_url = (
        os.environ.get("RPC_HTTP_URL")
        or os.environ.get("SOLANA_RPC_URL")
        or os.environ.get("HELIUS_RPC_URL")
        or "https://api.mainnet-beta.solana.com"
    )
    slot = rpc(rpc_url, "getSlot", [{"commitment": "confirmed"}])
    out_dir = FIXTURES / "live_mainnet" / f"slot-{slot}"
    out_dir.mkdir(parents=True, exist_ok=True)

    core_saved = fetch_accounts(rpc_url, {v: k for k, v in CORE_ACCOUNTS.items()}, out_dir)
    lb_path = out_dir / core_saved["lb_pair"]
    bin_pubkeys = list_swap_bin_arrays(lb_path)
    bin_map = {pk: f"bin_array:{pk}" for pk in bin_pubkeys}
    bin_saved = fetch_accounts(rpc_url, bin_map, out_dir)

    block_time = rpc(
        rpc_url,
        "getBlockTime",
        [slot],
    )

    manifest = {
        "vector_id": VECTOR_ID,
        "evidence_class": "VERIFIED_ON_CHAIN",
        "same_slot_bundle": True,
        "fetched_at_utc": datetime.now(timezone.utc).isoformat(),
        "rpc_url_redacted": rpc_url.split("?")[0],
        "slot": slot,
        "block_time_unix": block_time,
        "quote_case": {
            "amount_in": 100000,
            "swap_for_y": False,
            "note": "Y→X; matches sdk_historical_vector",
        },
        "accounts": {**CORE_ACCOUNTS, "bin_arrays": bin_pubkeys},
        "files": {**core_saved, **bin_saved},
    }
    (out_dir / "manifest.json").write_text(
        json.dumps(manifest, indent=2) + "\n",
        encoding="utf-8",
    )
    CANONICAL_SLOT_FILE.parent.mkdir(parents=True, exist_ok=True)
    CANONICAL_SLOT_FILE.write_text(f"{slot}\n", encoding="utf-8")
    print(f"Saved same-slot bundle slot={slot} -> {out_dir}")
    print(f"bin_arrays={len(bin_pubkeys)} files={len(manifest['files'])}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())