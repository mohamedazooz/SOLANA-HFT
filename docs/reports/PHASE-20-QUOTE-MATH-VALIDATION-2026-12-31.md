# SOLANA-HFT — Phase 20: Quote Mathematics Validation

**Date:** 2026-12-31
**Machine-readable copy:** [`artifacts/phase20-reverse-engineering-20261231/quote_math_validation.json`](../../artifacts/phase20-reverse-engineering-20261231/quote_math_validation.json)

## Summary Verdict Table

| DEX | Crate | Program ID | Upstream Pin | P19 Inventory (`runB` mon.) | Core Math Verdict | Proven Bugs |
|---|---|---|---|---:|---|---|
| **Meteora DLMM** | `arb-meteora-dlmm` | `LBUZKhRx...VaPwxo` | `dlmm-sdk @ 1532e54` | 5,006 (4,732) | **CORRECT** (delegates to pinned `commons`) | 1 Low diagnostic (`lib.rs:2784`) |
| **Meteora DAMM v2** | `arb-damm-v2` | `cpamdpZC...En1sGG` | Unpinned (0.2.5/0.2.6) | 3,000 (2,937) | **CORRECT** | 0 proven (1 unreachable `u256.rs:156`) |
| **Raydium CLMM** | `arb-raydium` | `CAMMCzo5...grWqK` | `raydium-clmm @ 6d7a0f82` | 2,000 (993) | **CORRECT CORE** + 2 bugs | **High** partial-fill masking (`clmm.rs:1199`); **Med** `ClmmAmmConfig` disc/fee (`pool_state.rs:326-352`) |
| **Raydium CPMM** | `arb-raydium` | `CPMMoo8L...KP1C` | `raydium-cp-swap @ 3d691227` | 656 (594) | **CORRECT** + 1 edge bug | **Low** 0-fee creator split div0 (`cpmm.rs:229-236`) |
| **Raydium AMMv4** | `arb-raydium-amm-v4` | `675kPX9M...t1Mp8` | Unpinned (`master`) | 2 (2) | **CORRECT MATH** + hygiene gap | **Med** vault auth/frozen/len (`lib.rs:202-227`) |
| **Pump.fun Bonding Curve** | `arb-pump` | `6EF8rrec...F6P` | `pump-public-docs @ e244b35b` | **0 (0)** | **3 PROVEN BUGS** (inactive in P19) | **High** `ProtocolQuote.fee` double-count; **High** Token-2022 fail-open; **Med** fee-inclusive impact |
| **PumpSwap AMM** | *(absent)* | `pAMMBay6...fXEA` | — | 0 | **NOT IMPLEMENTED** | Coverage gap |
| **Orca Whirlpool CLMM** | *(absent)* | `whirLbMi...ctyCc` | — | 0 | **NOT IMPLEMENTED** | Coverage gap |

Secondary wired adapters (`entry.rs:172-215`, 0 pools in P18/P19 targeted inventory): `DAMM-V1` (`ReferenceTested`), `DLMM-Pro` (`ReferenceTested`), `Raydium-Stable` (`Unverified` — reported in telemetry, not blocked at registration).

---

## Per-Protocol Mathematical Specification & Findings

