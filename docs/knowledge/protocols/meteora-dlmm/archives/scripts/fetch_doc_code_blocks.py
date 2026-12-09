#!/usr/bin/env python3
"""Fetch Meteora lb_clmm doc pages and write fenced code blocks to archives/fetched/."""

from __future__ import annotations

import re
import sys
import urllib.error
import urllib.request
from datetime import date
from pathlib import Path

ARCHIVES_DIR = Path(__file__).resolve().parents[1]
FETCHED_DIR = ARCHIVES_DIR / "fetched"
MANIFEST = ARCHIVES_DIR / "MANIFEST.md"

# Slug -> URL (lb_clmm only)
PAGES: dict[str, str] = {
  # Developer — Rust / TypeScript
    "rust-integration-library": "https://docs.meteora.ag/developer-guides/dlmm/rust-integration/library.md",
    "rust-integration-cpi": "https://docs.meteora.ag/developer-guides/dlmm/rust-integration/cpi.md",
    "typescript-getting-started": "https://docs.meteora.ag/developer-guides/dlmm/typescript-sdk/getting-started.md",
    "typescript-examples": "https://docs.meteora.ag/developer-guides/dlmm/typescript-sdk/examples.md",
    "typescript-sdk-reference": "https://docs.meteora.ag/developer-guides/dlmm/typescript-sdk/reference.md",
    "developer-guide-index": "https://docs.meteora.ag/developer-guides/dlmm/index.md",
    "changelog": "https://docs.meteora.ag/developer-guides/dlmm/changelog.md",
    # On-chain reference
    "program-accounts": "https://docs.meteora.ag/developer-guides/dlmm/program/accounts.md",
    "program-instructions": "https://docs.meteora.ag/developer-guides/dlmm/program/instructions.md",
    "program-events": "https://docs.meteora.ag/developer-guides/dlmm/program/events.md",
    "program-errors": "https://docs.meteora.ag/developer-guides/dlmm/program/errors.md",
    # Product math and behavior
    "core-what-is-dlmm": "https://docs.meteora.ag/core-products/dlmm/what-is-dlmm.md",
    "core-formulas": "https://docs.meteora.ag/core-products/dlmm/formulas.md",
    "core-collect-fee-mode": "https://docs.meteora.ag/core-products/dlmm/collect-fee-mode.md",
    "core-token-2022": "https://docs.meteora.ag/core-products/dlmm/token-2022-support.md",
    "core-limit-order": "https://docs.meteora.ag/core-products/dlmm/limit-order.md",
    "core-dynamic-positions": "https://docs.meteora.ag/core-products/dlmm/dynamic-positions.md",
}

FENCE_RE = re.compile(r"```[^\n]*\n(.*?)```", re.DOTALL)


def fetch(url: str) -> str:
    req = urllib.request.Request(
        url,
        headers={"User-Agent": "SOLANA-HFT-KB-archive/1.0"},
    )
    with urllib.request.urlopen(req, timeout=120) as resp:
        return resp.read().decode("utf-8", errors="replace")


def extract_blocks(body: str) -> list[tuple[str, str]]:
    blocks: list[tuple[str, str]] = []
    for match in FENCE_RE.finditer(body):
        full = match.group(0)
        lang_line = full.split("\n", 1)[0]
        lang = lang_line.strip("`").strip() or "text"
        inner = match.group(1).rstrip("\n")
        if not inner.strip():
            continue
        blocks.append((lang, inner))
    return blocks


def write_snapshot(slug: str, url: str, body: str) -> Path:
    FETCHED_DIR.mkdir(parents=True, exist_ok=True)
    out = FETCHED_DIR / f"{slug}.snapshot.md"
    today = date.today().isoformat()
    header = (
        f"# Snapshot: {slug}\n\n"
        f"- **Source:** {url}\n"
        f"- **Fetched:** {today}\n\n"
        "---\n\n"
    )
    out.write_text(header + body, encoding="utf-8", newline="\n")
    return out


def write_output(slug: str, url: str, blocks: list[tuple[str, str]]) -> Path:
    FETCHED_DIR.mkdir(parents=True, exist_ok=True)
    out = FETCHED_DIR / f"{slug}.codes.md"
    today = date.today().isoformat()
    lines = [
        f"# Code blocks: {slug}",
        "",
        f"- **Source:** {url}",
        f"- **Fetched:** {today}",
        f"- **Blocks:** {len(blocks)}",
        "",
        "Narrative and tables: open the source URL. KB math: `02`–`04` in parent directory.",
        "",
    ]
    for i, (lang, code) in enumerate(blocks, start=1):
        lines.append(f"## Block {i} (`{lang}`)")
        lines.append("")
        lines.append(f"```{lang}")
        lines.append(code)
        lines.append("```")
        lines.append("")
    out.write_text("\n".join(lines), encoding="utf-8", newline="\n")
    return out


def main() -> int:
    failures: list[str] = []
    for slug, url in PAGES.items():
        try:
            body = fetch(url)
            blocks = extract_blocks(body)
            path = write_output(slug, url, blocks)
            snap = write_snapshot(slug, url, body)
            print(
                f"OK {slug}: {len(blocks)} blocks -> {path.name}, snapshot -> {snap.name}"
            )
        except (urllib.error.URLError, TimeoutError) as e:
            failures.append(f"{slug}: {e}")
            print(f"FAIL {slug}: {e}", file=sys.stderr)
    if failures:
        print(f"\n{len(failures)} page(s) failed.", file=sys.stderr)
        return 1
    print(f"\nWrote {len(PAGES)} pages ({len(PAGES) * 2} files) under {FETCHED_DIR}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())