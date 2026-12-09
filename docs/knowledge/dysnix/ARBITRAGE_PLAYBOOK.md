# Arbitrage playbook (mapped to this workspace)

**Tags:** `Arbitrage`, `Solana HFT`, `Architecture`, `Meteora`, `Jito`, `Tx Landing`

**Retrieval date:** 2026-12-08. Each step has three parts: what the repo does, what the Dysnix / RPC Fast pages add, and what is still open. Vendor numbers are claims. They are not parameters.

DLMM bin math, dynamic fees, PDAs, and swap instruction layout are **not** copied here. Use [`../protocols/meteora-dlmm/README.md`](../protocols/meteora-dlmm/README.md) and `docs/meteora/00-index.md`. DAMM v2 is a different program (`arb-damm-v2`). Kamino reserve and flash-borrow semantics stay in `docs/kamino/00-index.md` and `arb-kamino-klend`.

Experience summary: [ENGINEERING_EXPERIENCE.md](ENGINEERING_EXPERIENCE.md). Status of each idea (approved / future-only / rejected): [RECOMMENDATIONS_FOR_SOLANA_HFT.md](RECOMMENDATIONS_FOR_SOLANA_HFT.md).

## Crate map (Cargo.toml, read 2026-12-08)

Workspace members that this playbook is allowed to name:

`arb-types`, `arb-errors`, `arb-math`, `arb-config`, `arb-provider`, `arb-ingestion`, `arb-state`, `arb-protocol-interface`, `arb-meteora-dlmm`, `arb-damm-v2`, `arb-raydium`, `arb-kamino-klend`, `arb-strategy`, `arb-tx`, `arb-executor`, `apps/bot`.

`docs/02-workspace-and-crate-ownership.md` still lists `arb-quote`, `arb-routing`, `arb-optimizer`, `arb-flashloan-interface`, `arb-flashloan-kamino`, `arb-simulation`, `arb-risk`, and `arb-observability`. Those paths are **not** workspace members. Quote, route, sizing, simulation, and risk behavior that exists today lives in `arb-strategy`, the DEX adapters, `arb-tx`, `arb-executor`, and `apps/bot`. Do not scaffold the missing crates from a blog.

Protocol crates do not open HTTP or WebSocket clients (`AGENTS.md` rule 4). The bot binary owns the loop.

## 1. Pool discovery

| | |
| --- | --- |
| Repo now | Candidate pools come from an indexer or a program scan, then accounts are verified on-chain. The live set is bounded (`docs/03-live-data-and-websocket.md`). Discovery stays outside the protocol crates |
| Vendor pages | S7 and the WebSocket article say filter specific pool accounts. Yellowstone can filter server-side instead of a wide `getProgramAccounts`. The RPC Fast digest `track-solana-dex-pools-real-time-guide` is scratch only; it is not summarized here |
| Open gap | No measured comparison of scan cost versus a Geyser filter on this working set. Geyser filters are a future option, not a replacement for on-chain verification |
| Status | Bounded HTTP discovery stays. gRPC discovery is future only |

Venues named in articles (Raydium CPMM/CLMM, Orca Whirlpools, Meteora DLMM, Phoenix, PumpSwap, Lifinity) are names. This repo quotes Meteora DLMM, Raydium, and DAMM v2 locally. Adding a venue is a product decision plus an adapter, not an RPC change.

## 2. State sync

| | |
| --- | --- |
| Repo now | `arb-ingestion` subscribes with confirmed `accountSubscribe` and `slotSubscribe`. `apps/bot` shards sockets. `arb-state` holds the store. A disconnect, queue overflow, or fork uncertainty stops quoting until confirmed HTTP `getMultipleAccounts` replaces the store. JSON-RPC notices carry a slot. The bot’s order counter is local arrival, not a Geyser `write_version` |
| Vendor pages | S26: assume gaps, restore subscriptions, backfill with HTTP. That matches. S7 and the RPC Fast arbitrage digest: drop WebSocket and read Yellowstone at `processed`. S6: shreds and TxStream lead Yellowstone by milliseconds to hundreds of milliseconds, depending on the page |
| Open gap | ADR 0004’s cross-source merge has no linked subscriber, so there is no second sequence to merge. `from_slot` replay was not re-read from upstream docs this session |
| Status | Confirmed WebSocket plus HTTP repair stays. `processed`, shreds, and gRPC are future only |

