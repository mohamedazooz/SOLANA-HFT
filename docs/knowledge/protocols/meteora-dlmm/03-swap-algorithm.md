# Swap algorithm

Evidence: `VERIFIED_IN_OFFICIAL_SDK` `commons/src/quote.rs` `quote_exact_in`
(lines 543-649) and `swap_exact_in_quote_at_bin` (lines 198-263).
Fee placement from `LbPair::fee_on_input` (`lb_pair.rs` lines 279-287).

The adapter calls this function. It does not reimplement the walk
(`crates/arb-meteora-dlmm/src/lib.rs` `quote_exact_in`).

## Direction

`swap_for_y = true` sells X for Y. Input mint is X, output mint is Y, and
the active bin id decreases when the bin is exhausted.

`swap_for_y = false` sells Y for X. The active bin id increases.

## Preconditions

`validate_swap_activation` (`quote.rs` lines 385-410):

1. Status must be enabled.
2. Permission and customizable-permissionless pairs must have reached
   `activation_point` in slots or unix time, matching `activation_type`.

Missing bin-array accounts, a disabled pair, or an inactive pair are errors.
The adapter turns those into `ArbError::Protocol` or `RiskRejection`.

## One exact-in swap

1. Copy the pair. Call `update_references(clock.unix_timestamp)` once.
   Time windows use seconds even when activation is slot-based, because
   `last_update_timestamp` is compared to `unix_timestamp`
   (`VERIFIED_IN_OFFICIAL_SDK`). DLMM Pro docs say the same about filter and
   decay units (`VERIFIED_IN_DOCUMENTATION` for Pro only; the classic SDK
   code is the authority for `lb_clmm`).
2. `update_references` does not write `last_update_timestamp`. One quote is
   still consistent because references update once from the incoming clock.
   Reusing the mutated copy for a second swap without a new timestamp would
   be wrong. `quote_exact_in` does not do that.
3. Resolve limit-order support and `fee_on_input`.
4. `amount_left = transfer_fee_excluded(input_mint, amount_in, epoch)`.
5. While `amount_left > 0`:
   - Resolve the next bin-array pubkey in the swap direction (`take_count = 1`
     inside the loop, so each iteration asks for the array at the current
     active id).
   - If the active id is outside that array, `shift_active_bin_if_empty_gap`
     jumps to the array's upper id (X to Y) or lower id (Y to X).
   - While the id is inside the array and input remains:
     - If the bin has output (market maker plus eligible limit orders):
       `update_volatility_accumulator()` then
       `swap_exact_in_quote_at_bin`.
     - If input remains, `advance_active_bin` by -1 or +1, rejecting ids
       outside `-443636..=443636` as insufficient liquidity.
6. `amount_out = transfer_fee_excluded(output_mint, gross_out, epoch)`.

The returned `fee` is the sum of per-bin trading fees. `protocol_fee` is the
sum of protocol shares. Both are in the fee token for that bin's collect mode.
They are not a second deduction from `amount_out`. `amount_out` is already
net of trading fee and of the output mint's transfer fee.

## Per-bin exact-in

`CollectFeeMode` (`collect_fee_mode.rs`):

| Value | Mode | Fee token |
| --- | --- | --- |
| 0 | `InputOnly` | Always the input token |
| 1 | `OnlyY` | Y. X to Y charges the fee on output. Y to X charges it on input |
| other | Invalid | `fee_on_input` returns `true` if the `u8` does not convert. The quote still charges an input fee rather than rejecting. **Gap:** a corrupt mode is not an explicit reject inside `commons`. **Adapter:** `arb-meteora-dlmm` rejects an unconvertible mode at decode (`validate_collect_fee_mode`), so the fallback is never priced. |

There is no `BothToken` variant at this pin.

### Fee on input

```text
trading_fee = ceil(amount_in * total_fee_rate / 1_000_000_000)
excluded    = amount_in - trading_fee
```

Fill `excluded` against Y (or X) inventory. If the bin cannot take all of
`excluded`, recompute the fee with `compute_fee(consumed_excluded)`, which
is the "fee on top of the amount that entered the bin" form:

```text
fee = ceil(excluded_consumed * rate / (1_000_000_000 - rate))
included_in = excluded_consumed + fee
```

Partial bins therefore do not charge a fee on input that moves to the next bin.

### Fee on output (`OnlyY` and X to Y)

The fill uses the full input (no input fee). Then:

```text
trading_fee = ceil(gross_out * rate / 1_000_000_000)
amount_out  = gross_out - trading_fee
```

If `gross_out < trading_fee`, the subtraction errors. A tiny bin plus a high
fee rate can fail the quote. That is a reject, not a zero output.

### Fill order inside a bin

1. Market-maker `amount_y` or `amount_x`.
2. If limit orders are enabled and input remains: processed limit-order
   remainder, then open limit orders, only on the matching side
   (bids for X to Y, asks for Y to X).

If the post-fee input can buy the whole layer, input is
`ceil` of the output balance at the bin price and output is the whole balance.
Otherwise output is `floor` of the conversion and input is fully consumed.

### Fee split

`split_fee` (`quote.rs` lines 140-195), floor/ceil as written:

```text
mm_fee = ceil(trading_fee * mm_amount_in / total_amount_in)
lo_fee_total = trading_fee - mm_fee
lo_participant = floor(lo_fee_total * 5000 / 10_000)   # LIMIT_ORDER_FEE_SHARE
lo_protocol = lo_fee_total - lo_participant
mm_protocol = floor(mm_fee * protocol_share / 10_000)
protocol_fee = lo_protocol + mm_protocol
```

The quote returns `protocol_fee` and the gross `trading_fee`. It does not
subtract `HOST_FEE_BPS` (2,000 bps of protocol fee). A referral host is
outside this quote.

`MAX_PROTOCOL_SHARE` is 2,500 (25%). The account field is the authority.
Docs say standard pools use 1,000 bps and launch pools 2,000
(`ILM_PROTOCOL_SHARE`). Those are product defaults
(`VERIFIED_IN_DOCUMENTATION`), not a hard-coded rate inside `get_total_fee`.

## Exact-out

`quote_exact_out` exists in `commons` (`quote.rs` line 435). The adapter's
`DexAdapter` implementation inspected exposes `quote_exact_in` only.
Do not invert an exact-in quote to synthesize exact-out. Exact-out adds the
fee before the fill when the fee is on output, drains the bin via exact-in
when the requested output exceeds the bin, and can add an output delta above
1 raw unit into `protocol_fee` (`quote.rs` lines 366-380).

## Worked synthetic bin (no pool account)

`INDEPENDENTLY_REPRODUCED`. One bin, price of id 1 at `bin_step = 25`
(`P = 18492860933893825495`), base fee only `2_500_000` (0.25% in 1e9),
fee on input, input `1_000_000` raw X, unlimited Y so the partial-bin path
is not taken.

```text
fee = ceil(1_000_000 * 2_500_000 / 1_000_000_000) = 2_500
net = 997_500
out_Y = floor(997_500 * P / 2^64) = 999_993
```

Ceiling the same output back to X returns `997_500`. The fee-on-top form for
`1_000_000` excluded at the same rate is `2_507`, gross input `1_002_507`.
The two fee formulas are not interchangeable.

Y to X with the same net input `997_500` at the same price:

```text
out_X = floor(997_500 * 2^64 / P) = 995_012
```

Class: synthetic. No live reserves were used.
