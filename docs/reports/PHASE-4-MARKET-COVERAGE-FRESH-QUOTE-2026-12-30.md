# SOLANA-HFT — Phase 4 Report: Market Coverage & Fresh Quote Completion

**Date:** 2026-12-30
**Branch:** `feat/phase2-phase3-shadow-readiness` (`6a60b67`, PR `#144` against `main`)
**Mode & Cluster:** Shadow-only (`APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta`, `SCAN_SIMULATE=0`)
**Artifacts Directory:** [`artifacts/phase4-20261230/`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase4-20261230)

---

## 1. Executive Summary

Phase 4 repaired the target-market inventory, discovery provenance, classification, RPC singleflight deduplication, scheduler market fairness, and reporting pipeline across the eight target markets while strictly preserving shadow-only execution, WSOL-only Kamino flash loans, and fail-closed quote and Token-2022 safety guarantees:

- **Explicit Inventory Refresh (`SCAN_CURATED_REFRESH=1`) & 10-Point Verification:** Evaluated `195` curated and bridge pool records across Meteora DLMM Data API, Raydium API-v3 (`/pools/info/list` by liquidity and `volume24h`), and existing targeted inventory, deduplicating by `(pool_address, program_id)`. `115` pools passed all 10 on-chain and adapter compatibility checks, and `2` missing verified pools were added to [`data/mainnet-full-universe-wsol-only-normalized-2026-12-29.json`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/data/mainnet-full-universe-wsol-only-normalized-2026-12-29.json) (normal runs still read local inventory without hitting Data APIs).
- **Root Causes Proven for All Blocked Target Markets:**
  - `ANT/USDC` (`ANTBTZQ1EUuTxUs3tfeampxdqTWPHmwyJmcWj4xoAyNe`) and `NVDAx/SOL` (`Xsc9qvGR1efVDFGLrVsmkzv3qi45LTBjeUKSPmx9qEh`) do have live on-chain pools (`7` and `5` discovered/on-chain verified), **not** missing pools: every discovered pool fails fail-closed Token-2022 security gates (`PermanentDelegate`, `ConfidentialTransferMint`, and/or active unallowlisted `TransferHook` extensions). Phase 3 previously dropped them silently before `curated.rs`, misreporting `no_supported_pool_discovered`.
  - `JUP/SOL` (`JUPyiwrYJFskUPiHa7hkeR8VUtAeFoSYbKedZNsDvCN`) was previously misclassified as `stale_snapshot_deferred` because appended `priority_fee_source=...stale-cache...` matched substring `"stale"` before `"price impact"` in `arb-errors`. After fixing classifier precedence and scheduler fairness, `JUP/SOL` reached `exact_quote_completed` (`UNPROFITABLE_GROSS`, e.g., `-532` to `-11,930` lamports raw across completed evaluations).
  - `ZEC/SOL` (`A7bdiYdS5GjqGFtxf17ppRHtDKPkkRqbKtR27dxvQXaS`) was NOT graph-disconnected: all `16` WSOL-rooted cycles were constructed, `15` were pruned by `spot_filter` (`RejectNegativeSpread`), `1` (`Meteora-DLMM -> Raydium-CLMM`) passed spot screening, reached `2` worker completions in Run A (superseded by WS revision churn before harvest), and completed `route_reevaluated` in Run B with `quote_rejected` (`rejection_code: marginal_spread`).
  - `WSOL/PUMP` (`pumpCmXqMfrsAkQ5r49WcJnRayYRqmXz6ae8H7H9Dfn`) suffered from per-market starvation in `QuoteScheduler` (fixed via `MarketPairKey` fair round-robin + anti-monopoly lead bound and `enqueued_at` preservation on coalesce), AND provenance verification established that `9/11` pools carry an unallowlisted active Token-2022 `TransferHook` (`authority != 0`, `program_id == 0`) while `2/11` have `missing_accounts`. In Run B (`route_reevaluated`), `WSOL/PUMP` reached execution and terminated cleanly at `static_gate rejected route: MintUnsafe` (`rejection_code: unsupported_token_extension`).
- **Coherent Freshness & Profitability:** Zero stale or mixed-revision snapshots were accepted (`clock_temporal_cache_enabled: false`). In comparable 120s-watch + 45s-drain shadow runs (`SCAN_SIMULATE=0`), **0 gross-positive** and **0 net-positive** routes were found (`UNPROFITABLE_GROSS` across completed evaluations).
- **Tests, Formatting & Clippy:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace` (`1,528 passed, 0 failed, 2 ignored`, including deterministic offline `arb-tx` v1 tests) all exited `0`.

---

## 2. Initial Repository State

- **Git Branch & Commit:** `feat/phase2-phase3-shadow-readiness` at `6a60b67` (with open PR `#144` against `main`).
- **Environment Constraints Verified:** All validation runs enforced `APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta`, `SCAN_SIMULATE=0`, `SCAN_WATCH_SECONDS=120`, and `SCAN_FINAL_DRAIN_TIMEOUT_SECONDS=45` (explicitly overriding `.env` where `SCAN_SIMULATE=1` and `SCAN_WATCH_SECONDS=0`).
- **Gitignore Policy:** `.gitignore` was left completely untouched; the operational inventory file remains in `data/` and sanitized machine-readable provenance/reports were exported to [`artifacts/phase4-20261230/`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase4-20261230).

---

## 3. Protected User Modifications

- [`docs/reports/METEORA-INVENT-DEEP-AUDIT.md`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/docs/reports/METEORA-INVENT-DEEP-AUDIT.md) and all pre-existing Phase 1–3 working tree state were preserved intact without reverts, resets, commits, or pushes.

---

## 4. Files Changed and Reasons

