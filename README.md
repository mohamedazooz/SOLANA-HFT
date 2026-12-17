# SOLANA-HFT

**A Rust-based Solana atomic-arbitrage research and execution system.**

SOLANA-HFT evaluates cross-DEX swap routes, sizes flash-loan candidates, models protocol and network costs, and composes atomic Solana transactions. It is an engineering project with strict safety gates; it is **not** certified production trading software and does not guarantee profitable execution.

> **Default safety posture:** Shadow mode, live submission disabled, and signer disabled. Selecting Mainnet Beta only selects the RPC cluster; it does not authorize signing or submission.

## Capabilities

- **Pool and reserve adapters:** Meteora DLMM and DAMM v2, Raydium CPMM and CLMM, and Kamino kLend flash-loan reserves.
- **Off-chain scanner:** WebSocket account notifications trigger bounded route refresh work. HTTP RPC is used for on-demand account hydration and coherent same-slot quote snapshots; notifications are triggers, not quote data.
- **Quote and sizing engine:** Integer-unit quote math, depth-aware candidate sizing, explicit bin/tick boundaries, and multi-hop route evaluation.
- **Cost and risk accounting:** DEX fees, supported Token-2022 transfer effects, Kamino origination fees, base/priority network fees, and Jito tips are modeled before admission.
- **Transaction composition:** Atomic flash-borrow, swap, and repayment instruction construction, with Transaction V1 and account/compute/size constraints.
- **Operations and diagnostics:** Funnel/rejection telemetry, WebSocket subscription acknowledgement tracking, simulation tooling, and realized-settlement accounting.

Protocol support is adapter- and instruction-specific. Pool discovery or a positive optimizer quote does not prove a route is executable.

## Architecture

| Area | Responsibility |
|---|---|
| `apps/bot` | Runtime orchestration, scanner, configuration bootstrap, operations and alerts |
| `crates/arb-ingestion` | WebSocket feed lifecycle, subscriptions and account notifications |
| `crates/arb-provider` | RPC transports, endpoint selection and provider failover |
| `crates/arb-protocol-interface` | Common protocol contracts and quote interfaces |
| `crates/arb-meteora-dlmm`, `arb-damm-v2`, `arb-raydium` | Venue-specific state decoding and quote behavior |
| `crates/arb-kamino-klend` | Flash-loan reserve validation, terms and fee modeling |
| `crates/arb-strategy`, `arb-math` | Route search, analytical curves, sizing, risk and integer math |
| `crates/arb-tx`, `arb-executor` | Atomic instruction composition, transaction constraints and execution policy |
| `docs/` | Architecture, protocol research, decisions, audits and runbooks |

Protocol crates are kept independent of network I/O. Scanner scheduling, RPC hydration, quote evaluation, transaction construction, and signing/submission are separate boundaries.

## Candidate evaluation flow

1. Discover pools and active lending reserves for the selected cluster.
2. Validate account ownership, layouts, mints, token programs, vault relationships and protocol state.
3. Hydrate quote dependencies and require coherent snapshots. Multi-batch snapshots are rejected when context slots disagree.
4. Quote each hop using the pool model and current fee/token semantics.
5. Search borrow sizes around liquidity and price-curve boundaries; do not assume a smooth or unimodal profit curve.
6. Subtract the flash-loan fee and all modeled external costs in the borrowed asset's units. Unknown or unvalued costs fail closed.
7. Apply price-impact, liquidity, freshness, account, compute-unit, transaction-size and repayment constraints.
8. Simulate the complete composed transaction before any separately authorized execution stage.

A positive analytical quote is only a candidate. It is not proof of successful simulation, transaction landing, or realized net profit.

## Safety and live-execution policy

The default configuration is fail-closed:

- `AppMode::Shadow`
- `enable_live_submit = false`
- `SignerBackend::Disabled`

Live mainnet submission requires every explicit authorization gate: production/canary mode, `ENABLE_LIVE_SUBMIT=true`, an enabled signer backend, and `I_UNDERSTAND_LIVE_TRADING=1`. Configuration validation rejects incomplete combinations. Legacy live aliases do not grant execution authority.

