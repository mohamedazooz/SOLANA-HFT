# Dysnix and RPC Fast knowledge base

Retrieval window: **2026-12-08**. Sources are Dysnix (`dysnix.com`), RPC Fast (`rpcfast.com`), Jito’s public send docs, and Helius’s public pricing pages. Solana MCP (`user-solana-mcp`) failed with `fetch failed` on both attempts this session, so Solana cluster limits were **not** re-read from official docs here.

This folder is the only home for Dysnix / RPC Fast research in this repo. It is a source-backed summary. It does not reproduce articles. Vendor pages sell RPC Fast (a Dysnix product). Treat benchmarks, stake-share percentages, and prices as **claims** until reproduced. Claim classes: verified, partially verified, outdated, marketing, unverified.

The tagged catalog (document, tags, sources, last updated) is [RESEARCH_INDEX.md](RESEARCH_INDEX.md). Source IDs (`S1`–`S17`) are [SOURCE_REGISTRY.md](SOURCE_REGISTRY.md).

**Tags:** `Index`

## Start here (5 minutes)

اقرأ أولاً:

1. [ENGINEERING_EXPERIENCE.md](ENGINEERING_EXPERIENCE.md) — التغذية وJito وRPC والمزالق. WebSocket المؤكَّد هو مسار الحسابات.
2. [ARBITRAGE_PLAYBOOK.md](ARBITRAGE_PLAYBOOK.md) — الحلقة مربوطة بصناديق `Cargo.toml`. رياضيات DLMM في [قاعدة Meteora](../protocols/meteora-dlmm/README.md).
3. [SYSTEM_OVERVIEW.md](../../architecture/SYSTEM_OVERVIEW.md) — الحدود والتخطيط: [ONCHAIN_OFFCHAIN_BOUNDARIES.md](../../architecture/ONCHAIN_OFFCHAIN_BOUNDARIES.md)، [CRATE_AND_MODULE_LAYOUT.md](../../architecture/CRATE_AND_MODULE_LAYOUT.md)، [RECOMMENDED_EVOLUTION.md](../../architecture/RECOMMENDED_EVOLUTION.md).

| Step | File |
| --- | --- |
| What we keep from the vendor notes | [ENGINEERING_EXPERIENCE.md](ENGINEERING_EXPERIENCE.md) |
| Same loop, crate by crate | [ARBITRAGE_PLAYBOOK.md](ARBITRAGE_PLAYBOOK.md) |
| System, boundaries, crates, later phases | [docs/architecture/](../../architecture/SYSTEM_OVERVIEW.md) |
| DLMM math (not this folder) | [meteora-dlmm README](../protocols/meteora-dlmm/README.md), skill `.cursor/skills/meteora-dlmm-knowledge/SKILL.md` |
| What was not crawled | [RESEARCH_INDEX.md](RESEARCH_INDEX.md) section “Deferred — MVP complete” |

## How to load this tree

