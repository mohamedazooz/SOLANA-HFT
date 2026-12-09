# Mapping Dysnix material onto this workspace

**Tags:** `Solana HFT`, `Architecture`, `WebSocket`, `RPC`

This file describes **this** repository as of 2026-12-08, then says which Dysnix ideas already match it. It is not permission to change ingestion.

Workspace architecture (diagrams, on-chain versus off-chain, crate layout, phased evolution) lives in [`../../architecture/SYSTEM_OVERVIEW.md`](../../architecture/SYSTEM_OVERVIEW.md). That folder is the map for structure. This file stays the Dysnix-to-crate crosswalk. Neither file approves a paid feed or live submit.

## Crates that exist

`Cargo.toml` members: `arb-types`, `arb-errors`, `arb-math`, `arb-config`, `arb-provider`, `arb-ingestion`, `arb-state`, `arb-protocol-interface`, `arb-meteora-dlmm`, `arb-damm-v2`, `arb-raydium`, `arb-kamino-klend`, `arb-strategy`, `arb-tx`, `arb-executor`, `apps/bot`.

`docs/02-workspace-and-crate-ownership.md` still names crates that are **not** workspace members (`arb-quote`, `arb-routing`, `arb-optimizer`, `arb-simulation`, `arb-risk`, `arb-observability`). Quote, route, and sizing behavior lives in the crates that do exist, especially `arb-strategy`, the DEX adapters, and `apps/bot`. Do not invent those missing crates because an old doc lists them.

Protocol crates do not open HTTP or WebSocket clients (`AGENTS.md` rule 4).

## Runtime path (code, not the marketing diagram)

1. **Discovery.** Candidate pools come from an indexer or program scan, then accounts are verified on-chain. Working set is bounded (`docs/03-live-data-and-websocket.md`).
2. **Ingestion.** `SolanaWebSocketProvider` multiplexes `accountSubscribe`, `slotSubscribe`, and `logsSubscribe` on `solana_client` PubSub. Commitment documented for account subscriptions is **confirmed**. One socket per endpoint, sharded so a large pool set does not share a single subscription connection (`apps/bot/src/feed.rs`).
3. **Optional gRPC hook.** Default `cargo build -p bot` has no `geyser` feature. `spawn_grpc_worker` validates `GRPC_ENDPOINT`; `run_grpc_loop` then logs and does **not** connect (`apps/bot/src/yellowstone_grpc.rs`). `cargo build -p bot --features geyser` links `apps/bot/src/geyser_impl.rs`, which can connect. That feature is optional code, not the approved production account path. WebSocket remains the production feed. ADR 0004 is the merge rule if both legs emit bytes. It does not authorize a paid endpoint.
4. **State.** `AccountStore` plus coherent snapshots. Disconnect, queue overflow, or fork uncertainty stops quoting until HTTP `getMultipleAccounts` replaces the store. JSON-RPC notifications have a slot, not a Geyser `write_version`. The bot’s counter is local arrival order (`docs/03-live-data-and-websocket.md`, ADR 0004).
5. **Quote.** Adapters own DEX math (`arb-meteora-dlmm`, `arb-raydium`, `arb-damm-v2`). Integer units only. No `f32`/`f64` in execution decisions.
6. **Route.** Atomic two-pool cycle: borrow token A, swap A→B, swap B→A, repay A. Kamino borrow/repay is `arb-kamino-klend`.
7. **Transaction.** `arb-tx` builds Solana Transaction **v1** (documented as SIMD-0385): up to 4,096 bytes, no address lookup tables.
8. **Simulation and risk.** Final transaction is simulated. Risk gate and kill switch can reject. Live submit stays off unless a human sets it.
9. **Submit.** `JitoBundleDispatcher`: Block Engine when each tx is ≤ 1,232 bytes; configured Jito DBI endpoint when a v1 tx is larger, up to 4,096. Bundles are 1..=5 transactions. Tip below 1,000 lamports is rejected when non-zero (`docs/JITO_EXECUTION.md`).
10. **Landing.** `getSignatureStatuses` / `getBundleStatuses`. A `received` bundle id is not profit. Realized PnL waits for finalized deltas (`docs/19-finalized-transaction-reconciliation.md`).

HTTP remains bootstrap, recovery, blockhash, simulation, and submit. It is not the account hot path.

## Where Dysnix’s diagram does not fit

| Dysnix stage | Their budget or tool | This repo |
| --- | --- | --- |
| Account streaming | Geyser / shreds, `< 10 ms`, `processed` | WebSocket, confirmed, fail-closed on gaps |
| Path search | `< 20 ms`, Jupiter sidecar, 2- and 3-hop | Local integer quotes, two-pool, no Jupiter dependency |
| Assembly | ALTs, `< 10 ms` | Transaction v1, no ALTs |
| Submit | Jito plus Astralane, Lil-JIT, Beam | Jito Block Engine and optional DBI. No Beam client |
| Hardware | Bare metal next to Equinix FR13 | `deploy/vps/` Ubuntu shadow unit. Region is an operator choice |

ADR 0004 describes a future merge if a real Geyser `write_version` arrives. That ADR does not link a subscriber, and it does not authorize paid feeds. Until a subscriber exists, dual-source merge rules are policy for a leg that produces no bytes.

## Documented experience

What this retrieval changed about how to operate the loop, and which article sentences were rejected, is written up in [ENGINEERING_EXPERIENCE.md](ENGINEERING_EXPERIENCE.md). The stage-by-stage map (discovery, state, quote, route, flash loan, build, compute, execution) is [ARBITRAGE_PLAYBOOK.md](ARBITRAGE_PLAYBOOK.md). Both use the member list in the section above. They do not authorize a second feed.

## Cross-links

- Workspace architecture: [`../../architecture/SYSTEM_OVERVIEW.md`](../../architecture/SYSTEM_OVERVIEW.md), [`../../architecture/ONCHAIN_OFFCHAIN_BOUNDARIES.md`](../../architecture/ONCHAIN_OFFCHAIN_BOUNDARIES.md), [`../../architecture/CRATE_AND_MODULE_LAYOUT.md`](../../architecture/CRATE_AND_MODULE_LAYOUT.md), [`../../architecture/RECOMMENDED_EVOLUTION.md`](../../architecture/RECOMMENDED_EVOLUTION.md)
- WebSocket contract: `docs/03-live-data-and-websocket.md`, `docs/WEBSOCKET_SNAPSHOT_ARCHITECTURE.md`
- Jito dispatcher: `docs/JITO_EXECUTION.md`
- DLMM math: `docs/knowledge/protocols/meteora-dlmm/README.md` and `docs/meteora/00-index.md` (not copied into this tree)
- Kamino: `docs/kamino/00-index.md`
- Recommendations: [RECOMMENDATIONS_FOR_SOLANA_HFT.md](RECOMMENDATIONS_FOR_SOLANA_HFT.md)
- Experience and playbook: [ENGINEERING_EXPERIENCE.md](ENGINEERING_EXPERIENCE.md), [ARBITRAGE_PLAYBOOK.md](ARBITRAGE_PLAYBOOK.md)
