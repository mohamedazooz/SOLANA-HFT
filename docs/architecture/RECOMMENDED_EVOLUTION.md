# Recommended evolution

**Status date:** 2026-12-08. Phases below are documentation of what to do next. They are not permission to add a dependency, change a production endpoint, or enable live submit.

Alignment with the Dysnix notes: WebSocket stays the production account path. Yellowstone, shreds, TxStream, and paid senders are future options. Vendor latency numbers and prices are claims ([`../knowledge/dysnix/RECOMMENDATIONS_FOR_SOLANA_HFT.md`](../knowledge/dysnix/RECOMMENDATIONS_FOR_SOLANA_HFT.md), [`../knowledge/dysnix/ENGINEERING_EXPERIENCE.md`](../knowledge/dysnix/ENGINEERING_EXPERIENCE.md)). This file uses the same stance and does not copy those numbers into config.

## Phase 0 — keep the loop that already works

**Status: implemented.** Do this on every change.

- Confirmed WebSocket ingestion, sharded sockets, fail closed, HTTP `getMultipleAccounts` from one provider after a gap.
- Adapter-owned integer quotes. Two-pool atomic cycle. Kamino borrow and repay in the same transaction.
- Transaction v1, no address lookup tables. Simulate the sealed transaction. Risk gate and kill switch.
- Jito bundles of 1..=5, non-zero tip floor 1,000 lamports, journal before send, realized PnL from finalized deltas.
- Default `cargo build -p bot` does not link the Yellowstone client.

No Dysnix article moves a row in this phase.

## Phase 1 — stop the docs from inventing crates

**Status: recommended.** Docs only. No Cargo edit required for the recommendation itself.

| Item | Action | Status |
| --- | --- | --- |
| Treat root `Cargo.toml` members as the crate list | Point new work at [CRATE_AND_MODULE_LAYOUT.md](CRATE_AND_MODULE_LAYOUT.md) | **recommended** |
| `docs/02-workspace-and-crate-ownership.md` names missing crates | Banner added. Do not scaffold them | **recommended** |
| `docs/ARCHITECTURE.md` `hft-*` picture | Read as a proposal. Do not rename | **rejected** as a migration |
| `arb-tx` and `arb-executor` depend on concrete Meteora and Kamino crates | Leave until a venue is added and the link hurts. Then pass instructions in, instead of renaming the workspace | **future** |
| Raydium `u256` versus `arb-math` | Share helpers only if a measured duplication is worth the diff | **future** |

## Phase 2 — feed quality without a new product

**Status: recommended** for behavior that is already specified; **do not** start Phase 3 inside this phase.

- Keep confirmed commitment. `processed` quotes are **rejected**.
- Keep the local sequence number distinct from a Geyser chain `write_version` (ADR 0004). Never compare them as if they were one counter. **implemented** as policy. The default process only has the local counter.
- Measure this process (slot lag, reconnects, quote-to-sim time) before adopting anyone’s `<10 ms` or `<20 ms` budget. Copying Dysnix percentiles into alerts is **rejected**.
- Discovery stays a bounded HTTP or inventory scan plus on-chain verification. **implemented**.

## Phase 3 — optional Yellowstone beside WebSocket

**Status: future.** Code for the client exists. Production use is not approved.

What is already in tree:

- `apps/bot` feature `geyser` pins `yellowstone-grpc` tag `v9.0.1+solana.2.3.8` (`apps/bot/Cargo.toml`).
- Without the feature, a set `GRPC_ENDPOINT` logs and does not connect.
- With the feature, `geyser_impl.rs` subscribes and normalizes through `arb-ingestion`.
- ADR 0004 states how to merge chain `write_version` with the local WebSocket sequence, and how to budget events so one leg cannot starve the other.
- CI on Ubuntu can build `--all-features`. Windows builds of `protobuf-src` are called out in [`../agents/layering-execution/BUILD-GEYSER.md`](../agents/layering-execution/BUILD-GEYSER.md).

What a human must decide before this phase is real:

