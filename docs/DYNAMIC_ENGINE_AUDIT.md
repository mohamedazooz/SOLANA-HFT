# Dynamic Engine Audit

Status of the dynamic quantitative engine (sizing, quotes, borrowing,
multi-hop, dynamic fees). Evidence = source + test names; unverifiable items
are marked NOT VERIFIED.

## 1. Dynamic trade sizing — VERIFIED (fixture-level)

`Engine::run_once` performs a bounded sizing search over executable
liquidity per opportunity (`evaluate_loop_opportunity` → `PreparedLoop`
sizing report, crates/arb-executor/src/engine.rs:397). The optimizer does not
assume monotonicity in borrow size; `shadow_cycle_stays_simulation_only`
asserts `report.loan_amount >= 2` from the sizing search, and the sizing
report carries per-size net profit.

- Selection maximizes expected net after all costs; sizes outside risk limits
  are rejected by the gate (notional cap, bin-array bound).
- **NOT VERIFIED against live DLMM bin data**: sizing behavior on real
  multi-bin liquidity distributions requires live mainnet snapshots; the
  fixture exercises the search, not real bin distributions.

## 2. DEX quote mechanics — PARTIAL

- Protocol crates (arb-meteora-dlmm, arb-raydium, arb-damm-v2,
  arb-kamino-klend) own no HTTP/WS clients (AGENTS.md rule) and compute
  checked-integer quotes from decoded account state; bin/tick traversal is
  data-driven (traversed_aux_accounts grow with bins actually crossed).
- Reject-on-incomplete-data: quotes require all traversed bin arrays / tick
  arrays present in the snapshot; missing accounts reject with
  `RiskRejection::MissingAccount` (tested via `build_view` missing-account
  test, engine.rs).
- **NOT VERIFIED**: numeric parity against official SDKs on live mainnet
  state (no funded RPC budget); parity is fixture + simulation-based only.
- **NOT VERIFIED**: Token-2022 transfer-fee corner cases beyond the
  input/output transfer-fee fields exercised by protocol-crate fixtures.

## 3. Multi-hop composition — VERIFIED (fixture-level)

- Sequential per-hop composition with per-hop fees applied exactly once
  (`compose_multi_hop_flash_arb`; hop outputs feed next hop inputs).
- Route taxonomy distinguishes `same-dex-two-pool` vs `cross-dex-two-pool`
  (apps/bot/src/scanner/scan_multi/candidates.rs) and is reported in
  evaluation JSON.
- Live hop count is bounded by `MAX_LIVE_ROUTE_HOPS` derived from transaction
  constraints (engine.rs:782 rejects outside 2..=MAX).
- Pre-composition profitability gate: `admit_multi_hop` runs on the full-cost
  (dynamic priority + dynamic tip repriced) plan before composition
  (engine.rs:877 → 895); see MATHEMATICAL_VALIDATION.md for the ordering.

## 4. Kamino borrowing/repayment — VERIFIED (fixture-level)

- `total_repayment = principal + origination fee` is the field the gate and
  `required_final_leg_output` enforce; repayment instruction covers the full
  required amount (composed from `flash_terms.repay_amount`).
- Test: `final_swap_floor_covers_repayment_costs_and_minimum_net_profit`
  proves the final leg must output repayment + external costs + min net.
- **NOT VERIFIED**: live Kamino reserve state (accrued interest beyond
  origination fee) — the adapter models origination fee; variable borrow
  interest accrual on Solana Kamino flash loans is not applicable (flash
  loans charge origination fee, no interest), but this was not re-verified
  against the current Kamino program this session.

## 5. Dynamic priority fee / tip / CU — VERIFIED (fixture-level)

- `resolve_priority_fee_lamports` (engine.rs:364) and `dynamic_tip_lamports`
  (crates/arb-strategy/src/evaluation.rs:124) price per cycle; tip is floored
  at `MIN_BUNDLE_TIP_LAMPORTS` and the plan is re-evaluated with the tip
  before the gate (`dynamic_tip_repricing…` test, arb-executor).
- CU budget: `seal_for_execution` (engine.rs:584) implements
  Fixed/Measured modes with `cu_safety_margin_bps` + `cu_fixed_overhead`;
  measured CU over the limit is rejected fail-closed
  (`compute_unit_overrun_is_rejected_fail_closed`).
- V1 embeds an absolute lamport total, not a price×CU formula. In
  `Fixed` mode the quoted total is priced before composition.
- In `Measured` mode a provisional zero-priority-fee plan is used only to
  reach bounded simulation; it is not executable eligibility. After the
  measured CU limit is known, the engine computes the final absolute fee from
  the retained route-scoped samples (or the configured price fallback), then
  re-prices the ledger and re-checks the net-profit floor and RiskGate. If the
  fee changed, the transaction is rebuilt with updated closing min-out floors
  and the exact final message is simulated again before `Executor::execute`
  can sign or submit. The executor performs its own final admission.

## 6. Economic profit single authority — VERIFIED

One profit calculator (`ArbPlan` construction + `reprice_external_costs`);
the fee ledger is informational for swap-side fees (already in `amount_out`)
and authoritative for lamport costs; the gate recomputes lamport totals from
the ledger itself. Duplicate accounting is prevented by ledger rebuild on
repricing (lib.rs:112 comment in arb-strategy/src/lib.rs) — covered by the
repricing tests in arb-executor.


## Analytical principal sizing (December 2026)

The production amount-selection path now avoids candidate-amount probing. Each adapter provides fee-adjusted, contiguous analytical curve segments. The route composes their M?bius transforms and solves the marginal-net-profit condition on each analytically derived interval. Kamino minimum/proportional origination fees and Jito minimum/proportional/capped profit-share branches are modeled; fixed transaction costs are included but do not change the derivative while constant.

Raydium CPMM and eligible DAMM v2 pools have a full rational curve. Raydium CLMM currently exposes only its active tick; Meteora DLMM exposes only hydrated fixed-fee bins (without limit-order depth). These partial profiles are accepted only if the derivative turns before their known edge; otherwise the route is rejected. Variable fee and Token-2022 transfer-fee cases do not receive a guessed curve. See docs/12-analytical-dynamic-loan-sizing.md.

The actual selected amount is quoted once and remains subject to exact fee-ledger, risk, measured-CU, final-priority-fee and simulation gates. Because CU can vary as ticks/bins are crossed, final measured execution costs can still reject the analytical optimum; the engine deliberately does not try alternative principals.
