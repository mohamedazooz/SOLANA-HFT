# Cargo Workspace and Crate Ownership

> **Status (2026-12-08):** several names below are **not** `[workspace].members`. The member list and the rules for adapters are [`architecture/CRATE_AND_MODULE_LAYOUT.md`](architecture/CRATE_AND_MODULE_LAYOUT.md). Do not scaffold `arb-quote`, `arb-routing`, `arb-optimizer`, `arb-simulation`, `arb-risk`, or `arb-observability` from this page.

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
- arb-tx: instruction order, Solana Transaction v1 (SIMD-0385), 4,096-byte
  envelope validation, inline-account cap, transaction-config resource limits,
  signing and base64 wire serialization. v1 does not use Address Lookup Tables.
- arb-executor: approved submission and confirmation reconciliation.
- apps/bot: the only binary. Owns process lifecycle and the config-driven
  engine loop; HTTP is used for snapshots/recovery and transaction operations,
  while ingestion owns the WebSocket connection.

Create crates incrementally by phase; do not scaffold every future crate in the first commit.