Do not compare the local arrival counter with a chain write version. They are different clocks.

## 3. Quote engine

| | |
| --- | --- |
| Repo now | Adapters own DEX math: `arb-meteora-dlmm`, `arb-raydium`, `arb-damm-v2`, behind `arb-protocol-interface`. Checked integer and fixed-point math go through `arb-math`. No `f32`/`f64` on execution decisions. Missing state, unknown fee inputs, or a quote mismatch rejects the route |
| Vendor pages | Path search under 20 ms. Jupiter as a self-hosted quote sidecar. Cover Orca, Phoenix, PumpSwap |
| Open gap | The 20 ms figure is not a measured budget of this process. There is no Jupiter client, and adding one would be a new trust boundary |
| Status | Adapter-owned quotes stay. Jupiter and extra venues are not approved by these articles |

Meteora-specific decode, PDAs, bin traversal, quote, and swap instructions stay in `arb-meteora-dlmm` and the protocol KB linked above. This file does not restate those formulas.

## 4. Route search

| | |
| --- | --- |
| Repo now | `arb-strategy`: one atomic cycle. Borrow token A, swap A→B, swap B→A, repay A. Two pools |
| Vendor pages | S7: two-leg arb on the deepest SOL pairs is saturated; thinner pools are less crowded and smaller. S18 sketches 2-hop and 3-hop search. Both are strategy opinion |
| Open gap | No long-tail or launchpad scanner exists, and these notes do not authorize one |
| Status | Two-pool cycles stay. Routes of 3 to 6 hops are evaluated (`MAX_ROUTE_HOPS`) because the operator enabled them on 2026-12-09. A route that does not fit the v1 size limit fails closed. `processed` quotes stay rejected. Long-tail coverage is future product scope |

## 5. Flash loan

| | |
| --- | --- |
| Repo now | `arb-kamino-klend` builds Kamino borrow and repay in the same transaction as the swaps. Reserve accounts are part of the confirmed working set (`docs/03-live-data-and-websocket.md`) |
| Vendor pages | S7 says the route should be atomic and does not specify Kamino. S22 names Kamino as a **liquidation** venue. That is a different product from this flash-loan adapter. The digest `solana-liquidation-bot-guide` was not promoted to an article file |
| Open gap | Liquidation bots, MarginFi, and Save are out of scope. No second loan venue is designed |
| Status | Kamino flash loan stays. Do not retarget the adapter from the liquidation paragraph |

Loan fee semantics stay in the Kamino notes. Do not invent a fee rate here.

## 6. Transaction build

| | |
| --- | --- |
| Repo now | `arb-tx` seals Solana Transaction v1 (documented as SIMD-0385): at most 4,096 bytes, no address lookup tables. Instruction order includes the Kamino pair and the two swaps |
| Vendor pages | S18 recommends address lookup tables so more accounts fit. S7 recommends an on-chain instruction that reverts when output is below a threshold |
| Open gap | v0 plus ALT is a new transaction version and needs an ADR. An on-chain profit assert is a program change, not an RPC change, and no adapter specifies it |
| Status | v1 without ALT stays. Both vendor build ideas are future only |

`jitodontfront` is named in S18 as an account-prefix protection. This note does not reproduce an instruction layout. It is not implemented here.

## 7. Compute budget and priority fee

| | |
| --- | --- |
| Repo now | Compute limit comes from simulation of the sealed transaction. Priority fee uses `getRecentPrioritizationFees`, then a cap. The design formula recorded in [RECOMMENDATIONS_FOR_SOLANA_HFT.md](RECOMMENDATIONS_FOR_SOLANA_HFT.md) is `ceil(price × limit / 1_000_000)` on the requested CU limit, local to writable accounts. Do not request a blanket 1.4M CU “just in case” if simulation produced a limit |
| Vendor pages | S28 matches that formula. The same page’s percentile table and a 10% CU margin are slogans. S23’s drop order is blockhash, then CU limit, then submit path, then fee. S23’s “0.00002–0.00005 SOL is usually enough” is not a constant. S20 cites SIMD-286 for a 100M CU claim; the citation does not support it |
| Open gap | No new fee policy was measured in this retrieval. Percentile targets are not in config |
| Status | Simulation-sized CU and the existing fee formula stay. Blog SOL bands are rejected as constants |