### 1. Meteora DLMM (`crates/arb-meteora-dlmm/src/lib.rs`)
- **Formula:** Delegates to pinned `commons::quote_exact_in` (`1532e54/commons/src/quote.rs:543-648`). Input/output Token-2022 transfer fees excluded via `calculate_transfer_fee_excluded_amount`. `non_protocol_fee = quote.fee - quote.protocol_fee` (`lib.rs:1618-1624, 2832`). `spot_price_x64` inverted via `mul_div_floor(2^64, 2^64, p)` when `!swap_for_y`.
- **Accounts:** `pool, token_x_mint, token_y_mint, reserve_x, reserve_y, oracle, optional bitmap_ext, active-hook ExtraAccountMetaList PDAs, BinArray PDAs`.
- **External comparison:** Matches pinned `dlmm-sdk @ 1532e54`. Note `docs/knowledge/protocols/meteora-dlmm/README.md:88-92` is stale: `SwapExactInQuote` in `1532e54` has NO `amount_left` field (`quote.rs:8-12`); `commons` loops internally and returns `Err` on liquidity exhaustion.
- **Findings:**
  - **PROVEN BUG (Low diagnostic, `lib.rs:2784`):** `output_transfer_fee` uses `calculate_transfer_fee_included_amount`, which disagrees on flat rounding plateaus (already avoided by `unique_gross_output` at `1522-1565` for `price_impact_bps`).
  - **POTENTIAL BUG (`lib.rs:480`):** Casts `clock.unix_timestamp as u64` before line 490 checks `< last_update` (matches `commons/src/quote.rs:554`).
  - **POTENTIAL BUG (`lib.rs:1354-1403, 2685-2694`):** `commons_traversed_bin_arrays` re-runs `quote_exact_in` up to `N` times per quote; `boundary_truncated` misses when `max_bin_arrays == 1`.
  - **Minor stale comment (`lib.rs:1321`):** Says `bin.price` is X-per-Y instead of Y-per-X.

