# Solana Arbitrage Audit (2026-12-22)

Scope (locked by user default confirmation: "نفذ على الافتراضات"): **1A,2A,3A,4A,5A**.
- Repos: `C:\Users\azoozz\Projects\SOLANA-HFT` (primary code audit/fixes/tests) + `C:\Users\azoozz\Projects\solana-info` (KB/docs/source audit notes where relevant).
- Mode: Audit Matrix first, then minimal fixes + local verification tests. No live RPC/API keys, no trading, no secrets.
- Verification basis (2026-12-22): official Jito docs/protos, official Jupiter developer docs, Raydium on-chain program source/README, Meteora dlmm-sdk commons pin in local Cargo files, local code/tests inspection.

## Audit Matrix

| Component | Current Assumption/Code | Status (OK / Outdated / Bug / Incomplete) | Verified Fact + Source URL/Version | Fix Required |
|---|---|---|---|---|
| KB: Jito ShredStream | `solana-info/knowledge/jito/shredstream/low-latency-block-updates.md` contains sunset/migration notice. | OK (lifecycle warning) | Jito low-latency block updates page states ShredStream is being deprecated and shut down on **September 5, 2026**; recommends DoubleZero migration. Source: https://docs.jito.wtf/lowlatencytxnfeed/ (fetched 2026-12-22). | No code fix. Keep sunset warning visible; do not depend on ShredStream. |
| Jito Block Engine bundle API | Executor uses sendBundle/getTipAccounts/getBundleStatuses/getInflightBundleStatuses. | OK | Jito docs confirm bundle JSON-RPC methods and semantics: max 5 tx, sequential/atomic, tip required; min tip 1000 lamports for bundles; getTipAccounts/getBundleStatuses/getInflightBundleStatuses documented. Source: https://docs.jito.wtf/lowlatencytxnsend/ (fetched 2026-12-22). Proto/schema: https://github.com/jito-labs/mev-protos/blob/master/bundle.proto. | No change. |
| Jito tip minimum | `arb-tx` enforces `MIN_BUNDLE_TIP_LAMPORTS = 1000` and rejects lower non-zero tips. | OK | Jito docs: "Jito enforces a minimum tip of 1000 lamports for bundles." Source: https://docs.jito.wtf/lowlatencytxnsend/. | No change. |
| Jito bundle size routing | Executor enforces <=5 tx; classifies wire: <=1232 Block Engine, V1 >1232 and <=4096 to DBI endpoint (auth header), rejects v0>1232/v1>4096. | Incomplete (contract assumption, guarded) | Max 5 tx and base64 bundle submission verified (Jito docs). V1 4096-byte cap is local v1/SIMD-0296/0385 constant in `arb-tx`. The specific "DBI endpoint for >1232 V1 bundle" route is not documented on the fetched Jito public page; it is implementation-specific. Sources: https://docs.jito.wtf/lowlatencytxnsend/, `crates/arb-tx/src/lib.rs`, `crates/arb-executor/src/lib.rs`, `docs/JITO_EXECUTION.md`. | Guarded (2026-12-22): explicit audit note + actionable fail-fast error when DBI not configured; unit test added. Keep default behavior; make DBI opt-in only if operator contract not confirmed. |
| Atomic profit assertion | Tx composes borrow->swaps->repay and enforces min outputs/repayment; no explicit on-chain profit-balance assertion instruction. | Incomplete | Jito bundles are atomic/sequential (max 5). Solana tx atomicity applies. Local code rejects insufficient min outputs before compile. No explicit post-execution profit assertion instruction found. Sources: https://docs.jito.wtf/lowlatencytxnsend/, `crates/arb-tx/src/lib.rs`. | Open item: add explicit on-chain profit assertion only with protocol-safe account design. |
| Jupiter endpoints | No Jupiter client in SOLANA-HFT Rust crates. solana-info has no Jupiter API mirror file in scanned paths. | Outdated KB risk / N/A code | Official Jupiter docs (2026-12-22): Metis Swap API v1 endpoints (`/swap/v1/quote`, `/swap/v1/swap`, `/swap/v1/swap-instructions`, base `https://api.jup.ag/swap/v1`) are "no longer actively maintained / superseded by Swap V2". Swap V2 uses `https://api.jup.ag/swap/v2` with `/order`, `/execute`, `/build`. Sources: https://dev.jup.ag/docs/api/swap-api/quote, https://dev.jup.ag/docs/api/swap-api/swap-instructions, https://dev.jup.ag/docs/swap/build, https://dev.jup.ag/docs/swap/order-and-execute, https://dev.jup.ag/llms.txt. | No Rust change. If integrating Jupiter, use v2 and document auth/rate limits. |
| Raydium AMM v4 | `arb-raydium-amm-v4` crate exists but not fully audited this pass. | Incomplete | Raydium AMM program IDs documented (mainnet `675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8`, devnet `DRaya...`). Source: https://raw.githubusercontent.com/raydium-io/raydium-amm/master/README.md. | Open item: full instruction/layout/fee audit before production reliance. |
| Raydium CPMM | Adapter/quote/build uses explicit curve+fee math and Token-2022 transfer-fee handling. | OK (source-aligned) | Local code states port from raydium-cp-swap rev `3d691227...`; fetched on-chain swap_base_input shows transfer-fee adjusted amount, fee split, min-output check. Sources: `crates/arb-raydium/src/cpmm.rs`, https://raw.githubusercontent.com/raydium-io/raydium-cp-swap/master/programs/cp-swap/src/instructions/swap_base_input.rs. | No immediate change. |
| Raydium CLMM | Adapter uses swap_v2 semantics, tick-array/bitmap extension traversal, PDA/owner checks, transfer-fee netting. | OK (source-aligned) | Fetched CLMM source confirms swap_v2 transfer-fee handling, bitmap extension/tick arrays, sqrt_price_limit default, min-output/threshold checks. Program IDs: mainnet `CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK`, devnet `DRayAUgENGQBKVaX8owNhgzkEDyoHTGVEGHVJT1E9pfH`. Sources: https://raw.githubusercontent.com/raydium-io/raydium-clmm/master/programs/amm/src/instructions/swap_v2.rs, https://raw.githubusercontent.com/raydium-io/raydium-clmm/master/programs/amm/src/lib.rs. | No immediate change. |
| Raydium CLMM IDL account-order verification | Code builds swap_v2 accounts manually; guessed raydium-idl JSON paths 404. | Incomplete | IDL fetch attempts 404 at guessed paths under `raydium-io/raydium-idl` (layout differs). Need actual IDL path/rev confirmation before changing instruction layout. | Open item: confirm against exact IDL file used by deployment target. |
| Orca Whirlpools | No Orca adapter in workspace. | Not implemented / cannot verify | No `arb-orca*` crate in workspace members. No local code for swap_v2/two_hop_v2/adaptive fees. | Open item if needed. |
| Meteora DLMM | Uses pinned official `commons` (`MeteoraAg/dlmm-sdk` rev `1532e540...`) for quote math; validates mints/extensions/PDAs; builds swap2. | OK (SDK-pinned) / partial source audit | Local Cargo pins commons rev 1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1. Code uses commons quote/bin array logic and rejects unsupported Token-2022 extensions/active transfer hooks. Source: `Cargo.toml`, `crates/arb-meteora-dlmm/src/lib.rs`, https://raw.githubusercontent.com/MeteoraAg/dlmm-sdk/main/README.md. | Keep pin; re-audit when bumping SDK. |
| Meteora multi-bin / partial fill | Adapter rejects when no bin-array prefix fully consumes requested input. | OK | Local DLMM code requires full consumption and errors on insufficient liquidity/bin arrays. | No change. |
| Token-2022 / mint safety | Raydium + Meteora paths decode mints via StateWithExtensions and reject unsupported/unsafe extensions; epoch-aware transfer fee handling present. | OK | Local: `arb-raydium/src/lib.rs` transfer_fee + extension checks; `arb-meteora-dlmm/src/lib.rs` mint extension allowlist/rejections. | No change. |
| Account decoding safety | Owner/discriminator/PDA/vault/oracle/pool-id checks present in inspected adapters. | OK | Local: `arb-raydium/src/clmm.rs`, `arb-raydium/src/cpmm.rs`, `arb-meteora-dlmm/src/lib.rs`. | No change. |
| f64 in hot math paths | No f64/f32 found in strategy/raydium/meteora/tx src. | OK | `rg` search returned no matches. | No change. |
| CLMM multi-tick traversal | Uses actual tick-array walk with bitmap extension and limits. | OK | Local CLMM adapter + clmm_math modules. | No change. |
| Optimizer 2-hop naming (`find_optimal_2hop_arb`) | Function name not present. | Naming mismatch only | Uses `optimize_loan_amount*`/graph search; no `find_optimal_2hop_arb` symbol. | No change. |
| Optimizer dynamic tip / ranking | 2-hop and multi-hop paths support tip-aware scoring/convergence; ranking by landing EV exists. | OK | `crates/arb-strategy/src/optimizer.rs`, `graph.rs`, `engine.rs`. | Keep tests for edge cases. |

