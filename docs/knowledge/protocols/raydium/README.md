# Raydium CPMM and CLMM

Protocol index for the adapters in `crates/arb-raydium`. This file does not
reimplement the curve. It tells an agent which source wins, which pages to
read, and which products this crate does not quote.

## Authority order

1. Pinned program source, named in `crates/arb-raydium/src/lib.rs`:
   `raydium-cp-swap` at `3d69122790e97cd6aff24e8ba95940793773f58c` and
   `raydium-clmm` at `6d7a0f82d2f293c553c69aaf943377367c6c4cc6`.
2. The 2026-12-15 docs mirror, when this repository is checked out beside
   `solana-info`: `../solana-info/knowledge/raydium`.
3. The same pages on `https://docs.raydium.io` if the mirror is not present.

Where a docs page and the pinned program disagree, the program wins. Do not
copy a table rate into the adapter. CPMM and CLMM already read `AmmConfig`
and pool state from the snapshot.

## Code map

| Question | Code | Docs page |
| --- | --- | --- |
| CPMM curve, creator fee, protocol and fund split | `crates/arb-raydium/src/cpmm.rs` `cpmm_swap_base_input` | `products/cpmm/math`, `products/cpmm/fees` |
| CPMM swap instruction | `RaydiumCpmmAdapter::build_swap_instruction` | `products/cpmm/instructions` |
| CLMM walk and dynamic fee | `crates/arb-raydium/src/clmm_math/swap.rs` | `products/clmm/math`, `products/clmm/fees` |
| CLMM `fee_on` | `ClmmPoolState::is_fee_on_input` | `products/clmm/fees` |
| CLMM `swap_v2` instruction | `RaydiumClmmAdapter::build_swap_instruction` | `products/clmm/instructions` |
| Token-2022 transfer fee | `transfer_fee` and `transfer_fee_schedule` in `lib.rs` | `products/algorithms/token-2022-transfer-fees` |
| Program ids | `CPMM_PROGRAM_ID`, `CLMM_PROGRAM_ID` | `reference/program-addresses` |

`ProtocolQuote::amount_out` stays the net amount the wallet receives. Current
CPMM and CLMM builders write `min_amount_out` through as the net receipt the
user must keep after the output transfer fee (`cpmm.rs` swap data and CLMM
`swap_v2` data). They do not lift that floor to a gross pool-out amount.
`min_gross_out_covering_net` is not in this crate.

## Conflicts recorded, not copied into code

- Dynamic-fee time bounds. `products/clmm/fees` uses `>=` for both
  `filter_period` and `decay_period`. `products/clmm/math` uses `>`. The
  pinned program and `dynamic_fee_reference_obeys_filter_decay_and_reset_windows`
  use strict `<` for the hold window. Do not edit those thresholds to match
  one page.
- Token-2022 rounding. The transfer-fee page shows
  `floor(amount * bps / 10_000)`. `transfer_fee` calls
  `spl-token-2022` `calculate_fee`, which is the ceiling the Raydium programs
  use. Do not switch the adapter to the page's floor.
- Published fee tables disagree with each other. One page lists a CPMM
  creator rate of 500 and another lists 0 for the same config. One overview
  says CPMM sends 100% of the trade fee to LPs; the fee pages describe an
  84/12/4 split. The adapter reads the account. Do not hardcode either table.
- CLMM index tables disagree on which index is 0.25%. Read
  `GET https://api-v3.raydium.io/main/clmm-config` or the account. Do not
  hardcode the tier.

## Not this adapter

AMM v4 (`675kPX9…`), Stable AMM, the Raydium router (`routeUGW…`), LaunchLab,
and farms have no implementation here. The router does not price hops. CLMM
limit-order ticks stay a hard rejection. Dynamic-fee pools are quoted by the
exact walk; `analytic_curve_profile` returns none for them, so analytical
sizing refuses those pools.

Priority-fee compute figures on `developer-guide/integration-guides/priority-fee-tuning`
measure the Raydium instruction alone. They are not this bot's transaction
compute-unit limit.