| File | Purpose of Modification |
|---|---|
| [`.env.example`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/.env.example) | Documented Phase 4 opt-in curated refresh env vars (`SCAN_CURATED_REFRESH`, `SCAN_CURATED_REFRESH_ONLY`, `SCAN_CURATED_REFRESH_DLMM_PAGES`, `SCAN_CURATED_REFRESH_RAYDIUM_PAGES`, `SCAN_CURATED_PROVENANCE_FILE`). |
| [`crates/arb-config/src/lib.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-config/src/lib.rs) | Registered the 5 `SCAN_CURATED_*` env keys in strict env test/guard allowlists (`50 passed, 0 failed`). |
| [`crates/arb-errors/src/lib.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-errors/src/lib.rs) | Fixed `classify_rejection_text` precedence (`insufficient_liquidity` & `price_impact_limit_exceeded` before `"stale"`, strips `priority_fee_source=` trailer before staleness match, maps `MintUnsafe`/`UnknownTokenExtension` -> `unsupported_token_extension`) + regression test (`5 passed, 0 failed`). |
| [`crates/arb-tx/src/lib.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-tx/src/lib.rs) | Added deterministic offline v1 composition test (`offline_multi_hop_v1_composition_orders_instructions_validates_metas_and_seals_v1`) validating instruction ordering, account metas, no ComputeBudget injection, v1 sealing, `<= 4096` byte and `<= 64` account limits (`70 passed, 0 failed`). |
| [`apps/bot/src/scanner/scan_multi/curated.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/curated.rs) | Implemented explicit `SCAN_CURATED_REFRESH=1` discovery (Meteora DLMM Data API + Raydium API-v3), `(pool_address, program_id)` deduplication, 10-point on-chain & adapter verifier, Token-2022 extension diagnostics, `data/` inventory update, provenance export, 12-metric `build_market_funnels_v2`, and 5 deterministic tests. |
| [`apps/bot/src/scanner/scan_multi/discovery.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/discovery.rs) | Added `mint_account_passes_hygiene` helper to distinguish mint-level Token-2022 hygiene drops from missing pools. |
| [`apps/bot/src/scanner/scan_multi/spot_filter.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/spot_filter.rs) | Added `hydrate_and_screen_with_rejected` to track pre-`spot_filter` vs post-`spot_filter` routes (`ZEC/SOL`, `WSOL/PUMP`). |
| [`apps/bot/src/scanner/scan_multi/snapshot.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/snapshot.rs) | Added `SingleflightCoordinator` (in-flight deduplication only, `clock_temporal_cache_enabled: false`), `execute_singleflight_batch`, `clock_fetch_rpc` latency tracking, per-provider concurrency telemetry, and deterministic singleflight unit test. |
| [`apps/bot/src/scanner/scan_multi/evaluation.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/evaluation.rs) | Added `quote_execution_cpu`, `multi_hop_route_eval_cpu`, and fee snapshot provenance fields (`observation_slot`, `kamino_flash_loan_fee_source`, `kamino_flash_loan_fee_floor_applied`, `kamino_reserve_flash_loan_fee_sf`, `kamino_minimum_flash_loan_fee_sf`, `ata_rent_deducted_from_route_profit`, `costs_complete`, `costs_incomplete_reasons`). |
| [`apps/bot/src/scanner/scan_multi/run/quote_workers.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/run/quote_workers.rs) | Added worker busy-time / utilization metrics (`worker_utilization_permille`, `worker_busy_ms`) and enriched `stale_previous_quote` provenance when late WS updates invalidate completed quotes. |
| [`apps/bot/src/scanner/scan_multi/run/scheduler.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/run/scheduler.rs) | Added `MarketPairKey` per-market sub-heaps in `FamilyState`, `MARKET_MONOPOLY_LEAD = 2` fairness guard, preserved `enqueued_at` aging across coalescing, `per_market` metrics in `summary()`, and deterministic fairness unit test. |
| [`apps/bot/src/scanner/scan_multi/run/entry.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/run/entry.rs) & [`mod.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/mod.rs) | Wired early `dex_router` construction, opt-in curated refresh, pre-hygiene/pre-spot-filter capture, per-market dispatch/snapshot tracking, `harvest_cpu`, singleflight & utilization telemetry, and `build_market_funnels_v2`. |

---

## 5. Discovery Sources and Verified Pools

Explicit curated refresh ran under shadow constraints with `SCAN_CURATED_REFRESH=1`, `SCAN_CURATED_REFRESH_ONLY=1`, `SCAN_CURATED_REFRESH_DLMM_PAGES=10`, and `SCAN_CURATED_REFRESH_RAYDIUM_PAGES=5` (see [`curated-refresh.stderr.log`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase4-20261230/curated-refresh.stderr.log) and [`curated_discovery_provenance.json`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase4-20261230/curated_discovery_provenance.json)):

- **Sources & Deduplication:** `195` total curated and bridge pool records across Meteora DLMM Data API (`meteora-dlmm-datapi`), Raydium API-v3 (`raydium-api-v3-liquidity`, `raydium-api-v3-volume24h`), and `existing-targeted-inventory`, deduplicated by canonical `(pool_address, program_id)`:
  - `meteora-dlmm-datapi+existing-targeted-inventory`: `88`
  - `existing-targeted-inventory`: `84`
  - `raydium-api-v3-liquidity+raydium-api-v3-volume24h+existing-targeted-inventory`: `7`
  - `raydium-api-v3-liquidity+existing-targeted-inventory`: `5`
  - `meteora-dlmm-datapi`: `4` (new)
  - `raydium-api-v3-volume24h`: `4` (new)
  - `raydium-api-v3-liquidity+raydium-api-v3-volume24h`: `2` (new)
  - `raydium-api-v3-volume24h+existing-targeted-inventory`: `1`
