# Cargo Workspace and Crate Ownership

## Ownership
- arb-types: shared IDs, amounts, mints, slots, provenance. No protocol math.
- arb-errors: typed errors/rejection reasons.
- arb-math: checked integer math, fixed point, rounding, fee primitives.
- arb-config: parse and validate configuration.
- arb-provider: HTTP provider health/failover abstraction.
- arb-ingestion: Solana WebSocket PubSub subscriptions, normalization,
  bounded delivery and reconnect events.
- arb-state: account store, live-feed freshness, uncertainty and coherent
  snapshots.
- arb-protocol-interface: common pool/quote/instruction contracts.
- arb-meteora-dlmm: Meteora accounts, PDAs, bin arrays, bitmap, fee state,
  quotes and swap instructions.
- arb-quote: orchestration only; no DEX-specific formulas.
- arb-routing: two-pool cycle discovery and route graph.
- arb-optimizer: legal input sizing and cost objective; no instruction building.
- arb-flashloan-interface: provider-neutral loan terms and sequence contract.
- arb-flashloan-kamino: Kamino reserve decode, fee, borrow/repay instructions.
- arb-tx: instruction order, Solana Transaction v1 (SIMD-0385), 4,096-byte
  envelope validation, inline-account cap, transaction-config resource limits,
  signing and base64 wire serialization. v1 does not use Address Lookup Tables.
- arb-simulation: simulation and report; never submits.
- arb-risk: limits, approval gates and kill switch.
- arb-executor: approved submission and confirmation reconciliation.
- apps/bot: the only binary. Owns process lifecycle and the config-driven
  engine loop; HTTP is used for snapshots/recovery and transaction operations,
  while ingestion owns the WebSocket connection.
- arb-observability: metrics and structured tracing.

Create crates incrementally by phase; do not scaffold every future crate in the first commit.
