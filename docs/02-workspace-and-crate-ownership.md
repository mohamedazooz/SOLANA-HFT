# Cargo Workspace and Crate Ownership

```text
workspace/
├── Cargo.toml
├── Cargo.lock
├── rust-toolchain.toml
├── README.md
├── AGENTS.md
├── config/
├── crates/
│   ├── arb-types/
│   ├── arb-errors/
│   ├── arb-math/
│   ├── arb-config/
│   ├── arb-provider/
│   ├── arb-ingestion/
│   ├── arb-state/
│   ├── arb-protocol-interface/
│   ├── arb-meteora-dlmm/
│   ├── arb-quote/
│   ├── arb-routing/
│   ├── arb-optimizer/
│   ├── arb-flashloan-interface/
│   ├── arb-flashloan-kamino/
│   ├── arb-transaction/
│   ├── arb-simulation/
│   ├── arb-risk/
│   ├── arb-executor/
│   └── arb-observability/
├── apps/
│   ├── bot/
│   ├── shadow-runner/
│   └── state-inspector/
├── tests/
│   ├── fixtures/
│   ├── quote-parity/
│   ├── atomicity/
│   └── fork-replay/
├── benches/
├── fuzz/
└── docs/
```

## Ownership
- `arb-types`: shared IDs, amounts, mints, slots, provenance. No protocol math.
- `arb-errors`: typed errors/rejection reasons.
- `arb-math`: checked integer math, fixed point, rounding, fee primitives.
- `arb-config`: parse and validate configuration.
- `arb-provider`: provider health/failover abstraction.
- `arb-ingestion`: Yellowstone/WebSocket subscriptions, normalization, ordering.
- `arb-state`: account store, freshness, fork guard, coherent snapshots.
- `arb-protocol-interface`: common pool/quote/instruction contracts.
- `arb-meteora-dlmm`: Meteora accounts, PDAs, bin arrays, bitmap, fee state, quotes, swap instructions.
- `arb-quote`: orchestration only; no DEX-specific formulas.
- `arb-routing`: two-pool cycle discovery and route graph.
- `arb-optimizer`: legal input sizing and cost objective; no instruction building.
- `arb-flashloan-interface`: provider-neutral loan terms and sequence contract.
- `arb-flashloan-kamino`: Kamino reserve decode, fee, borrow/repay instructions.
- `arb-transaction`: instruction order, v0 message, ALT, size and CU validation.
- `arb-simulation`: simulation and report; never submits.
- `arb-risk`: limits, approval gates and kill switch.
- `arb-executor`: approved submission and confirmation reconciliation.
- `apps/bot`: the only binary. Owns RPC transports, process lifecycle and the config-driven engine loop; contains no protocol math and no risk policy.
- `arb-observability`: metrics and structured tracing.

Create crates incrementally by phase; do not scaffold every future crate in the first commit.