- **10-Point Verification Outcome (`195` records):**
  - `115` `verified_supported` (`passed 10-point on-chain and adapter verification`).
  - `2` newly discovered verified pools added to `data/mainnet-full-universe-wsol-only-normalized-2026-12-29.json` (`10,662 -> 10,664` total pools).
  - `80` rejected fail-closed with explicit reasons:
    - `11` Meteora DLMM / `2` Meteora DLMM + `1` Raydium CLMM etc. Token-2022 `PermanentDelegate` (`11` Meteora ANT + `8` Meteora NVDAx = `19` across target/bridge records).
    - `18` `TransferHook` (`15` Meteora PUMP `TransferHook` unallowlisted + `3` PUMP Raydium + `3` NVDAx Raydium + `2` ANT Raydium = `23` total across all records: `15` unallowlisted Meteora PUMP + `8` Raydium unsupported active `TransferHook` across ANT/NVDAx/PUMP).
    - `19` zero absorbable depth in both swap directions.
    - `16` missing required pool/vault/oracle accounts on-chain.
    - `3` no bin array with liquidity within take range `48` (`cocXYE...`, `8FVK73...`, `H73R1r...`).
- **Per-Target-Market Provenance Breakdown (`curated_discovery_provenance.json`):**
  - `SOL/USDC`: `61` total (`46` verified supported, `13` insufficient liquidity, `1` missing accounts, `1` no bin array within take range `48`).
  - `SOL/USDT`: `12` total (`7` verified supported, `2` insufficient liquidity, `3` missing accounts).
  - `JUP/SOL`: `21` total (`18` verified supported, `2` insufficient liquidity, `1` missing accounts).
  - `WBTC/SOL`: `19` total (`16` verified supported, `2` no bin array within take range `48`, `1` insufficient liquidity).
  - `ZEC/SOL`: `11` total (`9` verified supported, `2` missing accounts).
  - `WSOL/PUMP`: `11` total (`0` verified supported — `8` Meteora DLMM active `TransferHook` unallowlisted, `1` Raydium CLMM `TransferHook` unsupported, `2` missing accounts).
  - `ANT/USDC`: `7` total (`0` verified supported — `6` Meteora DLMM `PermanentDelegate` rejected, `1` Raydium CLMM `TransferHook` unsupported).
  - `NVDAx/SOL`: `5` total (`0` verified supported — `4` Meteora DLMM `PermanentDelegate` rejected, `1` Raydium CLMM `TransferHook` unsupported).

*(Verified curated + bridge snapshot inventory was also exported to [`curated_verified_inventory.json`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase4-20261230/curated_verified_inventory.json): `205` curated+bridge pools across `17` undirected mint edges, plus `10` Kamino WSOL/other catalog reserves.)*

---

## 6. Per-Market Lifecycle Table (Run A: `SCAN_CURATED_MARKETS=1`, 120s Watch + 45s Drain)

Run A executed with `discovered_pool_count: 10,664`, `monitored_pool_count: 160`, `candidate_route_count: 54` (`96` spot-screened, `42` rejected negative spread), and `exact_quotes`: `34` total completed exact route evaluations (`4` terminal exact routes + `34` re-evaluations, with `99` stale discards and `37` stale cancellations).

| Priority | Market | Pools Disc. | Pools Verified | Pools Supp. | Pools Elig. | Routes Const. | Spot Pass | Cand. Queued | Cand. Disp. | Snap. Comp. | Exact Quotes (incl. WS-inv.) | Gross+ / Net+ / Exec | Terminal / Active Funnel State |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| P0 | **SOL/USDC** | 55 | 55 | 55 | 55 | 16 | 11 | 11 | 10 | 8 | 2 (6) | 0 / 0 / 0 | `exact_quote_completed` (`UNPROFITABLE_GROSS`) |
| P0 | **SOL/USDT** | 11 | 11 | 11 | 11 | 16 | 16 | 16 | 8 | 5 | 0 (3) | 0 / 0 / 0 | `exact_quote_completed` (`UNPROFITABLE_GROSS`; 3 WS-invalidated) |
| P0 | **JUP/SOL** | 21 | 21 | 21 | 21 | 16 | 10 | 10 | 7 | 7 | 1 (3) | 0 / 0 / 0 | `exact_quote_completed` (`UNPROFITABLE_GROSS`) |
| P0 | **WBTC/SOL** | 19 | 19 | 19 | 19 | 16 | 11 | 11 | 9 | 3 | 0 (3) | 0 / 0 / 0 | `exact_quote_completed` (`marginal_spread_rejected`; 3 completed) |
| P0 | **ZEC/SOL** | 11 | 11 | 11 | 11 | 16 | 1 | 1 | 1 | 0* | 0 (0)* | 0 / 0 / 0 | `scheduled` in Run A (*scheduler `per_market`: 2 disp, 2 worker comp*); `quote_rejected` (`marginal_spread`) in **Run B** (`eq[60]`) |
| P0 | **WSOL/PUMP** | 11 | 11 | 11† | 11† | 17 | 5 | 5 | 5 | 0* | 0 (0)* | 0 / 0 / 0 | `scheduled` in Run A (*scheduler `per_market`: 9 disp, 6 worker comp, 3 fast-reject*); `quote_rejected` (`MintUnsafe` / `unsupported_token_extension`) in **Run B** (`eq[78]`) |
| P1 | **ANT/USDC** | 7 | 7 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 / 0 / 0 | `unsupported_pool_configuration` (`hygiene_mint_rejected`: 7; `PermanentDelegate` / `TransferHook` / `ConfidentialTransferMint`) |
| P1 | **NVDAx/SOL** | 5 | 5 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 / 0 / 0 | `unsupported_pool_configuration` (`hygiene_mint_rejected`: 5; `PermanentDelegate` / `TransferHook` / `ConfidentialTransferMint`) |

