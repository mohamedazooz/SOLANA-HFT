# Mathematical Validation Report

Authoritative profit model (2-hop, `ArbPlan` — crates/arb-strategy/src/lib.rs:84):

```
final_X      = leg_b.amount_out                      (raw loan-mint units)
repayment    = total_repayment = principal + origination fee
gross_raw    = final_X - repayment                   (i128, checked)
net_raw      = gross_raw - cost_lamports             (network + priority + tip)
```

Multi-hop: `MultiHopArbPlan` (crates/arb-strategy/src/graph.rs:257) composes
hops sequentially — each hop's net `amount_out` (after protocol-native and
Token-2022 transfer fees) feeds the next hop's input; the final output must
cover `total_repayment` plus external costs
(`required_final_leg_output`, crates/arb-strategy/src/tx_limits.rs).

## Fee ledger accounting (single-authority rule)

`FeeLedger` (crates/arb-types/src/lib.rs) entries carry
`FeeComponent × raw × mint`. Invariants, each covered by tests:

1. Swap fees and Token-2022 transfer fees are already reflected in each
   quote's net `amount_out`; the ledger records them **informationally** and
   must never be subtracted from `net_profit_raw` again (lib.rs:100 comment +
   `reprice_external_costs` rebuilds external entries so repeated repricing
   cannot double-count).
2. Lamport-denominated entries (`NetworkFeeLamports`,
   `PriorityFeeLamports`, `JitoTipLamports`) sum via
   `FeeLedger::total_lamports()`; this sum is exactly `cost_lamports`.
3. Caps are literal: `priority_fee > max_priority_fee_lamports` and
   `tip > max_tip_lamports` reject; `0` means zero, never "disabled"
   (crates/arb-strategy/src/risk.rs:575–589).
4. The admission gate recomputes priority/tip from the ledger itself and never
   trusts caller-supplied totals.

## Gate ordering (all checked integer math, i128/u128, no floats)

`RiskGate::admit_with_staleness_limit` (risk.rs:312):
kill switch → snapshot coherence (slot skew) → per-account staleness →
pool/mint allowlists + duplicate-pool rejection → notional cap →
bin-array bound → priority cap → tip cap → `net_profit_raw >= min_net_profit_raw`
→ `gross_profit_raw >= 0`.

`RiskGate::admit_multi_hop` (risk.rs:556) applies the same ladder to
multi-hop plans **before** transaction composition, on the full-cost
(dynamic priority + dynamic tip repriced) plan.

## Worked test evidence

| Property | Test |
|---|---|
| Positive full-cost plan admits | `multi_hop_gate_admits_positive_plan_with_full_dynamic_costs` |
| Net below threshold rejects pre-composition | `multi_hop_gate_rejects_net_below_threshold_before_composition` |
| Priority/tip over cap rejects | `multi_hop_gate_rejects_priority_fee_and_tip_over_caps` |
| Measured CU above limit rejects (fail closed) | `compute_unit_overrun_is_rejected_fail_closed` (arb-executor) |
| Final-swap floor covers repayment + min net | `final_swap_floor_covers_repayment_costs_and_minimum_net_profit` |
| Inconsistent profit ledger rejects | `final_swap_floor_rejects_inconsistent_profit_ledger` |
| Negative threshold / overflow reject | `final_swap_floor_checks_negative_threshold_and_overflow` |
| Capability binds plan/snapshot/ledger | `admitted_execution_binds_plan_snapshot_and_ledger` |
| Tampered message hash rejects | `admitted_execution_rejects_tampered_message` |
| Fee-ledger lamport total | `FeeLedger` unit tests (arb-types, total_lamports = 5_000 fixture) |

## DEX quote parity status

- Meteora DLMM / Raydium / Kamino protocol crates use checked integer
  arithmetic with explicit rounding; bin/tick traversal covered by
  protocol-crate fixtures. Cross-checked against transaction simulation in the
  executor path (simulation report CU + success required before signing).
- **NOT VERIFIED**: side-by-side parity against official SDK outputs for every
  supported DEX on live mainnet state was not executed in this environment
  (no funded RPC budget for exhaustive fixture capture); parity claims remain
  limited to deterministic fixtures + simulation agreement.
