# Meteora DLMM Dynamic Fees & Fee Accounting

## 1. On-Chain Fee Model (Inherited from `commons::quote_exact_in`)
Meteora DLMM dynamically prices swap fees per traversed bin step rather than charging one static fee across the entire route:

1. **Base Fee:**
   $$\text{base\_fee\_rate} = \text{base\_factor} \times \text{bin\_step} \times 10 \times 10^{\text{base\_fee\_power\_factor}}$$
2. **Volatility & Variable Fee:**
   - Governed by `StaticParameters` and `VariableParameters` (`filter_period`, `decay_period`, `reduction_factor`, `variable_fee_control`, `max_volatility_accumulator`) and runtime `clock.unix_timestamp`:
     - Within `filter_period`: `volatility_reference` is preserved.
     - Between `filter_period` and `decay_period`: `volatility_reference` decays via `reduction_factor`.
     - Past `decay_period`: `volatility_reference` resets to `0`.
   - As each bin boundary is crossed (`active_id -> bin_id`), `volatility_accumulator` updates from `(volatility_reference + delta_id * BASIS_POINT_MAX_SCALE)` clamped to `max_volatility_accumulator`, recomputing:
     $$\text{variable\_fee\_rate} \approx \left\lceil \frac{\text{variable\_fee\_control} \times (\text{volatility\_accumulator} \times \text{bin\_step})^2}{10^{11}} \right\rceil$$
3. **Total Trading Fee Cap:**
   - `total_fee_rate = min(base_fee_rate + variable_fee_rate, MAX_FEE_RATE)` with ceiling division when deducted from input/output tokens.

## 2. Protocol Fee Split & Fee Collection Modes
- **Protocol Fee Share:** `protocol_fee` is a strict subset of `total_fee` (governed by `protocol_share` in `StaticParameters`).
- **No Double-Counting (`non_protocol_fee`):**
  In `crates/arb-meteora-dlmm/src/lib.rs`, `ProtocolQuote` records:
  - `protocol_fee`: exact protocol share returned by `commons::quote_exact_in`
  - `fee`: `total_fee.checked_sub(protocol_fee)` (LP trading fee remainder only)
  Any arithmetic where `protocol_fee > total_fee` is rejected via `ArbError::Protocol`.
- **Supported Modes & Verification (`crates/arb-meteora-dlmm/tests/fixtures.rs`):**
  Fixture and differential tests cover:
  - `CollectFeeMode::InputOnly` (fee on the input token for both directions). The pinned `commons` rev `1532e54` has no `BothToken` variant.
  - `CollectFeeMode::OnlyY`
  - Non-zero `base_fee_power_factor` scaling
  - Dynamic volatility accumulator transitions across `filter_period` / `decay_period` windows
  - Multi-bin swaps across negative and positive bins
  - Token-2022 transfer fee epoch transitions