*\*Note on ZEC/SOL & WSOL/PUMP between Run A vs Run B:* In Run A, both markets were scheduled and executed by workers (`per_market` recorded `2` completions for `ZEC/SOL` and `6` completions + `3` fast-rejects for `WSOL/PUMP`), but concurrent WS notifications discarded those specific results during harvest before `route_reevaluated` persisted. In Run B (`runB-targeted`), both persisted `route_reevaluated`: `ZEC/SOL` route `[60]` (`Meteora-DLMM(ForWDA) -> Raydium-CLMM(2gyt5w)`) failed fail-closed on `marginal_spread`, and `WSOL/PUMP` route `[78]` (`Meteora-DLMM(HbjYfc) -> Meteora-DLMM(EtPcWE)`) failed fail-closed on `static_gate rejected route: MintUnsafe` (`unsupported_token_extension`).
*†Note on WSOL/PUMP in Runtime Hygiene vs Provenance:* `pumpCmXq...`'s Token-2022 `TransferHook` extension sets `program_id = 0` with non-zero `authority`, so Stage-0 mint hygiene in `runA`/`runB` passes it to `spot_filter` (`11` pools), whereas `verify_curated_pools_onchain` (provenance) and runtime `static_gate` / DEX adapters (`arb-meteora-dlmm`, `arb-raydium`, `arb-pool-filter`) correctly reject it as `unsupported_pool_configuration` / `MintUnsafe`.

---

## 7. Route Graph Results (WSOL-Only Flash-Loan Constraint)

- **Funding Model:** Strictly **WSOL-only Kamino flash loans** (`8` active WSOL reserves, `kamino_loanable_mints: 1`). No USDC, ZEC, or other borrow mints were added.
- **Verified Inventory Graph (`curated_verified_inventory.json`, `205` curated+bridge pools across `17` undirected edges):**
  - `SOL/USDC` (`55`), `SOL/USDT` (`11`), `JUP/SOL` (`21`), `WBTC/SOL` (`19`), `ZEC/SOL` (`11`), and bridge edges (`USDC/USDT` `14`, `JUP/USDC` `8`, `USDC/WBTC` `7`, `USDC/ZEC` `8`, `USDT/WBTC` `3`) are all connected to `WSOL` without synthetic edges.
  - **`ZEC/SOL` Finding:** Previously misreported as `route_graph_disconnected`. In reality `11` verified `ZEC/SOL` pools (`8` Meteora DLMM, `3` Raydium CLMM) construct `16` real WSOL-rooted cycles. `15` are pruned pre-dispatch by `spot_filter` (`RejectNegativeSpread`), leaving `1` cycle (`ForWDA -> 2gyt5w`) which is evaluable and exits fail-closed on `marginal_spread`.
  - **`ANT/USDC` & `NVDAx/SOL` Multi-Hop Connectivity Finding:** Although `7` `ANT<->USDC`, `7` `ANT<->WSOL`, `8` `NVDAx<->USDC`, and `5` `NVDAx<->WSOL` pools exist on-chain alongside `55` `WSOL<->USDC` pools, **0 pools pass Token-2022 mint hygiene and DEX adapter validation** because both mints carry `PermanentDelegate` / `ConfidentialTransferMint` / active `TransferHook` extensions. Consequently, neither `WSOL -> USDC -> ANT -> USDC -> WSOL` nor `WSOL <-> NVDAx <-> WSOL` can produce executable edges under current safety gates (`0` synthetic edges invented).
  - **`WSOL/PUMP` Finding:** `11` `PUMP<->WSOL`, `9` `PUMP<->USDC`, and `1` `PUMP<->USDT` pools exist in raw inventory, generating `17` routes (`5` spot-passed in Run A), all of which are adapter-incompatible due to `PUMP`'s active `TransferHook`.

---

## 8. Exact Quote Results

Zero profitable routes exist in either shadow run; all completed exact quotes are genuinely negative gross:

- **Run A (`runA-curated-report.json` / `runA-curated.stdout.log`):**
  - `SOL/USDC`: `9` `route_reevaluated` events (`UNPROFITABLE_GROSS`), gross profit `-4,669` to `-20,519` lamports at `1,000,000` raw loan amount (`0.001` SOL).
  - `SOL/USDT`: `3` `route_reevaluated` events (`UNPROFITABLE_GROSS`), gross profit `-1,050`, `-1,174`, `-697,272` lamports at `1,000,000` raw.
  - `JUP/SOL`: `4` `route_reevaluated` events across `3` routes (`UNPROFITABLE_GROSS`), gross profit `-532`, `-8,965`, and `-11,930` lamports at `1,000,000` raw.
  - `WBTC/SOL`: `18` `route_reevaluated` events across `6` routes — `3` sized routes (`UNPROFITABLE_GROSS`, `-12,929` at `2,269,035` raw; `-81,167` at `17,684,545` raw; `-239,094` at `17,761,236` raw) and `3` `quote_rejected` (`marginal_spread` / `price_impact_limit_exceeded` up to `260 bps > 50 bps`).
- **Run B (`runB-targeted-report.json` / `runB-targeted.stdout.log`):**
  - `exact_evaluated_route_count: 8` (`4` terminal `no_positive_size_after_modeled_costs`, `4` terminal `quote_rejected`), `exact_route_reevaluations: 49`.
  - Curated market `route_reevaluated` events observed: `SOL/USDC` (`-2,290`), `SOL/USDT` (`-1,183`), `SOL/JUP` (`-7,765`, `-9,167`), `SOL/WBTC` (`quote_rejected: marginal_spread`), `SOL/ZEC` (`2` events for `eq[60]`, `quote_rejected: marginal_spread`), `SOL/PUMP` (`eq[78]`, `quote_rejected: MintUnsafe` / `unsupported_token_extension`).

---

## 9. RPC Latency Comparison (CPU vs Network Separated)