### 2. Meteora DAMM v2 (`crates/arb-damm-v2/src/`)
- **Formula:** `FEE_DENOMINATOR = 1_000_000_000` (`fees.rs:24`). Base fee modes 0–4 (`TimeLinear`, `TimeExponential`, `RateLimiter` flat cliff per 0.2.6, `MarketCapLinear`, `MarketCapExponential`). Dynamic fee `ceil((vol_acc * bin_step)^2 * variable_fee_control / 1e11)` (`fees.rs:246-271`). Total capped at `max_fee_numerator`. Trading fee `mul_div_ceil(amount, num, 1e9)`. Concentrated curve (`swap_math.rs:44-126`): A→B `next = ceil(sqrt * L / (L + in * sqrt))`, `out = (L * (sqrt - next)) >> 128`; B→A `next = sqrt + floor(in * 2^128 / L)`, `out = floor(L * (next - sqrt) / (sqrt * next))`. Compounding mode (`131-155`): constant product. Protocol split floor; Token-2022 transfer fee ceil.
- **External comparison:** Matches [MeteoraAg/damm-v2](https://github.com/MeteoraAg/damm-v2) `programs/cp-amm` documentation (base fee modes, `1e9` denominator, dynamic volatility fee, `collectFeeMode`). Upstream commit SHA is unrecorded (`INSUFFICIENT EVIDENCE`, `lib.rs:11-16`).
- **Findings:** `u256.rs:156-163` (`POTENTIAL BUG`, unreachable for Q64.64): `div_rem_reference` shifts without carry when `divisor >= 2^255`.

### 3. Raydium CLMM (`crates/arb-raydium/src/clmm.rs`, `clmm_math/`)
- **Formula:** `FEE_DENOM = 1_000_000`. Exact magic-constant tick math (`tick_math.rs:14-108`), 512-bit delta math (`liquidity.rs:63-125`, input ceil / output floor). `compute_swap_step` (`swap_step.rs:23-136`): fee on input deducts `floor(rem * (1e6 - r) / 1e6)`; fee on output takes `ceil(out * r / 1e6)`. Dynamic fee uses strict `< filter_period` / `< decay_period` windows, surcharge `ceil(control * (vol_acc * tick_spacing)^2 / 1e13)`, total capped at `100_000` (10%).
- **External comparison:** Matches `raydium-io/raydium-clmm @ 6d7a0f82` (`programs/amm/src/libraries/swap_math.rs`).
- **Findings:**
  - **PROVEN BUG (High, `swap.rs:340-342` & `clmm.rs:1197-1201`):** Loop breaks on `sqrt == sqrt_price_limit_x64` even when `remaining > 0`, settling partial `consumed`, while `clmm.rs:1199` unconditionally emits `consumed_input: amount_in` without verifying `consumed == amount_pool`.
  - **PROVEN BUG (Med, `pool_state.rs:326-352` & `clmm.rs:155-163`):** `ClmmAmmConfig::decode` skips Anchor discriminator check and omits `trade_fee_rate < 1_000_000` (`swap_step.rs:34` panics under `overflow-checks = true` on static-fee pools if `> 1e6`) and `protocol + fund <= 1e6`.
  - **POTENTIAL BUG (Low, `clmm.rs:235-268`):** `ObservationState` omits Anchor discriminator check.

### 4. Raydium CPMM (`crates/arb-raydium/src/cpmm.rs`)
- **Formula:** `FEE_DENOM = 1_000_000`. Net vaults exclude accrued `protocol + fund + creator` fees (`cpmm.rs:384-414`). `cpmm_swap_base_input` (`252-309`): ceil total fee, floor protocol/fund splits, floor constant-product output, optional output creator fee ceil, Token-2022 transfer fee ceil on input and output.
- **External comparison:** Matches `raydium-io/raydium-cp-swap @ 3d691227`.
- **Findings:**
  - **PROVEN BUG (Low, `cpmm.rs:229-236`):** `split_creator_fee` divides by `trade_fee_rate + creator_fee_rate`, returning `None` (rejecting a valid swap) when both are `0` and `enable_creator_fee && is_creator_fee_on_input`.
  - **POTENTIAL BUG (Low, `cpmm.rs:510-520`):** `ObservationState` omits discriminator and min length check.

### 5. Raydium AMMv4 (`crates/arb-raydium-amm-v4/src/lib.rs`)
- **Formula:** `fee_gross = ceil(in * swap_fee_num / swap_fee_den)`, `out = floor(out_res * (in - fee_gross) / (in_res + in - fee_gross))`, PnL-netted reserves (`lib.rs:454-568`). Matches [raydium-io/raydium-amm](https://github.com/raydium-io/raydium-amm) `program/src/state.rs` & `processor.rs`.
- **Findings:**
  - **PROVEN BUG (Med, `lib.rs:202-227, 284-295`):** `token_account_amount` accepts `len >= 72`, skips vault authority == `amm_authority` PDA and frozen byte `data[108]`. `load_classic_mint` skips `len == 82`.
  - **POTENTIAL BUG (Low, `lib.rs:297-335` vs `662`):** `state.nonce == canonical_bump` checked only in `build_swap_instruction`.

### 6. Pump.fun Bonding Curve (`crates/arb-pump/src/lib.rs`) — NOT PumpSwap AMM
- **Inactive in Phase 18/19** (0 pools in targeted inventory). Matches `pump-fun/pump-public-docs @ e244b35b` (`idl/pump.json`) for instruction layouts.
- **PROVEN BUG (High, `lib.rs:970-976`):** `ProtocolQuote.fee` sets `protocol_fee + creator_fee` AND populates `protocol_fee`/`creator_fee` separately, violating `arb-protocol-interface/src/lib.rs:60-74`.
- **PROVEN BUG (Med, `lib.rs:956-962, 1148-1182`):** `pump_price_impact_bps` uses fee-inclusive amounts on both BUY and SELL.
- **PROVEN BUG (High, `lib.rs:514-565`):** Manual Token-2022 TLV parser fails open on `TransferHook`, `PermanentDelegate`, `ConfidentialTransfer*`, `Pausable`, `DefaultAccountState`, `NonTransferable`, and unknown extensions.
- **POTENTIAL BUG (`lib.rs:124-149`):** BUY omits `real_token_reserves` graduation cap.
- **Note on PumpSwap AMM (`pAMMBay6...`):** Absent from this repo. Per `pump-public-docs`, PumpSwap `v2` holds unpaid fees in the quote vault and offsets via signed `i128 virtual_quote_reserves` (`effective = real_vault + signed_virtual`).

### 7. `spot_filter.rs` Fee Double-Counting Check
**Confirmed CORRECT:** `depth_profile` returns fee-excluded marginal rates for `DAMM-V2` (`lib.rs:563-613`), `Raydium-CPMM` (`cpmm.rs:950-989`), and `Raydium-AMMv4` (`lib.rs:598-609`). `spot_filter.rs:970-1040` applying `apply_fee_keep` for them does **NOT** double-count fees.
