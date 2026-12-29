# AMM Model Separation and Fee Accounting

Status: implementation contract for strategy sizing and adapter quote paths.
The exact adapter quote is authoritative; curve-family hints are never used
as executable prices or as substitutes for fee calculations.

## Three independent dimensions

Every pool must be treated as three independent classifications:

1. **Protocol identity** — program owner, pool discriminator, config account,
   deployed IDL/source revision and account layout.
2. **Curve family** — constant product, tick-concentrated, bounded-range
   concentrated, or discrete-bin ladder. This is used only for optimizer
   candidate generation and safe depth semantics.
3. **Fee/transfer semantics** — protocol-specific fee schedule, fee placement,
   protocol/fund/creator splits, Token-2022 transfer fees and rounding.

`PoolMechanism` describes only item 2. It must never select or infer item 3.
`DexAdapter::quote_exact_in` is the sole quote/fee authority.

## Supported pool families

| Adapter / pool type | Curve family | Liquidity topology | Fee authority |
|---|---|---|---|
| Meteora DLMM | `SingleBinLadder` | Fixed-price bins; each bin has finite X/Y inventory; price changes at bin boundaries | Meteora DLMM adapter and pinned `commons` SDK quote path |
| Raydium CPMM | `ConstantProduct` | Continuous `x*y=k`; effective reserves exclude accrued fee balances | Raydium CPMM adapter; `AmmConfig`, pool fee flags and creator-fee settings |
| Raydium CLMM | `ConcentratedTick` | `sqrt_price_x64`, active liquidity, initialized ticks and tick arrays; liquidity changes at tick crossings | Raydium CLMM adapter; `AmmConfig`, tick walk and fee state |
| Meteora DAMM v2 compounding | `ConstantProduct` | Constant-product curve using tracked reserves | DAMM v2 adapter; scheduler + variable fee + collect mode |
| Meteora DAMM v2 non-compounding | `ConcentratedRange` | Single bounded sqrt-price range with `L`, `sqrt_min_price`, `sqrt_max_price`; no CLMM tick-array walk | DAMM v2 adapter; scheduler + variable fee + collect mode |

The Raydium CLMM mainnet program address begins `CAMMCzo...`; “CAMM” in
that address is not a separate curve family or a fourth Raydium adapter.
If “CAMM” is intended to mean another named protocol, it must be identified
by its program ID and deployed source/IDL before integration.

## Mathematical treatment

### Meteora DLMM

Within one active bin, output is linear at that bin's fixed Q64.64 price,
limited by the output-side inventory. The swap then advances through the
next hydrated bin in the trade direction. A route may therefore be
piecewise-linear with discontinuities at bin boundaries; a single CPMM
closed form is invalid. Candidate generation may use per-bin capacity and
marginal rate, but exact-in output, dynamic fees, transfer fees, rounding and
required BinArray accounts must come from the pinned SDK-compatible adapter.
Missing BinArrays are not synthesized; the quote must fail closed when the
required working set is absent.

### Raydium CPMM

For input reserve `x`, output reserve `y`, and fee-adjusted input `dx_net`,
base output follows the constant-product invariant:

`dy = floor(y * dx_net / (x + dx_net))`.

Do not use raw vault balances blindly: the adapter must use the program's
`vault_amount_without_fee` semantics and decode the active `AmmConfig`.
Raydium CPMM uses its own 1,000,000 fee denominator, ceiling trade-fee
rounding, floor protocol/fund splits, optional creator fee and fee-side flags.
Token-2022 transfer fees are applied on the input and output transfer sides.
The reserve-in depth value is a reference scale, not a finite maximum input.

### Raydium CLMM

The active price is `sqrt_price_x64`; the swap walks tick arrays and applies
liquidity changes at initialized tick crossings. Within a tick interval, the
concentrated-liquidity formulas use `L` and the current/target sqrt prices;
for token0 input, for example, the idealized amount is proportional to
`L * (sqrt_target - sqrt_current) / (sqrt_current * sqrt_target)`, while
token1 amount is proportional to `L * (sqrt_target - sqrt_current)`.
The actual adapter must retain the program's exact fixed-point, rounding,
fee, transfer-fee and tick-array traversal behavior. A single first-tick
boundary is only a candidate hint, not a complete depth map. Dynamic-fee
pools are quoted: the walk recalculates the volatility surcharge on each
tick-spacing boundary. Limit-order ticks stay rejected. The analytic curve
returns none for a dynamic-fee pool or a transfer-fee mint, so analytical
sizing refuses that pool and the exact quote remains the execution path.

### Meteora DAMM v2