| Stage / Metric | Phase 3 Baseline | Phase 4 Run A (`curated`) | Phase 4 Run B (`targeted`) |
|---|---|---|---|
| `provider_selection_cpu` | `~2 µs` p50 | `2 µs` p50 (`4 µs` p95, `8 µs` p99, `n=252`) | `2 µs` p50 (`3 µs` p95, `7 µs` p99, `n=200`) |
| `account_batch_fetch_rpc` (Network) | `119–398 ms` p50 range | `157.99 ms` p50 (`1,075.9 ms` p95, `1,739.3 ms` p99, `n=372`) | `122.29 ms` p50 (`1,138.5 ms` p95, `2,904.0 ms` p99, `n=308`) |
| `clock_fetch_rpc` (Network, no cache) | — | `392.05 ms` p50 (`n=3`) | `277.89 ms` p50 (`n=3`) |
| `provider_attempt_total_rpc` | — | `164.10 ms` p50 (`1,074.3 ms` p95, `1,739.7 ms` p99, `n=366`) | `129.84 ms` p50 (`1,138.5 ms` p95, `2,904.0 ms` p99, `n=308`) |
| `snapshot_assembly_cpu` | `21–35 µs` p50 | `23 µs` p50 (`271 µs` p95, `559 µs` p99, `n=366`) | `20 µs` p50 (`120 µs` p95, `190 µs` p99, `n=308`) |
| `snapshot_validation_cpu` | `25–41 µs` p50 | `39 µs` p50 (`3,395 µs` p95, `6,469 µs` p99, `n=516`) | `42 µs` p50 (`1,361 µs` p95, `2,829 µs` p99, `n=402`) |
| `quote_execution_cpu` | — | `205.53 ms` p50 (`708.8 ms` p95, `739.3 ms` p99, `n=50`) | `99.17 ms` p50 (`322.7 ms` p95, `362.2 ms` p99, `n=24`) |
| `multi_hop_route_eval_cpu` | — | `221.20 ms` p50 (`716.7 ms` p95, `744.3 ms` p99, `n=50`) | `111.11 ms` p50 (`328.4 ms` p95, `375.5 ms` p99, `n=24`) |
| `harvest_cpu` | — | `180 µs` p50 (`14.51 s` p95, `18.95 s` p99, `n=53`) | `128 µs` p50 (`20.76 s` p95, `22.49 s` p99, `n=41`) |

