# Testing, Verification & Benchmarks

## 1. Local Verification Suite
All commands below executed against `HEAD` + working tree on branch `feat/dlmm-multipool-flashloan-execution`:

| Check | Command | Result |
|---|---|---|
| **Formatting** | `cargo fmt --all -- --check` | Pass (`0` exit code) |
| **Linting (All Targets & Features)** | `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` | Pass (`0` warnings/errors) |
| **Full Workspace Test Suite** | `cargo test --workspace --all-features --locked` | **466 passed, 0 failed, 0 ignored** |
| **Workflow YAML Syntax** | Python `yaml.safe_load` across `.github/workflows/*.yml` | Pass (`8/8` valid YAML files) |
| **Devnet Read-Only WebSocket Smoke** | `cargo run --locked -p bot --example devnet_ws_smoke` | Pass (`connected=true`, `slot_updates=2`, `account_updates=2`, `last_slot=530136996`, `last_account_slot=530136994`) |

### Per-Crate Test Breakdown (`cargo test --workspace --all-features --locked`)
- `arb-config`: 23 unit tests passed
- `arb-damm-v2`: 45 unit + 12 (`fixtures`) + 8 (`marginal_rate`) = 65 passed
- `arb-errors`: 2 unit tests passed
- `arb-executor`: 38 unit tests passed (including Jito multi-tx bundle `<=5` and `getTipAccounts` / `getBundleStatuses` mock HTTP tests)
- `arb-ingestion`: 10 unit tests passed (`publish_deduped`, WS error propagation, burst coalescing)
- `arb-kamino-klend`: 9 `fixtures` tests passed (`U68F60` fee parity, 0%-fee active reserve handling)
- `arb-math`: 16 unit + 4 (`fixed_semantics`) + 4 (`u256_oracle`) = 24 passed
- `arb-meteora-dlmm`: 1 unit + 34 (`fixtures`) = 35 passed (Anchor discriminators, reserves, oracle, Token-2022 TLV & unsupported extensions, bitmap extension, negative arrays, dynamic fees, `OnlyY`, gap-jumping)
- `arb-protocol-interface`: 5 unit tests passed (`MultiDexRouter::depth_boundaries`)
- `arb-provider`: 9 unit tests passed
- `arb-raydium`: 64 unit tests passed (integer `clmm_price_impact_bps`, CLMM/CPMM fixtures)
- `arb-state`: 14 unit tests passed (`AccountStore` coordinated locking, `observe_slot`, fork guard)
- `arb-strategy`: 68 unit + 27 (`composition`) = 95 passed (`RouteGraph` 2-pool & 3-hop cycles, no-repeat-pool, `rank_multi_hop_plans`, `optimize_multi_hop_loan_amount`, `RiskGate::admit_multi_hop`, `.sum()` ledger caps)
- `arb-tx`: V1-only unit and composition tests cover `SealedV1::from_wire` roundtrip, Ed25519 verification, 64-inline-address rejection, 4,096-byte envelope limits, non-V1 prefix rejection, and 3-hop DLMM flash composition. Legacy/V0/ALT builders and fallback tests are removed.
- `arb-types`: 4 unit tests passed
- `bot`: reconciliation tests cover V1 `transactionConfig` enforcement, wallet-wide SPL balance deltas, exposure release, realized PnL double-entry, and WebSocket coalescing. Legacy/V0 `loadedAddresses` reconciliation is removed.

## 2. Reproducible Pipeline Benchmark (`apps/bot/examples/bench_pipeline.rs`)
Executed via `cargo run --locked -p bot --example bench_pipeline` (unoptimized debug profile on Windows host; `200` iterations per micro-stage using real decoded DLMM + Kamino snapshots):

- `dlmm_quote_us`: **663 us/op**
- `route_graph_discovery_us`: **57 us/op** (`6` discovered cycles across 4 pools)
- `three_hop_eval_us`: **2,755 us/op**
- `sizing_optimizer_32_cands_us`: **50,132 us** (`32` evaluated candidates)
- `v1_compose_seal_sign_roundtrip_us`: **2,233 us/op**

*(Note: `--release` native `openssl-sys` build from C source on this Windows shell timed out past 240s, so timings above reflect debug-profile measurements; CI release caching on Linux executes full release builds.)*

## 3. Historical Devnet Finalized Flash-Loan Evidence
A prior finalized Devnet flash-loan execution test on this repository is archived in `docs/reports/DEVNET-EXECUTION-REPORT-2026-12-06.md` (`7Xj8vPGn...` at slot `530093245`, `+2,958,935` lamports net balance change). No live mainnet or funded write transactions were executed during this branch's verification.
