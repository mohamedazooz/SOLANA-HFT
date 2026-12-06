# QUANT_MATH_AUDIT

All execution-critical math is checked integer / fixed-point. No `f32`/`f64`
appears in any quote, repayment, fee, sizing, or profit decision. `f64` is used
only inside `#[cfg(test)]` fixtures and assertions.

## Core primitives (`arb-math/src/lib.rs`)
- 128×128→256 product `mul_u128_to_256`; bit-exact restoring `div_256_by_128`
  with 129-bit carry handling (regression-tested for divisors > 2^127).
- `mul_div_floor` / `mul_div_ceil` (256-bit intermediate).
- `isqrt_u128` / `isqrt_u256` exact floor sqrt (binary search, proptested).
- KLend U68F60: `round_sf60` ties-away-from-zero (matches `fixed::round`),
  `kamino_flash_loan_fee` = `max(1, round(amount·fee_sf/2^60))`, `BorrowTooSmall`
  when `fee ≥ amount`, disabled sentinel `u64::MAX` rejected.

## AMM (constant product)
`out = floor(net_in · reserve_out / (reserve_in + net_in))`, fee `ceil` on input
once; protocol/creator splits `floor`. Token-2022 in/out fees subtracted before/
after the curve. (Raydium CPMM `cpmm.rs`; DAMM v2 compounding `swap_math.rs`.)

## Concentrated liquidity (Raydium CLMM / Orca-style)
Per-step `compute_swap_step` over U256; `√P` Q64.64; dynamic fee variable part
`ceil` to 1e9; tick-array bitmap + extension walk; output `floor`, input fee
`ceil`. Never `price·input`. (`arb-raydium/src/clmm_math/*`.)

## DLMM (Meteora)
Bin ladder via pinned `commons::quote_exact_in` → parity by construction.
`non_protocol_fee = gross − protocol` with underflow guard; fee-on-input vs
output from `LbPair::fee_on_input`. (`arb-meteora-dlmm/src/lib.rs`.)

## DAMM v2 concentrated
`√P' = ceil(√P·L/(L+Δa·√P))`, `Δb = floor(L·(√P−√P')/2^128)` (A→B) and the
inverse for B→A; price-range violation ⇒ typed error. (`swap_math.rs`.)

## Fees & Token-2022
`token2022_transfer_fee_ceil(amount,bps,max) = min(ceil(amount·bps/1e4), max)`
(`costs.rs`), differentially tested against on-chain ceiling semantics.

## Dynamic sizing (`arb-strategy/src/optimizer.rs`)
`A* = argmax_A net_X(A)`; non-unimodal-safe bounded search: geometric doubling
ladder + linear grid + shrinking-step local refine, seeded by analytic
(closed-form single-bin / linearized equalization, Q64.64) and discrete
bin/tick boundary candidates. Depth caps only for finite discrete mechanisms;
CPMM reserve is never treated as a hard cap. Adaptive budget clamped `[64,512]`.
Every candidate re-quoted with exact integer `evaluate_loop`.

## Profit / repayment
Repayment = principal (Kamino origination fee to fee vault). Net profit computed
from final executable balance after repayment via double-entry zero-sum ledger
(`costs.rs`), reconciled exactly against composed transaction cost in `arb-tx`.

## Differential / parity evidence
- Raydium CPMM/CLMM: official program test vectors in `cpmm.rs`/`clmm.rs` tests.
- DLMM: `commons` quote parity + `apps/bot/scripts/compare_raydium_sdk_quotes.py`,
  `raydium_sdk_v2_quote.cjs`, `examples/raydium_sdk_parity.rs`.
- Kamino fee: `arb-math/tests/fixed_semantics.rs` cross-checks the real `fixed` crate.
- Oracle: `u256_oracle.rs`, proptest regressions under `arb-math/proptest-regressions/`.