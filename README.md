# SOLANA-HFT

Rust-based Solana atomic arbitrage research and execution workspace. The engine discovers candidate cycles, models pool-specific liquidity and fees, sizes flash-loan routes, composes atomic transactions, and evaluates execution risk.

> **Safety status:** this repository is not a profitability guarantee or a certification of production readiness. Mainnet selection does not authorize signing or submission. Defaults remain fail-closed; use read-only or Shadow mode for research and validation.

## Workspace overview

- **Bot/runtime** (`apps/bot`): scanner lifecycle, RPC/WebSocket ingestion, route evaluation, operational controls and reporting.
- **Protocol adapters** (`crates/arb-*`): Meteora DLMM and DAMM v2, Raydium CPMM/CLMM, Kamino KLend flash-loan interfaces, and additional Orca Whirlpool/Pump adapter work.
- **Math and strategy** (`arb-math`, `arb-strategy`, `arb-executor`): integer arithmetic, analytical curve profiles, boundary-aware sizing, route validation, profit/cost accounting and opportunity funnel.
- **Transactions** (`arb-tx`): account preparation, instruction composition and transaction-size/compute constraints.
- **Ingestion** (`arb-ingestion`): shared account state and WebSocket subscription lifecycle. Protocol crates do not own network transports.

The intended atomic flow is: borrow loan asset -> execute route legs -> repay the flash loan -> retain positive residual, all in one transaction. Exact protocol account metas, fees, token extensions, compute and transaction limits must be validated against current on-chain state.

## Start here

1. [`AGENTS.md`](AGENTS.md) — repository-wide engineering rules.
2. [`docs/DOCUMENTATION.md`](docs/DOCUMENTATION.md) — documentation index.
3. [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) — system boundaries and crate ownership.
4. [`docs/14-multi-dex-scanner.md`](docs/14-multi-dex-scanner.md) — scanner and multi-DEX route flow.
5. [`docs/04-arbitrage-math-and-sizing.md`](docs/04-arbitrage-math-and-sizing.md) and [`docs/16-boundary-aware-sizing.md`](docs/16-boundary-aware-sizing.md) — sizing model and boundaries.
6. [`docs/FLASH_LOAN_EXECUTION.md`](docs/FLASH_LOAN_EXECUTION.md) — flash-loan execution order and fee model.
7. [`docs/audit/README.md`](docs/audit/README.md) — current audit material and known gaps.
8. [`docs/runbooks/institutional-ops.md`](docs/runbooks/institutional-ops.md) — operational runbook.

Protocol references are maintained under [`docs/knowledge/protocols`](docs/knowledge/protocols). Treat deployed program IDs, IDLs, SDK revisions and fee layouts as versioned inputs; re-verify them before relying on an adapter for execution.

## Build and validate

Use a pinned Rust toolchain and the committed lockfile. From the repository root:

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --workspace --release --locked
```

For a focused package check, add `-p <package>` to the Cargo command. A successful local build does not replace CI, Devnet simulation, protocol-state freshness checks or independent review.

## Runtime configuration and safety

Start from [`.env.example`](.env.example); never commit RPC credentials, private keys, signer files or production `.env` values. Keep `APP_MODE=shadow` or `read-only`, `ENABLE_LIVE_SUBMIT=false`, and the signer disabled during development. Mainnet submission requires every explicit authorization gate documented in [`docs/10-bot-operations.md`](docs/10-bot-operations.md) and [`docs/FLASH_LOAN_EXECUTION.md`](docs/FLASH_LOAN_EXECUTION.md).

Profitability must be computed in the loan mint's raw integer units and include both DEX legs, flash-loan fee, network/priority fees, Jito tip, token transfer fees and other supported protocol charges. Unknown or unsupported fee/state semantics must cause a safe rejection or a clearly identified fallback—not a zero-cost assumption.

## Engineering rules

- No floating-point arithmetic in financial paths.
- No `unwrap()`/`expect()` in production paths; propagate or classify errors.
- Keep RPC/WebSocket I/O outside protocol math/adapters.
- Require slot/provenance and freshness for quote inputs.
- Treat analytical sizing as a candidate generator; exact quote and final transaction simulation remain admission checks.
- Do not infer live readiness or profitability from a positive analytical estimate or a Devnet-only result.

## Contributing

Make changes on a focused branch, add regression tests for the affected protocol/math path, run formatting, Clippy and workspace tests, then open a pull request against `main`. Report measured results with the exact cluster, slot/state source, route, loan mint/amount, modeled costs and simulation/submission mode.