- **Singleflight & Provider Concurrency Evidence:**
  - `clock_temporal_cache_enabled: false` in both runs (enforcing Scope Lock #3).
  - Run A: `432` requests issued across `3` RPC providers (Helius `347` / peak conc. `6`, Alchemy `71` / peak `5`, Solami `14` / peak `2`; overall peak concurrency `7`), `0` runtime singleflight hits because distinct 2-hop routes request distinct `(url, sorted_keys_with_clock, min_context_slot)` key sets. Run B: `315` requests (Helius `289` / peak `4`, Alchemy `17` / peak `3`, Solami `9` / peak `1`; peak concurrency `5`), `0` hits.
  - Note: Phase 4 `SingleflightCoordinator` determinism is verified offline via `singleflight_deduplicates_concurrent_identical_batches_without_temporal_caching`; cross-route live RPC sharing would require key-level sub-batch coalescing (not just identical full-batch coalescing), left as a bounded next-phase optimization.

---

## 10. Snapshot Freshness Comparison

- **Zero Incoherent Snapshots:** Every accepted `route_reevaluated` sample with a completed quote satisfied `all_quote_accounts_same_slot: true`.
- **Freshness Metrics:**
  - **Run A (`curated`, 120s watch / 45s drain):** `34` accepted exact evaluations (`27` by revision, `7` by newer snapshot slot), `99` stale quote results discarded, `37` stale revision cancellations (`139` submitted/completed jobs; `0` expired; `2,243` / continuous WS updates across `160` monitored pools). Stale discard ratio per completed job = `99 / 139 = 71.2%` (expected under 160-pool high-frequency WS churn with zero Clock/stale cache).
  - **Run B (`targeted`, 120s watch / 45s drain):** `49` accepted exact evaluations (`42` by revision, `7` by newer snapshot slot), `56` stale quote results discarded, `17` stale revision cancellations (`105` submitted/completed jobs; `2,185` WS account notifications, `800/800` WS subscriptions confirmed, `0` reconnects). Stale discard ratio per completed job = `56 / 105 = 53.3%`.
- **Outcome vs Phase 3:** `JUP/SOL` moved from Phase 3 `stale_snapshot_deferred` -> Phase 4 `exact_quote_completed` (`1` active terminal exact quote + `3` completed in-window in Run A; `4/4` worker completions in Run B). Network RPC latency (`122–158 ms` p50) remains the dominant driver of mid-flight slot drift.

---

## 11. Scheduler Fairness and Worker Utilization

- **Worker Utilization:** `4` workers in both runs (unchanged; Scope Lock #6.3 preserved).
  - Run A: `worker_busy_ms: 137,253` (`18.7%` utilization across wall window).
  - Run B: `worker_busy_ms: 94,969` (`12.3%` utilization across wall window).
- **Queue & Scheduler Latencies:**
  - Run A: `quote_queue_wait` p50/p95/p99 = `456.6 ms / 2,460.8 ms / 2,942.9 ms`; `scheduler_wait` p50/p95/p99 = `0.148 ms / 12,198.8 ms / 19,572.7 ms`; `execution` p50/p95/p99 = `676.9 ms / 3,269.6 ms / 7,188.8 ms`; `fast_reject_total: 37` (`4 µs` p50); `coalesced: 127`, `obsolete: 124`, `expired: 0`.
  - Run B: `quote_queue_wait` p50/p95/p99 = `361.7 ms / 1,175.8 ms / 2,109.4 ms`; `scheduler_wait` p50/p95/p99 = `2,934.6 ms / 31,705.2 ms / 48,689.3 ms`; `execution` p50/p95/p99 = `644.1 ms / 3,002.1 ms / 6,064.5 ms`; `fast_reject_total: 17` (`3 µs` p50); `coalesced: 133`, `obsolete: 351`, `expired: 0`.
- **Per-Market Fairness (`quote_scheduler.per_market`):**
  - Run A (`139` dispatches total): `WBTC/SOL` (`41` disp, `39` exact, `2` fast-reject), `SOL/USDC` (`39`, `21`, `16`), `SOL/USDT` (`27`, `13`, `10`), `JUP/SOL` (`21`, `15`, `6`), `WSOL/PUMP` (`9`, `6`, `3`), `ZEC/SOL` (`2`, `2`, `0`). Every spot-passing target market received worker service without starvation.
  - Run B (`105` dispatches across `130` routes): `SOL/USDC` (`6` disp, `3` exact, `3` fast-reject), `JUP/SOL` (`4`, `4`, `0`), `WBTC/SOL` (`4`, `4`, `0`), `SOL/USDT` (`3`, `3`, `0`), `WSOL/PUMP` (`3`, `2`, `1`), `ZEC/SOL` (`2`, `2`, `0`), bounded alongside non-curated pairs (`<= 7` dispatches on the busiest non-curated market `he1ius...`).
- **Per-DEX Family Distribution (`per_family`, Run A -> Run B):**
  - `Meteora-DLMM->Meteora-DLMM`: `44` served (`862.6 ms` p50) -> `19` served (`752.8 ms` p50)
  - `Raydium-CLMM->Meteora-DLMM`: `35` served (`1,137.5 ms` p50) -> `18` served (`756.4 ms` p50)
  - `Meteora-DLMM->Raydium-CLMM`: `19` served (`891.8 ms` p50) -> `14` served (`850.6 ms` p50)
  - `DAMM-V2->Meteora-DLMM`: `18` served (`478.8 ms` p50) -> `19` served (`280.5 ms` p50)
  - `Meteora-DLMM->DAMM-V2`: `13` served (`489.6 ms` p50) -> `11` served (`620.6 ms` p50)
  - `DAMM-V2->Raydium-CLMM`: `5` (`824.9 ms`) -> `2` (`606.4 ms`); `Raydium-CLMM->Raydium-CLMM`: `5` (`1,145.6 ms`) -> `3` (`898.9 ms`); plus `DAMM-V2->DAMM-V2` (`7`), `Raydium-CLMM->DAMM-V2` (`6`), `Raydium-CLMM->Raydium-AMMv4` (`3`), and `Raydium-CPMM->Meteora-DLMM` (`3`) in Run B.

---

## 12. Fee Snapshot Verification

- **Kamino Reserve-Specific Fees Preserved:** `kamino_loanable_reserves: 8`, `kamino_loanable_mints: 1` (WSOL-only), `fee_positive_count: 5` (`max_live_fee_sf: 11529215046068`), `fee_zero_count: 3`, `over_100pct_count: 0`, `sentinel_disabled_count: 0`.
- **Immutable Fee Snapshot Provenance (`22` Run A + `18` Run B `route_reevaluated` events):**
  - `kamino_flash_loan_fee_source: "on_chain_reserve"` and `kamino_flash_loan_fee_floor_applied: false` in `100%` of evaluated snapshots.
  - `ata_rent_deducted_from_route_profit: false` in `100%` of snapshots (ATA creation rent is never treated as a recurring swap fee).
  - `base_fee_lamports: 5000`, `jito_tip_lamports: 0` (`jito-bundle-disabled`), `priority_fee_lamports: 25000` (`13` Run A / `14` Run B) or `100000` (`9` Run A / `4` Run B), `observation_slot` recorded per evaluation.
  - **Fail-Closed Completeness Flag:** Because `priority_fee_source` used fallback/background samples (`priority_fee_market_sample_missing_or_stale`), `costs_complete: false` was explicitly preserved across all `40` logged `route_reevaluated` snapshots so net-profit classification fails closed whenever priority-fee market sampling is incomplete.

---

## 13. Gross-Positive and Net-Positive Results

| Metric | Run A (`curated`) | Run B (`targeted`) |
|---|---|---|
| Gross-positive candidates | **0** | **0** |
| Net-positive candidates | **0** | **0** |
| Executable candidates | **0** | **0** |
| Simulation / Submitted | **0** (`SCAN_SIMULATE=0`) | **0** (`SCAN_SIMULATE=0`) |

All completed routes with finite size outputs were genuinely `UNPROFITABLE_GROSS` before execution fees (`-532` to `-697,272` lamports raw).

---

## 14. Test Results

Verified after all final code edits (logs in [`workspace-test.log`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase4-20261230/workspace-test.log)):

- `cargo fmt --all -- --check`: **exit `0`**
- `cargo clippy --workspace --all-targets -- -D warnings`: **exit `0`** (`0` warnings)
- `cargo test --workspace`: **exit `0`** — **`1,528` passed, `0` failed, `2` ignored** (`+8` net passing unit/integration tests vs Phase 3's `1,520`).
- Focused crate / binary runs:
  - `cargo test -p arb-errors`: **`5` passed, `0` failed**
  - `cargo test -p arb-config`: **`50` passed (`48 + 2`), `0` failed**
  - `cargo test -p arb-tx`: **`70` passed (`48 + 12 + 10`), `0` failed** (includes `offline_multi_hop_v1_composition_orders_instructions_validates_metas_and_seals_v1` checking instruction order, metas, no ComputeBudget, v1 sealing, `<= 4096`B, `<= 64` accounts)
  - `cargo test -p bot --bin scan_multi curated`: **`7` passed, `0` failed** (`312` filtered out of `319` total in `scan_multi`)

---

## 15. Shadow Run Configuration

| Run | Mode / Flags | Duration | Artifacts |
|---|---|---|---|
| **Curated Refresh** | `SCAN_CURATED_REFRESH=1`, `SCAN_CURATED_REFRESH_ONLY=1`, `DLMM_PAGES=10`, `RAYDIUM_PAGES=5` | Bounded one-shot | [`curated-refresh.stderr.log`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase4-20261230/curated-refresh.stderr.log), [`curated_discovery_provenance.json`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase4-20261230/curated_discovery_provenance.json), [`curated_verified_inventory.json`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase4-20261230/curated_verified_inventory.json) |
| **Shadow Run A (Curated)** | `SCAN_CURATED_MARKETS=1`, `SCAN_WATCH_SECONDS=120`, `SCAN_FINAL_DRAIN_TIMEOUT_SECONDS=45`, `SCAN_SIMULATE=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled` | `196.00s` total (`178.63s` WS) | [`runA-curated-report.json`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase4-20261230/runA-curated-report.json), [`runA-curated.stdout.log`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase4-20261230/runA-curated.stdout.log), [`runA-curated.stderr.log`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase4-20261230/runA-curated.stderr.log) |
| **Shadow Run B (Targeted)** | `SCAN_INVENTORY_MODE=targeted`, `SCAN_CURATED_MARKETS=0`, `SCAN_WATCH_SECONDS=120`, `SCAN_FINAL_DRAIN_TIMEOUT_SECONDS=45`, `SCAN_SIMULATE=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled` | `206.02s` total (`165.05s` WS) | [`runB-targeted-report.json`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase4-20261230/runB-targeted-report.json), [`runB-targeted.stdout.log`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase4-20261230/runB-targeted.stdout.log), [`runB-targeted.stderr.log`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase4-20261230/runB-targeted.stderr.log) |

All artifacts were scanned and confirmed free of API keys, private keys, query parameters, and credentials.

---

## 16. Remaining Defects and Risks

1. **Cross-Route RPC Sub-Batching:** `SingleflightCoordinator` deduplicates identical full-batch `(url, sorted_keys_with_clock, min_context_slot)` requests (`0` runtime hits in Run A/B because distinct 2-hop routes have distinct pool keys). Per-key sub-batch coalescing within a short micro-window would be needed to share overlapping `WSOL/USDC` pool/vault fetches across routes without adding a Clock temporal cache.
2. **Stage-0 Mint Hygiene vs `TransferHook` Authority (`WSOL/PUMP`):** Runtime Stage-0 mint hygiene admits `TransferHook` mints when `program_id == 0`, causing `WSOL/PUMP` pools to enter `spot_filter` and worker dispatch only to be rejected later by `static_gate` (`MintUnsafe`). Aligning Stage-0 hygiene with adapter `TransferHook` authority checks would save wasted dispatches.
3. **WS-Invalidated Result Accounting (`ZEC/SOL`, `WSOL/PUMP`):** In Run A, worker completions superseded by late WS notifications are counted in `quote_scheduler.per_market.exact_completed` (`2` and `6`) but appear under `scheduled` (`exact_quotes: 0`) in `curated_market_funnel` if no `stale_previous_quote` survived harvest.
4. **Fee Completeness Under Shadow Mode:** `priority_fee_market_sample_missing_or_stale` kept `costs_complete: false` in `40/40` logged snapshots (`priority_fee_lamports` fell back to `25,000` or `100,000` lamports), correctly blocking `net_positive` promotion.
5. **High Tail Scheduler Wait (`scheduler_wait` p99 `19.6s` Run A / `48.7s` Run B):** Driven by coalescing preserving original `enqueued_at` across repeated WS dirty updates (`127` / `133` coalesced events), showing true age rather than artificially reset wait time.

---

## 17. Explicit NOT VERIFIED Items

- Live RPC transaction simulation (`SCAN_SIMULATE=1` / `simulateTransaction`), Jito bundle submission, and mainnet landing rates were **NOT verified** (prohibited by Phase 4 Scope Lock).
- Wallet signing (`SIGNER_BACKEND` enabled) and keypair handling were **NOT verified**.
- End-to-end profitability on any mainnet arbitrage route remains **NOT verified** (`0` gross-positive opportunities observed).
- DBC / DAMM v2 fee changes or unverified Token-2022 `TransferHook` extra-account resolution were **NOT verified** (out of scope).
- `arb-tx` execution against live on-chain ALTs or dynamically populated compute-unit/priority-fee responses from RPC simulation was **NOT verified** (only deterministic offline v1 composition tests were run).

---

## 18. Recommendation for the Next Phase

1. **Do NOT unlock simulation or live execution yet** until Stage-0 mint hygiene aligns with adapter `TransferHook` rejection (`WSOL/PUMP` early exclusion) and fresh priority-fee sampling achieves `costs_complete: true` in shadow runs.
2. **Optional Focused Shadow Tuning:** Add key-level in-flight singleflight sub-batching (while still keeping `Clock` uncached) so routes sharing popular `WSOL` bridge pools reduce `account_batch_fetch_rpc` traffic per quote.
3. **Separate Decision Gate Required:** Only after resolving `costs_complete` and reviewing clean simulated priority-fee behavior should an explicit Phase 5 decision authorize **simulation-only** validation on gross-positive candidates (keeping `ENABLE_LIVE_SUBMIT=false`).

---

## Section 14 — Final Engineering Decision

### Explicit Answers to the 11 Engineering Questions

1. **Are all eight target markets represented correctly in the inventory?**
   **Yes.** All eight (`SOL/USDC`, `SOL/USDT`, `JUP/SOL`, `WBTC/SOL`, `ZEC/SOL`, `WSOL/PUMP`, `ANT/USDC`, `NVDAx/SOL`) are explicitly represented with canonical mint addresses, provenance in [`curated_discovery_provenance.json`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase4-20261230/curated_discovery_provenance.json), and explicit lifecycle classifications (`ANT/USDC` and `NVDAx/SOL` as `unsupported_pool_configuration`, not missing).
2. **Which markets reached exact quote?**
   In Run A (`curated`): `SOL/USDC`, `SOL/USDT`, `JUP/SOL`, and `WBTC/SOL` reached `exact_quote_completed`; `ZEC/SOL` (`2` worker completions) and `WSOL/PUMP` (`6` worker completions) also executed in `per_market` before WS churn. In Run B (`targeted`): `SOL/USDC`, `SOL/USDT`, `JUP/SOL`, `WBTC/SOL`, `ZEC/SOL` (`quote_rejected: marginal_spread`), and `WSOL/PUMP` (`quote_rejected: MintUnsafe`) all produced persisted `route_reevaluated` outcomes.
3. **Which markets have disconnected route graphs?**
   **None via missing pools in P0:** `ZEC/SOL` actually had `16` real WSOL cycles (`15` pruned by `spot_filter`, `1` dispatched and evaluated). `ANT/USDC` (`7` pools) and `NVDAx/SOL` (`5` pools) have **0 adapter-supported edges** due to fail-closed Token-2022 `PermanentDelegate`/`TransferHook`/`ConfidentialTransferMint` restrictions, leaving `0` executable routes (not a synthetic gap).
4. **Is stale snapshot behavior measurably improved?**
   **Mixed / Partially Improved:** `JUP/SOL` was fully unblocked from Phase 3's false `stale_snapshot_deferred` (reclassification bug fixed + fair scheduling -> `exact_quote_completed`), and `0` mixed-revision snapshots were accepted (`all_quote_accounts_same_slot: true`). However, network RPC batch latency (`122–158 ms` p50) still causes high stale discard churn (`99` discards / `139` jobs in Run A; `56` / `105` in Run B) whenever monitored pools receive fast WS updates.
5. **Has RPC work per exact quote decreased?**
   **No measurable runtime decrease yet:** Runtime `SingleflightCoordinator` recorded `0` deduplication hits across `432` Run A and `315` Run B requests because distinct routes generate distinct multi-pool batch keys (unit-tested for concurrent identical batches only). Meanwhile, Run A completed `34` accepted exact evaluations over `372` batch fetches (`10.9` batch fetches per accepted evaluation) and Run B completed `49` over `308` (`6.3` batch fetches per accepted evaluation).
6. **Is the scheduler fair?**
   **Yes.** Anti-monopoly per-market heaps and aging preservation ensured all six eligible curated markets (`SOL/USDC`, `SOL/USDT`, `JUP/SOL`, `WBTC/SOL`, `WSOL/PUMP`, `ZEC/SOL`) were dispatched and served by workers in both Run A (`39 / 27 / 21 / 41 / 9 / 2`) and Run B (`6 / 3 / 4 / 4 / 3 / 2`) without starvation.
7. **Are fee snapshots consistent?**
   **Yes.** All `40` logged `route_reevaluated` fee snapshots consistently used `on_chain_reserve` Kamino fees (`floor_applied: false`), kept `ata_rent_deducted_from_route_profit: false`, recorded `observation_slot` and priority-fee provenance, and failed closed (`costs_complete: false`) when live priority-fee market sampling was stale/missing.
8. **Was any gross-positive opportunity discovered?**
   **No (`0` gross-positive routes in Run A and Run B).**
9. **Was any net-positive opportunity discovered?**
   **No (`0` net-positive routes in Run A and Run B).**
10. **Is the transaction builder independently validated?**
    **Offline Only (`arb-tx` deterministic tests pass: `70 passed, 0 failed`).** Instruction ordering, account metas, V1 version sealing, absence of ComputeBudget injection, byte size `<= 4096`, and account count `<= 64` are validated offline; live RPC simulation and on-chain execution remain untested.
11. **Is simulation-only validation justified now?**
    **No (Deferred).** Zero gross-positive routes exist in current runs, `costs_complete` is `false` due to priority-fee sampling fallback, and `WSOL/PUMP` `TransferHook` filtering should first be tightened in Stage-0 hygiene before investing in a separate simulation gate.

---

### Separated Readiness Verdicts

| Dimension | Verdict | Rationale |
|---|---|---|
| **Engineering readiness** | **PASS (Shadow)** | `cargo fmt`, `cargo clippy -- -D warnings`, and `1,528` workspace tests pass (`0` failures); clean telemetry and fail-closed gates verified. |
| **Market coverage readiness** | **COMPLETE (Classified)** | All 8 target markets explicitly accounted for with on-chain provenance (`5` P0 executable/evaluable, `1` P0 Token-2022 `TransferHook`-blocked `WSOL/PUMP`, `2` P1 Token-2022-blocked `ANT/USDC` & `NVDAx/SOL`). |
| **Quote freshness readiness** | **PARTIAL / BOUNDED** | Zero mixed-slot/stale quotes accepted and `JUP/SOL` resolved, but `53%–71%` stale discard churn remains under `122–158 ms` RPC p50 without cross-route sub-batch coalescing. |
| **Transaction builder readiness** | **OFFLINE VALIDATED ONLY** | `70/70` deterministic `arb-tx` tests pass for v1 bounds & metas; live RPC ALT/simulation behavior unverified. |
| **Simulation readiness** | **NOT JUSTIFIED YET** | Requires fresh non-fallback `costs_complete: true` fee snapshots and a gross-positive candidate stream plus explicit Phase 5 authorization. |
| **Mainnet submission readiness** | **NOT READY** | Safety gates (`ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SCAN_SIMULATE=0`) locked; zero simulation, zero signer integration, zero positive candidates. |
