# Knowledge bases

Research notes for agents. These files summarize public sources. They are not a second specification, and they do not override `AGENTS.md`, ADRs, or crate ownership.

Load only the files that match the task.

## Dedicated folders

| Folder | What belongs here |
| --- | --- |
| [`meteora-dlmm/`](meteora-dlmm/README.md) | Short entry. Canonical `lb_clmm` notes are [`protocols/meteora-dlmm/`](protocols/meteora-dlmm/README.md) |
| [`dysnix/`](dysnix/README.md) | Dysnix and RPC Fast only: RPC, WebSocket, Jito, MEV, shreds, pricing. Topic tags are in [`dysnix/RESEARCH_INDEX.md`](dysnix/RESEARCH_INDEX.md) |

## Trees

| Tree | One-line purpose |
| --- | --- |
| [`protocols/`](protocols/README.md) | On-chain DEX/program math, layouts, and pinned SDK evidence for adapter crates |
| [`protocols/meteora-dlmm/`](protocols/meteora-dlmm/README.md) | `lb_clmm` accounts, bins, fees, swap math, pinned `commons`, **SDK/repo code indexes** |
| [`dysnix/`](dysnix/README.md) | RPC, WebSocket, Jito, MEV, streaming products, and vendor infrastructure claims |
| [`../meteora/00-index.md`](../meteora/00-index.md) | Repo-facing DLMM study notes next to the adapter (not the verified protocol KB) |

## Where to look

| Need | Read | Do not use for |
| --- | --- | --- |
| DLMM bin math, PDAs, fees | [`protocols/meteora-dlmm/`](protocols/meteora-dlmm/README.md) | RPC vendor selection, shreds, or Jito packaging |
| Ingestion, landing, providers | [`dysnix/`](dysnix/README.md) | Meteora DLMM formulas or PDA layouts |
| All protocol KB trees | [`protocols/README.md`](protocols/README.md) | Infrastructure vendor benchmarks |

Dysnix articles name Meteora DLMM as a venue. Pool math stays in
`protocols/meteora-dlmm/`. Ingestion and landing notes stay in `dysnix/`.

## Ingestion rule for this repository

Production account ingestion is JSON-RPC WebSocket (`accountSubscribe` / `slotSubscribe`). Yellowstone gRPC, ShredStream, TxStream, and paid sender products are documented under `dysnix/` as **future options only**. They are not approved production dependencies. The gRPC worker in `apps/bot/src/yellowstone_grpc.rs` does not subscribe: if `GRPC_ENDPOINT` is set it logs that updates still come from WebSocket only.

## Start here

- Protocol index: [`protocols/README.md`](protocols/README.md)
- DLMM index: [`protocols/meteora-dlmm/README.md`](protocols/meteora-dlmm/README.md)
- Raydium index: [`protocols/raydium/README.md`](protocols/raydium/README.md)
- Dysnix index: [`dysnix/README.md`](dysnix/README.md)
- Dysnix inventory: [`dysnix/RESEARCH_INDEX.md`](dysnix/RESEARCH_INDEX.md)
- What not to change in production: [`dysnix/RECOMMENDATIONS_FOR_SOLANA_HFT.md`](dysnix/RECOMMENDATIONS_FOR_SOLANA_HFT.md)