# Raydium CPMM — upstream parity snapshot (pinned rev)

Fetched 2026-12-27 from the pinned upstream revision named in
`crates/arb-raydium/src/lib.rs` / `cpmm.rs:4-5`:
`raydium-io/raydium-cp-swap` @ `3d69122790e97cd6aff24e8ba95940793773f58c`.

Raw URLs fetched (all HTTP 200):

- `https://raw.githubusercontent.com/raydium-io/raydium-cp-swap/3d69122790e97cd6aff24e8ba95940793773f58c/programs/cp-swap/src/curve/calculator.rs`
- `https://raw.githubusercontent.com/raydium-io/raydium-cp-swap/3d69122790e97cd6aff24e8ba95940793773f58c/programs/cp-swap/src/curve/fees.rs`
- `https://raw.githubusercontent.com/raydium-io/raydium-cp-swap/3d69122790e97cd6aff24e8ba95940793773f58c/programs/cp-swap/src/curve/constant_product.rs`
- `https://raw.githubusercontent.com/raydium-io/raydium-cp-swap/3d69122790e97cd6aff24e8ba95940793773f58c/programs/cp-swap/src/states/pool.rs`

Note: the pool state file at this rev is `states/pool.rs` (plural), not
`state/pool.rs`. The exact excerpts below are vendored for audit; the
pinned rev + URLs above are the authority.

## Upstream excerpts

`curve/fees.rs:3` — `pub const FEE_RATE_DENOMINATOR_VALUE: u64 = 1_000_000;`
`curve/fees.rs:74-82` (`Fees::split_creator_fee`):

```rust
pub fn split_creator_fee(
    total_fee: u128,
    trade_fee_rate: u64,
    creator_fee_rate: u64,
) -> Option<u128> {
    floor_div(
        total_fee,
        u128::from(creator_fee_rate),
        u128::from(trade_fee_rate + creator_fee_rate),
    )
}
```

`curve/fees.rs:57-64` (`Fees::creator_fee`) is
`ceil_div(amount, creator_fee_rate, FEE_RATE_DENOMINATOR_VALUE)`;
`trading_fee` (`:30`) is the same ceil with the trade rate;
`protocol_fee`/`fund_fee` are `floor_div` (`:38`/`:46` area).

`curve/calculator.rs:95-140` (`CurveCalculator::swap_base_input`) —
on-input branch: `total_fee = trading_fee(in, trade+creator)`,
`creator_fee = split_creator_fee(total_fee, trade, creator)`,
`trade_fee = total_fee - creator_fee`, curve input `in - total_fee`;
off-input branch: `trade_fee = trading_fee(in, trade)`, curve input
`in - trade_fee`, then after the curve
`creator_fee = creator_fee(output_swapped, creator_rate)` (ceil) and
`output = output_swapped - creator_fee`. Protocol/fund fees are
`floor(trade_fee * rate / 1e6)` in both branches.
`new_input_vault = in_vault + input_less_fees`,
`new_output_vault = out_vault - output_swapped`.

`states/pool.rs:26-55` — `CreatorFeeOn::{BothToken=0, OnlyToken0=1,
OnlyToken1=2}` (`from_u8`/`to_u8`).

`states/pool.rs:278-286` (`PoolState::is_creator_fee_on_input`):

```rust
pub fn is_creator_fee_on_input(&self, direction: TradeDirection) -> Result<bool> {
    let fee_on = CreatorFeeOn::from_u8(self.creator_fee_on)?;
    Ok(match (fee_on, direction) {
        (CreatorFeeOn::BothToken, _) => true,
        (CreatorFeeOn::OnlyToken0, TradeDirection::ZeroForOne) => true,
        (CreatorFeeOn::OnlyToken1, TradeDirection::OneForZero) => true,
        _ => false,
    })
}
```

`states/pool.rs:343-350` (`PoolState::adjust_creator_fee_rate`):
returns the configured rate iff `enable_creator_fee`, else `0`.
Note: upstream `is_creator_fee_on_input` does **not** consult
`enable_creator_fee`; disabling is expressed only through the rate.

`states/pool.rs:225-245` (`PoolState::vault_amount_without_fee`):
per side `protocol + fund + creator` (checked adds), then
`vault.checked_sub(fees)` or `ErrorCode::InsufficientVault`.

## Cross-check vs `crates/arb-raydium/src/cpmm.rs`

| Item | Local | Upstream | Verdict |
| --- | --- | --- | --- |
| Fee denominator | `cpmm.rs:72` `FEE_DENOM = 1_000_000` | `fees.rs:3` | AGREE |
| `CreatorFeeOn` discriminants | `cpmm.rs:78-80` (0/1/2) | `pool.rs:39-41`, `:48-50` | AGREE |
| `is_creator_fee_on_input` mapping | `cpmm.rs:422-439`: Both→`true`; OnlyToken0→`zero_for_one`; OnlyToken1→`!zero_for_one`; other→reject | `pool.rs:278-286` (same table; `ZeroForOne`≡input token0, `OneForZero`≡input token1) | AGREE for `enable_creator_fee=true` (the only case where the boolean affects amounts). See enable note below. |
| Enable gating | `cpmm.rs:439` folds `on && enable_creator_fee` into the boolean; `cpmm.rs:843-848` also zeroes the rate when disabled (`adjust_creator_fee_rate`) | `pool.rs:343-350` zeroes the rate only; `is_creator_fee_on_input` ignores `enable` | QUOTE-EQUIVALENT, boolean differs when disabled: upstream can return `true` with rate 0 (on-input branch, `split_creator_fee(...,0)=0`), local returns `false` (off-input branch, `creator_fee=ceil(out*0)=0`). Trader output, trade/protocol/fund/creator amounts are identical in both. Recorded here; no production change made in this round. |
| `split_creator_fee` | `cpmm.rs:228-237`: `floor(total * creator / (trade checked_add creator))` | `fees.rs:74-82`: `floor_div(total, creator, trade + creator)` | AGREE. Local uses checked add (upstream plain `+`); config decode bounds each rate ≤1e6 (`cpmm.rs:189-199`), so unreachable in practice. Denominator 0 → `None` both sides (upstream explicit guard; local `checked_div`). |
| `swap_base_input` branches | `cpmm.rs:252-302`: input branch ceil total fee, split, curve on `in-total`; output branch curve on `in-trade`, then ceil creator fee on swapped output; protocol/fund `floor(trade*rate/1e6)`; new vaults as upstream | `calculator.rs:95-140` | AGREE line-by-line |
| Net vault subtraction | `cpmm.rs:388-418`: per side protocol+fund+creator, reject if vault below accrued fees | `pool.rs:225-245` | AGREE amounts/order; local error is `RiskRejection::PoolState` vs upstream `InsufficientVault` (error-kind only) |
| `adjust_creator_fee_rate` | `cpmm.rs:843-848` | `pool.rs:343-350` | AGREE |

Conclusion: no quote-amount divergence found. The only difference is
the internal boolean when `enable_creator_fee=false`, which is
amount-neutral given the rate is zeroed in both implementations.
