# Bin price and liquidity

## Price

**Evidence:** `VERIFIED_IN_OFFICIAL_SDK` `get_price_from_id`
(`commons/src/math/price_math.rs` lines 3-12) and `pow`
(`commons/src/math/u64x64_math.rs` lines 5-17 and 19-183).
`VERIFIED_IN_DOCUMENTATION` conceptual form on
`docs.meteora.ag/core-products/dlmm/formulas`.
`INDEPENDENTLY_REPRODUCED` integers below. Not `VERIFIED_ON_CHAIN`.

### Variables

| Symbol | Type | Unit |
| --- | --- | --- |
| `bin_id` | `i32` | Bin index. `0` is price 1.0 in raw Y per raw X |
| `bin_step` | `u16` | Basis points. 10,000 bps = 100%. Max constant `MAX_BIN_STEP = 400` |
| `SCALE_OFFSET` | 64 | Q64.64 fractional bits |
| `ONE` | `1 << 64` | `18446744073709551616` |
| `BASIS_POINT_MAX` | 10,000 | |

### Formula

Conceptual (`VERIFIED_IN_DOCUMENTATION`):

```text
P_i = (1 + bin_step / 10_000) ^ i
```

Integer form (`VERIFIED_IN_OFFICIAL_SDK`):

```text
bps  = (bin_step << 64) / 10_000          truncating division
base = ONE + bps
P    = pow(base, bin_id)                  Q64.64
```

`pow` is a 19-bit square-and-multiply. Each multiply keeps the high product
by `>> 64` (truncation). If `base >= ONE` (every positive bin step), `pow`
first replaces the base with `u128::MAX / base` and flips the invert flag,
so a positive id is computed through that reciprocal and flipped back.
A negative id inverts once more with `u128::MAX / result`.

### Rounding, overflow, decimals

- Division by 10,000 truncates. For `bin_step = 25`, `(25 << 64) / 10_000`
  equals the integer for `0.0025 * 2^64` with no remainder
  (`INDEPENDENTLY_REPRODUCED`: price of bin 1 equals `(10025 * 2^64) / 10_000`).
- For other steps the bps term can truncate, and every square-and-multiply
  step truncates. `P(i) * P(-i)` is not exactly `2^128`.
- Exponent `0` returns `ONE` even if the base would overflow.
- `|exp| >= 0x80000` (1,048,576) returns `None`. Bin ids outside
  `-443636..=443636` are rejected when the active bin advances.
- Price is raw token Y per raw token X. It does not divide by mint decimals.
  A 9-decimal and a 6-decimal mint still use raw atomic units. Human price
  needs a separate decimal adjustment that the swap math does not apply.
- Token X/Y order is the pool's mint order, not a symbol convention.

### Worked example (synthetic)

`bin_step = 25`, no pool account.

| bin id | Q64.64 price |
| --- | --- |
| 0 | `18446744073709551616` (`ONE`) |
| 1 | `18492860933893825495` |
| -1 | `18400742218164141262` |

Delta versus the truncated `1.0025 * 2^64` at bin 1 is 0 for this step.
Class: `INDEPENDENTLY_REPRODUCED`.

Stored bin price: `Bin::get_or_store_bin_price` returns `bin.price` if it is
already non-zero, otherwise computes `get_price_from_id`. A quote must not
recompute a non-zero stored price. A zero price is missing state and is
filled from the id. The adapter's depth walk skips bins with `price == 0`
or zero output.

## Liquidity

Two different quantities share the word "liquidity".

### Swap inventory (what a quote consumes)

`VERIFIED_IN_OFFICIAL_SDK` `Bin::get_max_amount_out` (`bin.rs` lines 61-67):

- `swap_for_y` (X in, Y out): capacity is `amount_y`
- otherwise: capacity is `amount_x`

Output at a fixed price (`get_amount_out`, lines 90-101), `Rounding::Down`
on the exact-in path:

| Direction | Operation | Rounding in exact-in |
| --- | --- | --- |
| X to Y | `(price * amount_in_after_fee) / 2^64` | Floor |
| Y to X | `(amount_in_after_fee << 64) / price` | Floor |

Exact-out input uses `Rounding::Up` (`get_amount_in`).

`mul_div` (`u128x128_math.rs`) multiplies in `U256` then divides.
`Rounding::Up` is `div_ceil`. `Rounding::Down` is truncating division.
A zero denominator returns `None` (reject).

This is constant **price**, not constant product. Inside one bin the price
does not move. The bin is exhausted when the output balance is consumed.

### Share value (LP accounting, not the swap output)

`VERIFIED_IN_DOCUMENTATION` formulas page:

```text
L = P * x + y
```

Withdrawal of shares (`VERIFIED_IN_OFFICIAL_SDK` `calculate_out_amount`,
`bin.rs` lines 103-117) is pro-rata and floors both sides:

```text
out_x = floor(liquidity_share * amount_x / liquidity_supply)
out_y = floor(liquidity_share * amount_y / liquidity_supply)
```

Composition fee on deposits is described on the formulas page
(`VERIFIED_IN_DOCUMENTATION` only). No `composition_fee` symbol exists under
`commons/src` at this pin. Arbitrage quotes do not charge it. Do not invent
a composition fee on the swap path.

Limit-order inventory, when the pool supports it, adds
`open_order_amount` and `processed_order_remaining_amount` on the matching
side after market-maker inventory (`quote.rs` `get_exact_in_fill_amount_result`).
`is_support_limit_order` is true for `FunctionType::LimitOrder`, false for
`LiquidityMining`, and otherwise true only when every reward mint is the
default pubkey (`lb_pair.rs` lines 264-277).