| Task | Read |
| --- | --- |
| What was crawled and what was not | [RESEARCH_INDEX.md](RESEARCH_INDEX.md), [WEBSITE_INVENTORY.md](WEBSITE_INVENTORY.md), [SOURCE_REGISTRY.md](SOURCE_REGISTRY.md) |
| Map a claim onto this Rust workspace | [SOLANA_HFT_ARCHITECTURE.md](SOLANA_HFT_ARCHITECTURE.md), [RECOMMENDATIONS_FOR_SOLANA_HFT.md](RECOMMENDATIONS_FOR_SOLANA_HFT.md) |
| What we learned, and the arb loop against real crates | [ENGINEERING_EXPERIENCE.md](ENGINEERING_EXPERIENCE.md), [ARBITRAGE_PLAYBOOK.md](ARBITRAGE_PLAYBOOK.md) |
| Arbitrage or MEV strategy commentary | [SOLANA_ARBITRAGE.md](SOLANA_ARBITRAGE.md), [SOLANA_MEV.md](SOLANA_MEV.md) |
| Bundles, tips, landing | [JITO_AND_EXECUTION.md](JITO_AND_EXECUTION.md), [TRANSACTION_LANDING.md](TRANSACTION_LANDING.md) |
| Feeds | [WEBSOCKET_AND_STREAMING.md](WEBSOCKET_AND_STREAMING.md), [YELLOWSTONE_GRPC.md](YELLOWSTONE_GRPC.md), [SHREDS_AND_LOW_LATENCY.md](SHREDS_AND_LOW_LATENCY.md) |
| Providers, price, hardware | [RPC_INFRASTRUCTURE.md](RPC_INFRASTRUCTURE.md), [RPC_FAST_PRODUCT_ANALYSIS.md](RPC_FAST_PRODUCT_ANALYSIS.md), [RPC_PROVIDER_COMPARISON.md](RPC_PROVIDER_COMPARISON.md), [FREE_INFRASTRUCTURE_OPTIONS.md](FREE_INFRASTRUCTURE_OPTIONS.md), [PERFORMANCE_BENCHMARKS.md](PERFORMANCE_BENCHMARKS.md), [HARDWARE_AND_DEPLOYMENT.md](HARDWARE_AND_DEPLOYMENT.md) |
| Do not treat as fact | [OUTDATED_AND_UNVERIFIED_CLAIMS.md](OUTDATED_AND_UNVERIFIED_CLAIMS.md), [OPEN_QUESTIONS.md](OPEN_QUESTIONS.md) |

## Tag scheme

Use only these tags. Add a new tag here and in [RESEARCH_INDEX.md](RESEARCH_INDEX.md) in the same edit. One file can carry more than one tag.

| Tag | Use for |
| --- | --- |
| `Solana HFT` | Latency budgets, bot loop, mapping onto this workspace |
| `Arbitrage` | Two-pool / atomic arb commentary from vendor articles |
| `MEV` | MEV pipeline, private flow, bundle auctions |
| `Jito` | Bundles, tips, Block Engine, ShredStream origin |
| `RPC` | JSON-RPC HTTP, dedicated nodes, provider products |
| `Yellowstone gRPC` | Geyser / Yellowstone streams (future option here) |
| `ShredStream` | Shred and pre-replay entry feeds |
| `WebSocket` | JSON-RPC PubSub, the production account path |
| `Tx Landing` | Inclusion, bundle status, sender fan-out |
| `TxStream` | RPC Fast Aperture decoded pre-replay stream |
| `Beam` | RPC Fast multi-path send product |
| `Meteora` | Venue name only. Pool math stays in [`../protocols/meteora-dlmm/`](../protocols/meteora-dlmm/README.md) |
| `Pricing` | Quoted prices with a retrieval date |
| `Free tier` | $0 plans versus trials |
| `Benchmarks` | Vendor latency or win-rate numbers |
| `Hardware` | Bare metal, regions, OS tuning claims |
| `Architecture` | How this repo’s crates map to the vendor diagram |
| `Claims` | Unverified, outdated, or still-open statements |
| `Index` | Catalogs, registries, changelog |

## Documents

Tags below match the catalog. Sources and dates are only in [RESEARCH_INDEX.md](RESEARCH_INDEX.md).