Never commit RPC credentials, wallet keypairs, private environment files, or generated secret material. Use `.env.example` as a template and keep your local `.env` outside version control. Do not enable live submission to validate scanner or quote changes.

## Prerequisites

- Rust toolchain pinned by `rust-toolchain.toml`
- Cargo and Git
- A Solana RPC/WebSocket provider for runtime or Devnet checks

Some integration and Devnet checks require provider access and may be rate-limited. Run unit tests and offline checks first.

## Local development

```bash
git clone https://github.com/mohamedazooz/SOLANA-HFT.git
cd SOLANA-HFT
cp .env.example .env
```

Edit the local `.env` with your own development endpoints. Do not commit it.

Run baseline checks:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --workspace --locked
```

Build the bot:

```bash
cargo build --release -p bot
```

Run a one-cycle Shadow/read-only workflow with a local configuration file:

```bash
RUST_LOG=info ./target/release/bot --config config.json --once
```

On Windows, use `target\release\bot.exe` and PowerShell environment syntax. Verify the selected configuration and cluster before starting the runtime.

## CI and validation

Pull requests should pass the applicable GitHub Actions checks, including Rust formatting/build/test/Clippy, security and dependency policy, architecture boundaries, arbitrage-economics invariants, transaction compatibility, and DLMM quote tests. Devnet scanner smoke tests are separate evidence gates and must be evaluated on the exact tested commit.

The [scanner reliability checklist](docs/SCANNER_RELIABILITY_TODO.md) distinguishes implemented code from behavior proven by a fresh Devnet artifact. Route discovery, subscription acknowledgements, account notifications, exact quotes, simulations and landed transactions are separate stages and must not be conflated.

## Documentation

Start with [`docs/DOCUMENTATION.md`](docs/DOCUMENTATION.md), the documentation index.

Recommended reading order:

1. [`AGENTS.md`](AGENTS.md) — repository engineering constraints.
2. [`docs/00-project-overview-ar.md`](docs/00-project-overview-ar.md) and [`docs/01-architecture.md`](docs/01-architecture.md) — overview and architecture.
3. [`docs/02-workspace-and-crate-ownership.md`](docs/02-workspace-and-crate-ownership.md) — crate ownership and boundaries.
4. [`docs/14-multi-dex-scanner.md`](docs/14-multi-dex-scanner.md) and [`docs/SCANNER_RELIABILITY_TODO.md`](docs/SCANNER_RELIABILITY_TODO.md) — scanner operation and outstanding reliability gates.
5. [`docs/04-arbitrage-math-and-sizing.md`](docs/04-arbitrage-math-and-sizing.md), [`docs/16-boundary-aware-sizing.md`](docs/16-boundary-aware-sizing.md), and [`docs/17-amm-models-and-fee-accounting.md`](docs/17-amm-models-and-fee-accounting.md) — quote math, sizing and fee accounting.
6. [`docs/FLASH_LOAN_EXECUTION.md`](docs/FLASH_LOAN_EXECUTION.md) — Kamino terms and atomic repayment invariants.
7. [`docs/10-bot-operations.md`](docs/10-bot-operations.md), [`docs/runbooks/institutional-ops.md`](docs/runbooks/institutional-ops.md), and [`docs/runbooks/canary-mainnet.md`](docs/runbooks/canary-mainnet.md) — operating modes and release gates.

## Important limitations

- Pool discovery does not prove that every route dependency is hydrated or subscribed.
- A WebSocket subscription acknowledgement does not prove an account notification was received.
- A quote snapshot does not guarantee state validity when a transaction lands.
- Simulation does not guarantee inclusion, confirmation, or positive realized PnL.
- Token-2022 extensions, dynamic protocol fees and unsupported account layouts must fail closed unless modeled exactly.
- Historical Devnet/Mainnet measurements are not current performance guarantees.

## License and protocol references

Check the repository license and dependency-policy files before redistributing or modifying integrations. Verify deployed program IDs, IDLs, SDK revisions and instruction account requirements against authoritative protocol sources whenever an adapter changes.
