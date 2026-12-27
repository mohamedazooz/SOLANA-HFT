# Protocol knowledge bases

On-chain program math, account layouts, PDAs, fees, and swap semantics for
SOLANA-HFT adapters. These trees are **protocol references**. They cite pinned
SDK revisions and official sources. They are not a second implementation.

**Not here:** RPC vendors, WebSocket limits, Jito landing, MEV product claims,
or hardware notes. Those live under [`../dysnix/README.md`](../dysnix/README.md).

| Tree | Program | Purpose |
| --- | --- | --- |
| [`meteora-dlmm/`](meteora-dlmm/README.md) | `lb_clmm` (classic Meteora DLMM) | Accounts, bins, dynamic fees, swap walk, Token-2022, pinned `commons` revision |
| [`raydium/`](raydium/README.md) | Raydium CPMM and CLMM | Quote authority, instruction bounds, fee conflicts, and the 2026-12-15 docs mirror |
| [`pump/`](pump/README.md) | Pump.fun bonding curve (`6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P`) | Pinned IDL snapshot, buy/sell account order and discriminators, quote parity notes |

Repo-facing design notes that sit next to crates remain under `docs/meteora/`,
`docs/kamino/`, and similar paths. When the verified KB and older study notes
disagree, trust the pinned SDK and record the conflict in the protocol KB gap
analysis.