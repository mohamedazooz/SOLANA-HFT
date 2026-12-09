# Numerical validation

Date: 2026-12-08. No RPC endpoint was called. No mainnet or devnet account
was decoded. Every vector below is **synthetic**: constants and the integer
rules from the pinned SDK, evaluated in Python with the same truncating
division and the same `pow` square-and-multiply as
`commons/src/math/u64x64_math.rs`.

Class: `INDEPENDENTLY_REPRODUCED`. Not `VERIFIED_ON_CHAIN`. Not a historical
pool state. A future pass can add a live vector only by saving real account
bytes, the slot, and the clock, then calling `quote_exact_in`.

Script used once: a temporary Python file outside the repo
(`dlmm_math_check.py`). It is not a project test. The numbers below are the
observed printout.

## Price

`ONE = 18446744073709551616`. `bin_step = 25`.

| bin id | Result |
| --- | --- |
| 0 | `18446744073709551616` (equals `ONE`) |
| 1 | `18492860933893825495` |
| -1 | `18400742218164141262` |

Bin 1 matched `(10025 * ONE) // 10000` with delta 0. That equality is
specific to a step that divides `2^64`. Do not assume it for every
`bin_step`.

## Fees

| Case | Inputs | Result |
| --- | --- | --- |
| Base fee | factor `10_000`, step `25`, power `0` | `2_500_000` |
| Base fee | same, power `1` | `25_000_000` |
| Variable fee | vfa `10_000`, step `25`, control `40_000` | `25_000` |
| Variable fee | control `0` | `0` |
| Total | base `2_500_000` + variable `25_000` | `2_525_000` (under the 10% cap) |
| Fee from included amount | amount `1_000_000`, rate `2_500_000` | fee `2_500`, net `997_500` |
| Fee on top of excluded amount | amount `1_000_000`, rate `2_500_000` | fee `2_507`, gross `1_002_507` |
| Protocol split | trading fee `2_500`, share `1_000` bps | protocol `250`, LP remainder `2_250` |
| Decay | accumulator `200_000`, reduction `5_000` | reference `100_000` |

The 10% cap was checked with an oversized synthetic sum
(`base_factor = 5_000`, `bin_step = 400`, power `1`, plus a large variable
term). `min(sum, 100_000_000)` returned `100_000_000`. That checks the cap
arithmetic, not that a real pool can store those parameters.

## Swap conversion at the bin-1 price

Fee-on-input, base rate only, input `1_000_000`, full fill inside the bin:

| Quantity | Value |
| --- | --- |
| Net X | `997_500` |
| Out Y | `999_993` |
| Ceil of that Y back to X | `997_500` |
| Out X if `997_500` Y is sold at the same price | `995_012` |

Y to X and X to Y are not inverses of each other at the same raw input,
because the price is applied in opposite directions and both outputs floor.

## Bin array index

| bin id | index |
| --- | --- |
| 0, 69 | 0 |
| 70 | 1 |
| -1, -70 | -1 |
| -71 | -2 |

## Not validated (Python / synthetic pass)

- Multi-bin exact-in with variable-fee updates between bins is **not** in this
  Python script. It **is** covered offline in
  `crates/arb-meteora-dlmm/tests/fixtures.rs`
  (`adapter_quote_matches_independent_sdk_math_with_fees_across_bins`,
  `volatility_accumulator_raises_fee_monotonically_and_matches_sdk_formula`).
  Evidence (2026-12-08): `cargo test -p arb-meteora-dlmm --` those three names
  plus `golden_quote_matches_pinned_commons_without_host_or_composition_deduction`
  — 3 passed.
- Limit-order fee split on a mixed fill.
- Token-2022 `calculate_fee` against a crafted mint TLV (the forward fee is
  SPL's function; the inverse helper was read but not executed).
- Bitmap extension walks.
- Equality of `commons::quote_exact_in` and the deployed program.
