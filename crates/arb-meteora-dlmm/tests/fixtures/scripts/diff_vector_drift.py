#!/usr/bin/env python3
"""Compare lb_pair.bin between same_slot_etad and a live_mainnet slot folder."""

from __future__ import annotations

import hashlib
import json
import sys
from pathlib import Path

FIXTURES = Path(__file__).resolve().parents[1]


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def manifest_slot(directory: Path) -> int | None:
    manifest = directory / "manifest.json"
    if not manifest.is_file():
        return None
    try:
        payload = json.loads(manifest.read_text(encoding="utf-8"))
        slot = payload.get("slot")
        return int(slot) if slot is not None else None
    except (OSError, ValueError, TypeError):
        return None


def main() -> int:
    canonical = FIXTURES / "same_slot_etad" / "lb_pair.bin"
    if len(sys.argv) < 2:
        live_dirs = sorted((FIXTURES / "live_mainnet").glob("slot-*"))
        if not live_dirs:
            print("usage: diff_vector_drift.py <live_mainnet/slot-N>")
            return 1
        live = live_dirs[-1] / "lb_pair.bin"
    else:
        live = Path(sys.argv[1])
        if live.is_dir():
            live = live / "lb_pair.bin"
    if not canonical.is_file() or not live.is_file():
        print("missing lb_pair.bin", file=sys.stderr)
        return 1
    c, l = sha256(canonical), sha256(live)
    canonical_slot = manifest_slot(canonical.parent)
    live_slot = manifest_slot(live.parent)
    print(f"canonical {canonical.parent.name} (slot={canonical_slot}): {c[:16]}…")
    print(f"live       {live.parent.name} (slot={live_slot}): {l[:16]}…")
    if canonical_slot is not None and live_slot is not None and canonical_slot != live_slot:
        print(
            "DIFFERENT SLOTS — pool state is expected to evolve; "
            "this is not a same-slot parity failure"
        )
        return 0
    if c == l:
        print("MATCH — identical lb_pair bytes at the same recorded slot")
        return 0
    print("DRIFT — same-slot lb_pair bytes differ; refresh the bundle or investigate")
    return 2


if __name__ == "__main__":
    raise SystemExit(main())