| Document | Tags |
| --- | --- |
| [README.md](README.md) | `Index` |
| [RESEARCH_INDEX.md](RESEARCH_INDEX.md) | `Index` |
| [WEBSITE_INVENTORY.md](WEBSITE_INVENTORY.md) | `Index`, `RPC` |
| [SOURCE_REGISTRY.md](SOURCE_REGISTRY.md) | `Index` |
| [CHANGELOG.md](CHANGELOG.md) | `Index` |
| [SOLANA_HFT_ARCHITECTURE.md](SOLANA_HFT_ARCHITECTURE.md) | `Solana HFT`, `Architecture`, `WebSocket`, `RPC` |
| [ENGINEERING_EXPERIENCE.md](ENGINEERING_EXPERIENCE.md) | `Solana HFT`, `Architecture`, `Arbitrage`, `Jito`, `WebSocket`, `Tx Landing`, `Claims` |
| [ARBITRAGE_PLAYBOOK.md](ARBITRAGE_PLAYBOOK.md) | `Arbitrage`, `Solana HFT`, `Architecture`, `Meteora`, `Jito`, `Tx Landing` |
| [RECOMMENDATIONS_FOR_SOLANA_HFT.md](RECOMMENDATIONS_FOR_SOLANA_HFT.md) | `Solana HFT`, `WebSocket`, `Jito`, `Tx Landing`, `Yellowstone gRPC`, `ShredStream` |
| [SOLANA_ARBITRAGE.md](SOLANA_ARBITRAGE.md) | `Arbitrage`, `Solana HFT`, `Meteora`, `Jito`, `Tx Landing` |
| [SOLANA_MEV.md](SOLANA_MEV.md) | `MEV`, `Jito`, `Yellowstone gRPC`, `ShredStream`, `Tx Landing`, `Beam` |
| [JITO_AND_EXECUTION.md](JITO_AND_EXECUTION.md) | `Jito`, `Tx Landing`, `MEV`, `Beam` |
| [TRANSACTION_LANDING.md](TRANSACTION_LANDING.md) | `Tx Landing`, `Jito`, `Solana HFT` |
| [WEBSOCKET_AND_STREAMING.md](WEBSOCKET_AND_STREAMING.md) | `WebSocket`, `RPC`, `Solana HFT` |
| [YELLOWSTONE_GRPC.md](YELLOWSTONE_GRPC.md) | `Yellowstone gRPC`, `RPC`, `WebSocket` |
| [SHREDS_AND_LOW_LATENCY.md](SHREDS_AND_LOW_LATENCY.md) | `ShredStream`, `Yellowstone gRPC`, `TxStream`, `RPC` |
| [RPC_INFRASTRUCTURE.md](RPC_INFRASTRUCTURE.md) | `RPC`, `WebSocket`, `Yellowstone gRPC` |
| [RPC_FAST_PRODUCT_ANALYSIS.md](RPC_FAST_PRODUCT_ANALYSIS.md) | `RPC`, `Pricing`, `Free tier`, `TxStream`, `Beam`, `WebSocket` |
| [RPC_PROVIDER_COMPARISON.md](RPC_PROVIDER_COMPARISON.md) | `RPC`, `Pricing`, `Free tier`, `Yellowstone gRPC` |
| [FREE_INFRASTRUCTURE_OPTIONS.md](FREE_INFRASTRUCTURE_OPTIONS.md) | `Free tier`, `Pricing`, `RPC`, `WebSocket` |
| [PERFORMANCE_BENCHMARKS.md](PERFORMANCE_BENCHMARKS.md) | `Benchmarks`, `RPC`, `ShredStream`, `TxStream` |
| [HARDWARE_AND_DEPLOYMENT.md](HARDWARE_AND_DEPLOYMENT.md) | `Hardware`, `Solana HFT`, `RPC` |
| [OUTDATED_AND_UNVERIFIED_CLAIMS.md](OUTDATED_AND_UNVERIFIED_CLAIMS.md) | `Claims`, `Pricing`, `Benchmarks` |
| [OPEN_QUESTIONS.md](OPEN_QUESTIONS.md) | `Claims`, `Pricing`, `RPC`, `Jito` |
| [articles/](articles/) | Per-article tags. Catalog row is in the research index |

Meteora DLMM math is **not** here. The `Meteora` tag marks a venue mention only. Use [`../protocols/meteora-dlmm/README.md`](../protocols/meteora-dlmm/README.md). The short path [`../meteora-dlmm/README.md`](../meteora-dlmm/README.md) redirects there. Repo-facing study notes stay in `docs/meteora/00-index.md`.

## Production constraint

WebSocket remains the only live account path that emits updates. Do not add Yellowstone, ShredStream, TxStream, Beam, or any paid RPC into the production path because a Dysnix article recommends it. Those products are future options. See [RECOMMENDATIONS_FOR_SOLANA_HFT.md](RECOMMENDATIONS_FOR_SOLANA_HFT.md).

## Companies

Dysnix (Tallinn address published on the sites) sells blockchain DevOps, node operations, and RPC Fast. RPC Fast is the Solana RPC, streaming, and transaction-send product. Articles on both domains often share authors (Maksym Bohdan / Bogdan, Olha Diachuk) and repeat the same benchmark numbers. That repetition is not independent confirmation.
