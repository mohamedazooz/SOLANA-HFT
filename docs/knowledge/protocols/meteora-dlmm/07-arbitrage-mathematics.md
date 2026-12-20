# Arbitrage mathematics

Scope: two-pool atomic routes that include at least one Meteora DLMM leg.
The executable number is `DexAdapter::quote_exact_in`. Curve-family hints
and the fee-excluded depth ladder are not prices.

Evidence for the route identity: `VERIFIED_IN_DOCUMENTATION` inside this
repo (`docs/04-arbitrage-math-and-sizing.md`, `docs/17-amm-models-and-fee-accounting.md`)
plus the DLMM quote contract in [`03-swap-algorithm.md`](03-swap-algorithm.md)
(`VERIFIED_IN_OFFICIAL_SDK`).

## Normalization

All amounts are raw atomic units of a specific mint.

| Quantity | Unit | Do not |
| --- | --- | --- |
| DLMM price | Q64.64 raw Y per raw X | Apply decimals inside the bin formula |
| DLMM fee rate | Numerator over `1e9` | Store it as a percentage float |
| Protocol share | Basis points over 10,000 | Assume 10% because the docs cite a standard pool |
| Token-2022 transfer fee | Raw units of that mint, for one epoch | Add it into `total_fee_rate` |
| Kamino flash fee | Raw units of the borrowed mint | Net it in SOL unless the loan mint is wSOL and the accounting path says so |
| Network fee, priority fee, Jito tip | Lamports | Subtract them from a non-SOL output without a valuation quote |

Human prices need `10^(decimals_Y - decimals_X)` only for display. The
optimizer must not use that display price.

Spot versus execution in the adapter (`lib.rs` lines 985-1060):

- Spot is the active bin price, or `2^128 / price` when selling Y, floored.
- Execution is `floor(amount_out * 2^64 / amount_in)` using the **net**
  `amount_out` and the **gross** requested `amount_in` (transfer fee still
  inside `amount_in`).
- Price impact in bps is the relative gap of those two Q64.64 numbers,
  rounded. It is a report field. It is not a second fee.

`ProtocolQuote.fee` is the non-protocol DLMM trading-fee remainder.
`protocol_fee` is the protocol subset. Their sum is the gross trading fee.
`amount_out` is already net of that gross fee and of the output transfer fee.
Subtracting `fee` or `protocol_fee` again double-counts.

`creator_fee` is 0 for this adapter. DLMM has no CPMM-style creator fee in
the pinned quote struct.

## One DLMM leg

Given raw input `A` of the input mint:

```text
A_pool = A - transfer_fee_in(A, epoch)          # inside commons
out    = bin_walk(A_pool)                       # net of trading fee
out_user = out - transfer_fee_out(out, epoch)   # quote.amount_out
```

The leg is unusable when the quote errors: disabled pair, activation not
reached, missing bin array, missing bitmap extension, unsupported mint
extension, fee arithmetic overflow, or bin id outside the legal range.
Do not replace a failed quote with the spot price.

Collect-fee mode changes which mint the trading fee is denominated in.
Profit accounting must use `fee_mint`. An `OnlyY` pool charges Y on an
X-to-Y swap, so the fee is in the output mint and is already absent from
`amount_out`.

## Two-pool route

Borrow raw `A` of mint X. Pool 1 swaps X to Y. Pool 2 swaps Y to X. Repay
`A` plus the Kamino fee in X. One transaction.

```text
Y1 = quote_pool1(A).amount_out
X2 = quote_pool2(Y1).amount_out
net_X = X2 - A - kamino_fee_X - valued_network_X - valued_priority_X
        - valued_tip_X - other_valued_costs_X
```

`Y1` is the input to pool 2. Do not add pool 1's fee back. Do not fee-adjust
`Y1` again.

If pool 2 is not DLMM, only pool 2's adapter defines its fee. DLMM dynamic
fees do not apply on a Raydium or DAMM leg.

Costs denominated in lamports need a coherent conversion into X. If that
conversion is missing, the route is rejected. A zero cost is valid only when
the cost is actually zero, not when the quote failed.

## Sizing

`A* = argmax net_X(A)` over a bounded candidate set that covers the full
caller loan domain.

DLMM net profit is not a smooth unimodal function:

- Output jumps when a bin is exhausted and the next price applies.
- The variable fee can increase on the next bin of the same swap when
  `active_id` moves away from `index_reference`.
- A second quote a few seconds later can decay or reset the reference when
  `elapsed` crosses `filter_period` or `decay_period`.
- Token-2022 max fee makes the transfer fee piecewise linear.

The adapter's depth boundaries (`bin_rate_and_input`, `lib.rs` lines 846-868)
are fee-excluded ceilings of input that can be absorbed at the bin price.
They are candidates for search, together with both integer neighbors and
interior interval samples at 1/4, 1/2, and 3/4 of each liquidity interval.
They are not a search ceiling. Depth utilization may shrink a reported depth
hint, but sizes above that hint are still quoted when they sit inside the
caller bounds. The admission quote is still `quote_exact_in`. A boundary that
ignores the variable fee can sit slightly past the true break-even. The exact
quote is the check. A non-positive scored net is diagnostic only.

A two-hop route whose first profile is a linear bin ladder and whose second
profile is a hyperbolic tick ladder may skip the `BigRational` composition.
`marginal_stepper` walks those adapter segments, stops at the first pair
where the fee-adjusted marginal product meets the flash-loan repayment
slope, and solves that pair in closed form:

```text
Y* = Y_tick + R * (sqrt(p_bin * p_tick / repayment_slope) - 1)
```

`p_bin` and `p_tick` are the segments' own marginal rates. DLMM fees stay in
`commons::FEE_PRECISION` (`1_000_000_000`) and CLMM fees stay in `1_000_000`.
The stepper does not merge those denominators. The square root is the
integer `isqrt(floor(numer * 2^512 / denom))`, not a 32-bit shift of a
Q64.64 price. A Jito tip kink, an incomplete ladder whose terminal marginal
is still above the repayment slope, or any overflow falls back to the
rational solver. The result is a continuous-model candidate. On-chain CLMM
rounding (input ceiling, output floor) is not claimed to equal this root.
Admission remains one `quote_exact_in`.

Exact-out is not available on the adapter. Sizing searches exact-in amounts.
Do not binary-search an inverted exact-in as if it were `quote_exact_out`.

## Same-mint identity

Both legs must agree on mint pubkeys, token program, and decimals. DLMM X/Y
order can be the reverse of the other venue. `swap_for_y` follows the pool's
mint order, not the route's "base/quote" labels.

A route that starts and ends on different mints is not an atomic X profit
even if a UI price looks higher.
