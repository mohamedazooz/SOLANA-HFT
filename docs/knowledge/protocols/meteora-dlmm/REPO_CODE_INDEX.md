# SOLANA-HFT — DLMM-related code index

Evidence: workspace scan **2026-12-08**. Class: `VERIFIED_IN_OFFICIAL_SOURCE` (this repo).

Use with [`SDK_SOURCE_INDEX.md`](SDK_SOURCE_INDEX.md) and topic pages `01`–`08`. The adapter
must not reimplement symbols already in pinned `commons`.

## Adapter (authoritative integration)

| Path | Role |
| --- | --- |
| `crates/arb-meteora-dlmm/src/lib.rs` | `MeteoraDlmmAdapter`: decode LbPair / bin arrays / bitmap extension, `quote_exact_in` via `commons`, `build_swap_instruction`, mint gates, `ProtocolQuote` fee split |
| `crates/arb-meteora-dlmm/src/pda.rs` | Program-scoped PDA derivation and bounded cache for current preset-pool, legacy pair variants, permission/customizable pools, oracle, reserves, bin arrays, bitmap extension, rewards, token badges, and event authority; SDK-parity tests |
| `crates/arb-meteora-dlmm/tests/fixtures.rs` | Golden quotes, multi-bin variable-fee parity, Token-2022, bitmap extension |
| `crates/arb-meteora-dlmm/tests/sdk_historical_vector.rs` | SDK-historical mainnet bytes → `commons` + adapter quote parity |
| `crates/arb-meteora-dlmm/tests/fixtures/sdk_mainnet/` | Saved account `.bin` + `manifest.json` |
| `crates/arb-meteora-dlmm/tests/fixtures/live_mainnet/` | RPC snapshots by slot |
| `crates/arb-meteora-dlmm/tests/fixtures/scripts/fetch_live_pool_vector.py` | Refresh live_mainnet |
| `crates/arb-meteora-dlmm/tests/fixtures/scripts/diff_vector_drift.py` | `lb_pair` hash drift vs `same_slot_etad` |
| `crates/arb-meteora-dlmm/tests/fixtures/scripts/run_commons_swap_integration.*` | Upstream BPF swap tests |
| `docs/knowledge/protocols/meteora-dlmm/ON_CHAIN_VALIDATION.md` | Program-test and simulate procedures |
| `crates/arb-meteora-dlmm/Cargo.toml` | Pins `commons` git rev |

## Protocol interface and math boundaries

| Path | Role |
| --- | --- |
| `crates/arb-protocol-interface/src/lib.rs` | `DexAdapter` trait — quote / swap ix contract |
| `crates/arb-math/` | Shared integer helpers — **not** DLMM bin math |

## Discovery, routing, execution (consumes adapter)

| Path | Role |
| --- | --- |
| `apps/bot/src/scanner/scan_multi/discovery.rs` | Pool / account discovery |
| `apps/bot/src/scanner/scan_multi/run.rs` | Scan loop |
| `apps/bot/src/router.rs` | Route assembly |
| `apps/bot/src/universe.rs` | Venue universe |
| `crates/arb-strategy/src/bamos.rs` | Sizing / opportunity math (cross-DEX) |
| `crates/arb-executor/src/engine.rs` | Execution orchestration |
| `crates/arb-tx/tests/compose.rs` | Transaction composition tests |

## Config and CI

| Path | Role |
| --- | --- |
| `crates/arb-config/src/env.rs`, `validate.rs` | Env validation (may reference venues) |
| `.github/workflows/dlmm-quote-tests.yml` | DLMM quote test workflow |

## Project docs (contracts — KB wins on SDK conflicts)

| Path | Role |
| --- | --- |
| `docs/knowledge/protocols/meteora-dlmm/` | **Canonical** protocol KB |
| `docs/knowledge/protocols/meteora-dlmm/CALCULATION_METHOD_AUDIT.md` | Commons vs adapter quote path, fees, depth hints, golden test evidence |
| `docs/meteora/00-index.md` … `07-test-matrix.md` | Older study notes |
| `docs/DLMM_QUOTE_ENGINE.md`, `docs/DYNAMIC_FEES.md`, `docs/21-meteora-bin-array-engineering.md` | Engineering contracts |

## Explicit non-owners

| Area | Rule |
| --- | --- |
| `crates/arb-ingestion/` | WebSocket / feeds only — no DLMM math |
| `crates/arb-damm-v2/` | DAMM v2 — different program |
| `docs/knowledge/dysnix/` | RPC / landing — no DLMM formulas |

When adding DLMM behavior, touch the adapter first; wire bot/strategy only after
quotes and account sets match [`03-swap-algorithm.md`](03-swap-algorithm.md) and
[`01-accounts-and-pdas.md`](01-accounts-and-pdas.md).