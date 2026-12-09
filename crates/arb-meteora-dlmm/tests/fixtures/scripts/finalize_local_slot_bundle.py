#!/usr/bin/env python3
"""Patch an existing live_mainnet/slot-* dir into a same-slot test bundle (no RPC)."""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
from pathlib import Path

FIXTURES = Path(__file__).resolve().parents[1]
REPO_ROOT = FIXTURES.parents[3]
LB_PAIR = "EtAdVRLFH22rjWh3mcUasKFF27WtHhsaCvK27tPFFWig"
EXAMPLE = REPO_ROOT / "target/debug/examples/list_swap_bin_arrays.exe"
SLOT_DIR = FIXTURES / "live_mainnet" / "slot-479042184"
SDK_BIN3 = (
    FIXTURES
    / "sdk_mainnet"
    / LB_PAIR
    / "bin_array_3.bin"
)

# Adapter walk for Y→X 100k historically needed this pubkey in addition to SDK list.
EXTRA_BIN = "DTMpP9nUdBvJurud1QDKCD1vNpEe8i43ZmZ84NaMBacK"


def list_bins(lb_pair_bin: Path) -> list[str]:
    if not EXAMPLE.exists():
        subprocess.run(
            ["cargo", "build", "-q", "-p", "arb-meteora-dlmm", "--example", "list_swap_bin_arrays"],
            cwd=REPO_ROOT,
            check=True,
        )
    proc = subprocess.run(
        [
            str(EXAMPLE),
            str(lb_pair_bin),
            LB_PAIR,
            "false",
            "8",
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    lines = [ln.strip() for ln in proc.stdout.splitlines() if ln.strip()]
    if EXTRA_BIN not in lines:
        lines.append(EXTRA_BIN)
    return lines


def map_legacy_bin(slot_dir: Path, pk: str) -> Path | None:
    legacy = {
        "5Sm2ecMeqohRkNpFJPWSqHL1BkA7AEW4ck8TmdF1gD4t": slot_dir / "bin_array_1.bin",
        "E6gur9Jw8675DCR7GpJVhoSrkruRgt8EdEVqLAc5RLUt": slot_dir / "bin_array_2.bin",
    }
    if pk in legacy and legacy[pk].is_file():
        return legacy[pk]
    if pk == EXTRA_BIN and SDK_BIN3.is_file():
        return SDK_BIN3
    target = slot_dir / f"bin_array_{pk[:8]}.bin"
    return target if target.is_file() else None


def main() -> int:
    if not SLOT_DIR.is_dir():
        print(f"missing {SLOT_DIR}", file=sys.stderr)
        return 1
    lb = SLOT_DIR / "lb_pair.bin"
    if not lb.is_file():
        return 1
    pubkeys = list_bins(lb)
    files: dict[str, str] = {}
    for pk in pubkeys:
        src = map_legacy_bin(SLOT_DIR, pk)
        if src is None:
            print(f"WARN no bytes for bin {pk}", file=sys.stderr)
            continue
        dst_name = f"bin_array_{pk[:8]}.bin"
        dst = SLOT_DIR / dst_name
        if src.resolve() != dst.resolve():
            shutil.copyfile(src, dst)
        files[f"bin_array_{pk}"] = dst_name

    with (SLOT_DIR / "manifest.json").open(encoding="utf-8") as fh:
        manifest = json.load(fh)
    manifest.update(
        {
            "same_slot_bundle": True,
            "block_time_unix": manifest.get("block_time_unix", 1_732_000_000),
            "quote_case": {"amount_in": 100_000, "swap_for_y": False},
            "accounts": {
                **manifest.get("accounts", {}),
                "bin_arrays": pubkeys,
            },
            "files": {**manifest.get("files", {}), **files},
            "note": "Finalized locally: core+2 bins @ slot 479042184; DTMp bin from sdk_mainnet adjunct.",
        }
    )
    (SLOT_DIR / "manifest.json").write_text(
        json.dumps(manifest, indent=2) + "\n",
        encoding="utf-8",
    )
    (FIXTURES / "live_mainnet" / "CANONICAL_SLOT.txt").write_text("479042184\n", encoding="utf-8")
    print(f"finalized {SLOT_DIR} bins={len(pubkeys)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())