1. Who pays for the stream, and which endpoint. No URL or token goes into git.
2. Whether WebSocket remains the continuity and slot path (this document’s recommendation: yes).
3. That account bytes from gRPC are still checked by the same adapter rejects.
4. That a gap on either leg still invalidates the quote view until one HTTP snapshot replaces it.
5. Commitment stays confirmed unless a separate ADR accepts `processed` (this file does not).

Server-side Geyser filters can shrink a wide scan. That benefit is real as a feature of the protocol. The latency win on this working set is unverified. **future**, and still outside protocol crates: the bot or `arb-ingestion` would own the client, never `arb-meteora-dlmm`.

“gRPC primary, WebSocket fallback” in ADR 0004 and in the layering plan is the merge policy **after** that human gate. It is not the default binary’s behavior today.

## Phase 4 — shreds and other pre-replay reads

**Status: future**, and easy to misuse.

Shreds and products sold as ShredStream or TxStream can arrive before account balances and logs exist. A transaction in that stream can fail or land on a fork. Lead times in the Dysnix notes conflict (milliseconds through “about two minutes”) and are **rejected** as inputs.

If a human later approves a shred read:

- It is a signal that something happened, not a `SnapshotView`.
- Do not quote a two-pool route off pre-replay bytes.
- Do not put the client in a protocol crate.
- It does not replace Jito submit.

## Phase 5 — landing path changes

**Status: future** for every row. Current dispatcher stays **implemented**.

| Idea | Status | Gate |
| --- | --- | --- |
| Multi-region Block Engine fan-out | **future** | Jito’s default limit is per IP per region. Fan-out multiplies budget and HTTP 429s. Needs a written rate-limit design. Chainstack describes fan-out as a landing tactic; that page is a vendor guide, not approval |
| Beam, Astralane, Lil-JIT, bloXroute, Helius Sender | **future** | New trust boundary and a new bill. Vendor n=20 tables are not evidence |
| SWQoS / staked connections | **future** | Different failure mode from bundles and priority fees. Vocabulary only until an ADR |
| Dynamic tip as a percent of profit (50–70% in vendor text) | **rejected** as a constant | Tip floor stays 1,000 lamports when non-zero. Tip accounts come from `getTipAccounts` at runtime |
| Legacy/V0 messages and address lookup tables | **rejected** | This repository is V1-only. No downgrade, ALT builder, or alternate transaction-version path is supported |
| Custom on-chain profit-assert program | **future** | See [ONCHAIN_OFFCHAIN_BOUNDARIES.md](ONCHAIN_OFFCHAIN_BOUNDARIES.md). Default remains **rejected** |
| Three-hop routes, Jupiter sidecar, `processed` quotes | **rejected** for this engine | Changes strategy, trust, and rollback behavior together |
| Long-tail venue (Orca, Phoenix, PumpSwap) | **future** product scope | New adapter, not an RPC change. DLMM Pro and DAMM v2 stay different programs |

## Phase 6 — operations that are already specified

**Status: implemented** in code, still gated for mainnet.

Shadow on the VPS unit (`APP_MODE=shadow`, signer disabled, live submit false) stays the deployment this repo documents. Canary and live remain behind [`../runbooks/canary-mainnet.md`](../runbooks/canary-mainnet.md) and a human. Region, bare metal, and Equinix colocation are operator choices. They are not crates to add from a case study.

Prometheus may record cycles, opportunities, simulations, submits, landings, rejections, and uncertainty. Alert thresholds come from this process after measurement. **recommended**. Dysnix p95 targets are **rejected** as copied SLOs.

## Explicit non-goals

- Do not add `yellowstone-grpc` to the default feature set because CI can compile it.
- Do not set `ENABLE_LIVE_SUBMIT` from this file.
- Do not put RPC URLs, API tokens, keypairs, or tip-account pubkeys in the repo.
- Do not move HTTP or WebSocket clients into protocol crates.
- Do not reimplement DLMM math outside pinned `commons` and `arb-meteora-dlmm`.
- Do not treat a vendor marketing diagram as a crate diagram.

## Smallest next step

Phase 1 is the only step that does not need a human infrastructure decision: read the crate layout before editing, and do not create the missing crate names. Phase 3 starts only when someone approves a second feed in writing.