## Fixes Applied

- Added this audit report (`docs/research/SOLANA-ARBITRAGE-AUDIT-2026-12-22.md`).
- Minimal Jito routing hardening (no default behavior change): clarified DBI route as operator-confirmed-only in `crates/arb-executor/src/lib.rs` (comment + fail-fast error text) and `docs/JITO_EXECUTION.md`.
- Added executor unit test `large_v1_without_dbi_fails_fast_with_actionable_error` to lock the existing safe behavior (oversized v1 without DBI config is rejected before network I/O).

## Verification

- Targeted `arb-executor` tests (sequential, `--lib`) passed:
  - `large_v1_without_dbi_fails_fast_with_actionable_error` — PASS
  - `jito_transaction_size_limits_follow_wire_version` — PASS
- Earlier full/crate-parallel attempts on Windows hit `LNK1104` proc-macro DLL lock contention when multiple `cargo test` processes shared the same `target`; rerun affected crates sequentially for clean baseline.
- Evidence gathered via official docs/source fetches and local static inspection.

## Open Items

- AMM v4 deep audit (layouts/instructions/fees) still pending.
- Orca support/audit not possible (no adapter in workspace).
- Confirm Raydium IDL JSON account-order source paths/revisions before instruction-layout edits.
- Confirm Jito DBI endpoint contract/auth semantics for >1232B v1 bundles (if not confirmed, consider making DBI route opt-in/disabled by default in a follow-up). Current code keeps V1 route but fails fast with actionable error when DBI is unconfigured.
- If Jupiter integration is added, use Swap API v2 (`https://api.jup.ag/swap/v2`) and treat v1 as legacy.