DAMM v2 is not one universal curve mode. Compounding pools use the
constant-product reserve curve; non-compounding modes use the bounded
concentrated-range liquidity curve. The fee numerator is assembled from the
pool's base scheduler (time- or market-cap-based) plus variable fee, then
clamped by the fee-version maximum. Its fee denominator is 1,000,000,000;
fee rounding and protocol split are different from Raydium's 1,000,000
convention. The collect-fee mode also determines whether fees are charged on
input or output. Token-2022 transfer fees are separate from swap fees.
RateLimiter mode was deprecated in cp-amm 0.2.3 and removed in 0.2.6
(mainnet 2026-12-23): existing pools charge `cliff_fee_numerator` flat on
every swap, with no instructions-sysvar or single-swap constraint. The
adapter quotes and builds those pools accordingly (flat cliff is the exact
on-chain fee, not an estimate).

## Optimizer rules

- `ConstantProduct`: no finite hard input cap from the reserve-in reference
  amount; it is an asymptotic curve. Use analytic warm starts only where the
  exact curve assumptions hold.
- `SingleBinLadder`: finite hydrated bin depth can cap a leg in that leg's
  input mint. Each hydrated bin boundary is a candidate hint.
- `ConcentratedTick`: finite depth is bounded by the tick-array working set
  and the supported tick walk. Do not extrapolate beyond loaded tick arrays.
- `ConcentratedRange`: finite depth is bounded by the DAMM v2 range endpoint.
  Do not treat it as a tick array or invent initialized ticks.
- Leg-B depth is denominated in the intermediate mint. Never convert it into
  a hard loan cap using only leg-A's marginal rate. Generate candidate sizes
  from boundaries where possible, then re-quote both legs exactly. Any
  unsupported or out-of-range candidate is infeasible, not an approximate
  quote.
- Never share fee denominators, fee split rules, or fee-side assumptions
  across adapters merely because two protocols share the same curve family.
- All money and price decisions use checked integer/fixed-point arithmetic;
  no `f64` in quote, fee, optimizer or PnL paths.

## Required differential tests before live execution

1. DLMM: X→Y and Y→X across one bin and multiple hydrated bins; missing next
   BinArray; dynamic-fee state; Token-2022 transfer-fee mints; quote/account
   parity against the pinned Meteora SDK.
2. CPMM: fee denominator and ceil/floor boundaries; protocol/fund/creator
   splits; creator fee on both sides; accrued-fee reserve exclusion; transfer
   fees; compare against pinned Raydium cp-swap source/SDK.
3. CLMM: exact-in before/at/after initialized tick; liquidity net sign;
   tick-array boundary and bitmap extension; fee rounding; unsupported dynamic
   fee fail-closed; compare against pinned Raydium CLMM source/SDK.
4. DAMM v2: compounding and non-compounding modes; both swap directions;
   scheduler period boundaries; variable-fee ceiling; protocol split; input
   versus output fee placement; range endpoints; Token-2022; RateLimiter
   rejection; compare against pinned Meteora DAMM v2 SDK/source.
5. Cross-adapter route: same token decimals, transfer-fee mints, mixed pool
   families, exact intermediate amount propagation, flash-loan fee and
   network-cost conversion counted exactly once.

## Reusable upstream components

Reuse protocol-specific SDK/source as a differential oracle and account/PDA
reference, not as a wholesale replacement for the Rust engine:

- Meteora DLMM SDK (`MeteoraAg/dlmm-sdk`) and pinned `commons` crate for bin
  arrays, bitmap extension, quote behavior and instruction account parity.
- Meteora DAMM v2 SDK (`MeteoraAg/damm-v2-sdk`) and program source for fee
  scheduler, range math and collect-fee modes.
- Raydium cp-swap and CLMM repositories plus their official IDLs for account
  layouts, swap steps, fee splits and instruction metas.
- Kamino KLend interface/IDL for flash-borrow/repay instruction semantics.
- Jito/BAM official clients and docs for bundle transport/status semantics.

Do not copy a complete TypeScript or Anchor runtime into the hot Rust path.
Port only required arithmetic/state decoders with source revision pins,
then compare every port against upstream vectors and on-chain simulation.

## ATA rent accounting (2026-12-29)

ATA creation rent is wallet inventory state, not a trading cost. Route net profit
deducts only flash-loan fees, DEX/transfer fees (inside exact quotes), base
network fee, priority fee, and Jito tip — exactly the components in
ExternalCosts. Missing ATAs are created at execution from the wallet ATA
inventory (arb_tx::AtaInventory in crates/arb-tx/src/ata_inventory.rs; bot
AtaInventoryManager fetches SPL + Token-2022 accounts by owner at startup),
funded from wallet SOL under a typed execution-readiness check, and tracked
as wallet_locked_rent_lamports / missing_ata_creation_funding_lamports.
Recovered rent from dust closes is reported separately
(recovered_rent_lamports) and is never arbitrage profit.
