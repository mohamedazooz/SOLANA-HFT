#!/usr/bin/env python3
from pathlib import Path
import re
ROOT = Path(__file__).resolve().parents[2]
for crate in ["arb-meteora-dlmm", "arb-damm-v2", "arb-raydium", "arb-raydium-amm-v4", "arb-raydium-stable", "arb-kamino-klend", "arb-ingestion", "arb-strategy", "arb-tx", "arb-pool-filter"]:
    src = ROOT / "crates" / crate / "src"
    if not src.exists():
        print(crate, "NO SRC"); continue
    n = 0
    for p in src.rglob("*.rs"):
        n += len(re.findall(r"#\[test\]", p.read_text(encoding="utf-8", errors="ignore")))
    print(crate, n)
# bot scan_multi tests
src = ROOT / "apps" / "bot" / "src" / "scanner" / "scan_multi"
n = 0
for p in src.rglob("*.rs"):
    n += len(re.findall(r"#\[test\]", p.read_text(encoding="utf-8", errors="ignore")))
print("bot-scan_multi", n)
