#!/usr/bin/env python3
"""Compare lb_pair.bin between same_slot_etad and a live_mainnet slot folder."""

from __future__ import annotations

import hashlib
import sys
from pathlib import Path

FIXTURES = Path(__file__).resolve().parents[1]


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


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
    print(f"canonical {canonical.parent.name}: {c[:16]}…")
    print(f"live       {live.parent.name}: {l[:16]}…")
    if c == l:
        print("MATCH — no lb_pair drift")
        return 0
    print("DRIFT — pool state changed; refresh same_slot or investigate")
    return 2


if __name__ == "__main__":
    raise SystemExit(main())