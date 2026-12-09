# Dynamic fees

Evidence: `VERIFIED_IN_OFFICIAL_SDK` `LbPair` fee methods in
`commons/src/extensions/lb_pair.rs`.
`VERIFIED_IN_DOCUMENTATION` units and the same algebraic form on
`docs.meteora.ag/core-products/dlmm/formulas`.
`INDEPENDENTLY_REPRODUCED` numbers in
[`06-numerical-validation.md`](06-numerical-validation.md).

DLMM Pro's dynamic fee (sqrt-price ticks, surcharge capped as a fraction of
base fee in the Pro guide) is not this formula.

## Units

| Name | Value | Meaning |
| --- | --- | --- |
| `FEE_PRECISION` | `1_000_000_000` | Fee rate denominator. `10_000_000` = 1% |
| `MAX_FEE_RATE` | `100_000_000` | 10% cap on base + variable |
| `MIN_BASE_FEE` | `100_000` | 0.01% constant in the SDK. Not enforced inside `get_base_fee` |
| `MAX_BASE_FEE` | `100_000_000` | 10% constant. Not enforced inside `get_base_fee` |
| Protocol share | basis points | Denominator 10,000. Max constant 2,500 |

`get_total_fee` does apply `min(base + variable, MAX_FEE_RATE)`.

## Base fee

`get_base_fee` lines 136-144. All integers. Overflow returns an error.

```text
base_fee_rate = base_factor * bin_step * 10 * 10^base_fee_power_factor
```

| Variable | Type | Unit |
| --- | --- | --- |
| `base_factor` | `u16` | Pool static parameter |
| `bin_step` | `u16` | Basis points |
| `base_fee_power_factor` | `u8` | Extra powers of ten |

Worked example, synthetic: `base_factor = 10_000`, `bin_step = 25`,
`power = 0` gives `2_500_000` (0.25%). `power = 1` gives `25_000_000` (2.5%).

## Volatility reference

`update_references` lines 77-107. Called once per exact-in quote, before the
bin walk. `elapsed = unix_timestamp - last_update_timestamp` (checked `i64`).

| Elapsed seconds | Effect |
| --- | --- |
| `< filter_period` | Keep `volatility_reference` and `index_reference` |
| `>= filter_period` and `< decay_period` | `index_reference = active_id`. `volatility_reference = floor(volatility_accumulator * reduction_factor / 10_000)` |
| `>= decay_period` | `index_reference = active_id`. `volatility_reference = 0` |

`filter_period` and `decay_period` are second counts on the static
parameters. `reduction_factor` is basis points.

Synthetic: accumulator `200_000`, reduction `5_000` (50%), reference becomes
`100_000`.

A negative elapsed (clock behind `last_update_timestamp`) fails the checked
subtraction. The quote must reject. Do not clamp elapsed to zero.

## Volatility accumulator

`update_volatility_accumulator` lines 109-134. Called when a bin with output
is about to fill, after any prior `advance_active_bin` in this swap.

```text
delta_id = abs(index_reference - active_id)     # as u64
volatility_accumulator = min(
    volatility_reference + delta_id * 10_000,
    max_volatility_accumulator
)
```

The bin that is trading pays the fee for the distance already traveled,
including bins crossed earlier in the same swap. The first bin pays the
distance from the (possibly just refreshed) reference to the starting
active id. Crossing into the next bin increases `delta_id` before that next
bin's fee is computed.

This matches the documentation sentence that a quiet reference does not
charge for movement that has not happened yet, and it disagrees with any
reading that says a multi-bin swap uses one fee rate for every bin.

## Variable fee

`compute_variable_fee` lines 150-176.

```text
if variable_fee_control == 0:
    variable_fee_rate = 0
else:
    square = (volatility_accumulator * bin_step)^2
    variable_fee_rate = ceil(variable_fee_control * square / 100_000_000_000)
```

The implementation of ceil is `(product + 99_999_999_999) / 100_000_000_000`.
An exact multiple stays exact. `volatility_accumulator` is `u32` widened to
`u128` before the multiply. Overflow is an error.

Synthetic: accumulator `10_000`, `bin_step = 25`, control `40_000`:

```text
(10_000 * 25)^2 = 62_500_000_000
40_000 * 62_500_000_000 = 2_500_000_000_000_000
ceil(/ 1e11) = 25_000
```

`25_000 / 1e9 = 0.0025%`. Control `0` yields `0` even if the accumulator is
non-zero.

## Total fee and the two amount formulas

```text
total_fee_rate = min(base_fee_rate + variable_fee_rate, 100_000_000)
```

Included amount (`compute_fee_from_amount`, lines 235-249), ceil:

```text
fee = ceil(amount_with_fee * total_fee_rate / 1_000_000_000)
```

Excluded amount (`compute_fee`, lines 187-205), ceil:

```text
fee = ceil(amount * total_fee_rate / (1_000_000_000 - total_fee_rate))
```

If `total_fee_rate >= FEE_PRECISION` the denominator underflows and the quote
errors. `MAX_FEE_RATE` is 10%, so a capped rate does not hit that case.
A corrupt static parameter that bypasses the cap still fails closed inside
`compute_fee` only when the rate is at least 1e9. Rates between the 10% cap
and 1e9 are still capped by `get_total_fee`.

## What the adapter stores

`commons` returns gross trading fee and the protocol subset.
`non_protocol_fee` (`lib.rs` lines 838-844) stores
`fee = total_fee - protocol_fee` and rejects `protocol_fee > total_fee`.
`ProtocolQuote.fee` is the non-protocol share only. Do not subtract `fee`
again from `amount_out`.