A priority fee orders transactions the leader already holds. It does not create a path to the leader, and it does not make two swaps atomic. Atomicity is the bundle (next section) or a single transaction that reverts as a whole.

## 8. Execution and landing

| | |
| --- | --- |
| Repo now | `arb-executor` `JitoBundleDispatcher`. Bundles of 1..=5. Non-zero tip below 1,000 lamports is rejected in `arb-tx`. Wire size selects Block Engine (≤ 1,232 bytes) or `JITO_DBI_URL` (v1 above that, ≤ 4,096). Missing DBI config fails before I/O. Signature is journaled before HTTP. Status via `getSignatureStatuses` / `getBundleStatuses`. `received` is not realized profit |
| Vendor pages | Same 5-transaction and 1,000-lamport rules, which match S15. Then: dynamic tips at 50–70% of expected profit, fan-out across NY / Frankfurt / Tokyo, Astralane, Lil-JIT, Beam. S21’s measurement rule (confirmed, n ≥ 1,000, failures in the denominator) is the part worth keeping. S21’s own Beam table is n=20 |
| Open gap | No landing harness with n ≥ 1,000 was added. Multi-region fan-out has no rate-limit design. Default Block Engine limit is 1 request/second/IP/region (S15); fan-out multiplies that budget and the 429 surface. Region hostnames and the eight tip accounts were deliberately not copied; call `getTipAccounts` at runtime |
| Status | Current dispatcher stays. Extra relays, Beam, and profit-share tips are future only |

Live submission stays off unless a human sets it. This playbook does not enable it.

## 9. Risk

| | |
| --- | --- |
| Repo now | The sealed transaction is simulated. A risk gate can reject. Kill switch and daily loss limits exist in the bot process. Realized PnL waits for finalized account deltas |
| Vendor pages | Simulate first (kept). On-chain minimum-output assert (not specified). Landing EWMA may order size; the gate still admits or rejects |
| Open gap | There is no `arb-risk` crate in the workspace. Risk behavior is in the bot, not in a crate the old ownership doc names. Prometheus counters exist for cycles, opportunities, simulations, submits, landings, and rejections; Dysnix p95 targets are not alert thresholds |
| Status | Simulation and the off-chain gate stay. On-chain assert is future only |

## 10. Open gaps (retrieval, not code)

These are holes in the **notes**, not permission to close them by changing Rust:

- Eight digest files were not promoted to `articles/`. Do not treat `_sitemap_tmp/digests/solana-arbitrage-bot-setup.txt` as a second independent study. It repeats S7’s `processed` advice and adds unverified landing rates (about 24% / 71% / 96% across a claimed ~500 cycles).
- HFT strategy, Dysnix MEV, Dysnix arbitrage setup, Mizar, the provider-comparison skim, shredstream-vs-geyser, and the free-endpoint skim are in topic files only. They have no `articles/<slug>.md`.
- Alpenglow, Firedancer, DoubleZero, and the Beam product posts were still unread when this playbook was written. S22’s “150 ms finality” sentence must not move the slot heartbeat.
- Solana MCP did not load, so official cluster limits and the SWQoS percentage were not refreshed.
- Price conflicts across RPC Fast URLs on the same day. No paid price in these files is safe to copy into configuration.

## Operating checklist (no new behavior)

1. Working set stays bounded. A gap invalidates the whole local view.
2. Quote only from confirmed, coherent snapshots. One HTTP provider per snapshot.
3. Adapters quote. Strategy searches the two-pool cycle and routes of 3 to 6 hops. Nothing in this folder recalculates a bin.
4. Simulate the sealed v1 transaction. Reject on mismatch, missing state, or risk-gate failure.
5. Tip floor is 1,000 lamports when the tip is non-zero. Tip accounts come from `getTipAccounts`.
6. A bundle id is a receipt. Profit is finalized deltas.
7. Do not add a paid stream, a second relay, or `ENABLE_LIVE_SUBMIT` from this document.
