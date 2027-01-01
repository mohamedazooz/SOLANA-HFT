#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Raydium AMM v4 adapter.
//!
//! Source of truth (pinned `master` of `raydium-io/raydium-amm`, retrieved
//! 2026-12-22; the program crate is not version-pinned upstream, so the
//! deployed program id + IDL layouts in the knowledge tree are the anchor):
//! - Program `675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8` (knowledge
//!   `raydium/reference/program-addresses.md`).
//! - Layout: `program/src/state.rs` — `AmmInfo` is a 752-byte packed struct
//!   (no discriminator; `load_checked` requires exact size and non-zero
//!   status), `Fees` (8 x u64), `StateData` (need_take_pnl counters at
//!   offsets 192/200, `pool_open_time` at 224).
//! - Swap math: `program/src/processor.rs::process_swap_base_in_v2` +
//!   `program/src/math.rs` — reserves are vault balances minus accrued
//!   `need_take_pnl_*`; gross fee is `ceil(amount_in * swap_fee_num /
//!   swap_fee_den)`; output is the floor constant-product result;
//!   `Calculator::calc_total_without_take_pnl_no_orderbook` performs the
//!   subtractions with checked arithmetic.
//! - Instruction: `program/src/instruction.rs` tag 16 (`SwapBaseInV2`,
//!   u64 amount_in + u64 minimum_amount_out) with the 8-account V2 layout
//!   from `swap_base_in_v2` (market/OpenBook accounts omitted entirely).
//!
//! Scope limits (fail-closed):
//! - Classic SPL Token only. The processor checks the token program
//!   against `spl_token::id()`; Token-2022 mints/vaults reject.
//! - Swap permission mirrors `AmmStatus::swap_permission` (Initialized,
//!   SwapOnly, or WaitingTrade past `pool_open_time`), evaluated against
//!   the snapshot clock.

use arb_errors::{ArbError, ArbResult, DecodeError, RiskRejection};
use arb_protocol_interface::{
    spl_mint_decimals, AdapterVerificationStatus, AnalyticCurveProfile, AnalyticCurveSegment,
    DepthBoundary, DexAdapter, DiscoveredKeys, MintIdentity, PoolDepth, PoolMechanism,
    ProtocolQuote,
};
use arb_types::{now_unix_ns, AccountSnapshot, QuoteProvenance, SnapshotView, SwapForY, TokenPair};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;

/// Explicit differential-verification gate status.
/// Math is reference-tested against the `raydium-io/raydium-amm` spec
/// (ceil gross swap fee, floor constant-product out, PnL-net reserves), but
/// upstream is unpinned (`master`) and same-slot on-chain parity has not been
/// executed here.
pub const VERIFICATION_STATUS: AdapterVerificationStatus =
    AdapterVerificationStatus::ReferenceTested;

/// Raydium AMM v4 mainnet program id.
pub const AMM_V4_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8");

const SPL_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");

/// `AmmInfo` serialized size (`size_of::<AmmInfo>()` in the program).
pub const AMM_INFO_LEN: usize = 752;

/// `SwapBaseInV2` instruction tag.
const SWAP_BASE_IN_V2_TAG: u8 = 16;
const AUTHORITY_SEED: &[u8] = b"amm authority";

const STATUS_INITIALIZED: u64 = 1;
const STATUS_SWAP_ONLY: u64 = 6;
const STATUS_WAITING_TRADE: u64 = 7;

/// Decoded subset of `AmmInfo` needed for quoting/building.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmmInfoState {
    /// `AmmStatus` word; zero is uninitialized and rejected at decode.
    pub status: u64,
    /// Authority bump seed (`nonce`) for the pool's amm-authority PDA.
    pub nonce: u64,
    /// Numerator of the swap-fee fraction charged on the input amount.
    pub swap_fee_numerator: u64,
    /// Denominator of the swap-fee fraction.
    pub swap_fee_denominator: u64,
    /// Numerator of the PnL fee fraction applied to the swap fee.
    pub pnl_numerator: u64,
    /// Denominator of the PnL fee fraction.
    pub pnl_denominator: u64,
    /// Coin-side PnL amount accrued but not yet taken from the coin vault,
    /// subtracted from the coin reserve before pricing.
    pub need_take_pnl_coin: u64,
    /// PC-side PnL amount accrued but not yet taken, subtracted from the PC reserve.
    pub need_take_pnl_pc: u64,
    /// Unix time at which the pool opens for trading.
    pub pool_open_time: u64,
    /// Vault account holding coin (token X) reserves.
    pub coin_vault: Pubkey,
    /// Vault account holding PC (token Y) reserves.
    pub pc_vault: Pubkey,
    /// Mint of the coin vault's token.
    pub coin_vault_mint: Pubkey,
    /// Mint of the PC vault's token.
    pub pc_vault_mint: Pubkey,
}

fn malformed(field: &'static str, reason: String) -> ArbError {
    ArbError::Decode(DecodeError::Malformed { field, reason })
}

fn read_u64(data: &[u8], offset: usize) -> ArbResult<u64> {
    let b = data.get(offset..offset + 8).ok_or_else(|| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 8,
            got: data.len(),
        })
    })?;
    Ok(u64::from_le_bytes(b.try_into().map_err(|_| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 8,
            got: data.len(),
        })
    })?))
}

fn read_pubkey(data: &[u8], offset: usize) -> ArbResult<Pubkey> {
    let b = data.get(offset..offset + 32).ok_or_else(|| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 32,
            got: data.len(),
        })
    })?;
    Ok(Pubkey::new_from_array(b.try_into().map_err(|_| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 32,
            got: data.len(),
        })
    })?))
}

/// Decode an `AmmInfo` account (exact 752-byte size enforced, as on-chain).
pub fn decode_amm_info(data: &[u8]) -> ArbResult<AmmInfoState> {
    if data.len() != AMM_INFO_LEN {
        return Err(ArbError::Decode(DecodeError::TooShort {
            need: AMM_INFO_LEN,
            got: data.len(),
        }));
    }
    let status = read_u64(data, 0)?;
    if status == 0 {
        return Err(malformed("amm_status", "pool is uninitialized".into()));
    }
    let swap_fee_numerator = read_u64(data, 176)?;
    let swap_fee_denominator = read_u64(data, 184)?;
    let pnl_numerator = read_u64(data, 160)?;
    let pnl_denominator = read_u64(data, 168)?;
    // `Fees::validate`: every fraction must have numerator < denominator
    // and a non-zero denominator (checked here for the two quote-relevant
    // fractions; the trade/min-separate fractions do not affect swaps).
    for (name, num, den) in [
        ("swap_fee", swap_fee_numerator, swap_fee_denominator),
        ("pnl", pnl_numerator, pnl_denominator),
    ] {
        if den == 0 || num >= den {
            return Err(malformed(
                "fees",
                format!("invalid {name} fraction {num}/{den}"),
            ));
        }
    }
    Ok(AmmInfoState {
        status,
        nonce: read_u64(data, 8)?,
        swap_fee_numerator,
        swap_fee_denominator,
        pnl_numerator,
        pnl_denominator,
        need_take_pnl_coin: read_u64(data, 192)?,
        need_take_pnl_pc: read_u64(data, 200)?,
        pool_open_time: read_u64(data, 224)?,
        coin_vault: read_pubkey(data, 336)?,
        pc_vault: read_pubkey(data, 368)?,
        coin_vault_mint: read_pubkey(data, 400)?,
        pc_vault_mint: read_pubkey(data, 432)?,
    })
}

/// `AmmStatus::swap_permission` (+ WaitingTrade open-time gate).
fn swap_permitted(state: &AmmInfoState, now_unix_timestamp: i64) -> ArbResult<()> {
    match state.status {
        STATUS_INITIALIZED | STATUS_SWAP_ONLY => Ok(()),
        STATUS_WAITING_TRADE => {
            let now = u64::try_from(now_unix_timestamp)
                .map_err(|_| ArbError::Protocol("snapshot clock timestamp is negative".into()))?;
            if now < state.pool_open_time {
                return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                    "AMM v4 pool is waiting for open time (now {now} < {})",
                    state.pool_open_time
                ))));
            }
            Ok(())
        }
        other => Err(ArbError::Risk(RiskRejection::PoolState(format!(
            "AMM v4 pool status {other} does not permit swaps"
        )))),
    }
}

fn token_account_amount(
    snap: &AccountSnapshot,
    expected_mint: &Pubkey,
    expected_authority: &Pubkey,
    what: &str,
) -> ArbResult<u64> {
    if snap.owner != SPL_TOKEN_PROGRAM_ID {
        return Err(ArbError::Risk(RiskRejection::PoolState(format!(
            "{what} {} is not a classic SPL token account (owner {})",
            snap.pubkey, snap.owner
        ))));
    }
    // Phase 21 P1-8: classic SPL token accounts are exactly 165 bytes;
    // shorter (truncated) or longer (Token-2022-sized) data under the
    // classic program owner is not a vault we can trust amounts from.
    if snap.data.len() != 165 {
        return Err(ArbError::Decode(DecodeError::Malformed {
            field: "token_account",
            reason: format!(
                "{what} {} account length {} is not the classic SPL token account length 165",
                snap.pubkey,
                snap.data.len()
            ),
        }));
    }
    let mint = read_pubkey(&snap.data, 0)?;
    if &mint != expected_mint {
        return Err(ArbError::Protocol(format!(
            "{what} {} mint {mint} does not match expected mint {expected_mint}",
            snap.pubkey
        )));
    }
    // Phase 21 P1-8: the vault authority must be the AMM authority PDA and
    // the account must be Initialized (state byte 108 == 1), not Frozen (2)
    // or Uninitialized (0).
    let authority = read_pubkey(&snap.data, 32)?;
    if &authority != expected_authority {
        return Err(ArbError::Risk(RiskRejection::PoolState(format!(
            "{what} {} authority {authority} does not match AMM authority {expected_authority}",
            snap.pubkey
        ))));
    }
    if snap.data[108] != 1 {
        return Err(ArbError::Risk(RiskRejection::PoolState(format!(
            "{what} {} account state {} is not Initialized(1)",
            snap.pubkey, snap.data[108]
        ))));
    }
    read_u64(&snap.data, 64)
}

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a.max(1)
}

/// Adapter for the Raydium AMM v4 program. See crate docs for scope.
#[derive(Debug, Clone)]
pub struct AmmV4Adapter {
    program_id: Pubkey,
    authority: Pubkey,
    max_slot_skew: u64,
}

struct QuoteContext {
    state: AmmInfoState,
    coin_reserve: u64,
    pc_reserve: u64,
}

impl AmmV4Adapter {
    /// Mainnet Raydium AMM v4 program id used by default.
    pub const DEFAULT_PROGRAM_ID: Pubkey = AMM_V4_PROGRAM_ID;

    /// Creates an adapter for `program_id`, deriving its amm-authority PDA.
    pub fn new(program_id: Pubkey, max_slot_skew: u64) -> Self {
        let (authority, _) = Pubkey::find_program_address(&[AUTHORITY_SEED], &program_id);
        Self {
            program_id,
            authority,
            max_slot_skew,
        }
    }

    /// Default mainnet adapter.
    pub fn mainnet(max_slot_skew: u64) -> Self {
        Self::new(Self::DEFAULT_PROGRAM_ID, max_slot_skew)
    }

    /// Decode and validate a raw AMM v4 `AmmInfo` account snapshot.
    pub fn decode_pool_snapshot(&self, snap: &AccountSnapshot) -> ArbResult<AmmInfoState> {
        if snap.owner != self.program_id {
            return Err(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: snap.owner.to_string(),
            }
            .into());
        }
        decode_amm_info(&snap.data)
    }

    fn load_classic_mint(&self, mint: &Pubkey, view: &SnapshotView) -> ArbResult<()> {
        let snap = view.require(mint)?;
        if snap.owner != SPL_TOKEN_PROGRAM_ID {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "mint {mint} is owned by {} (Token-2022 or unknown); AMM v4 quotes classic SPL mints only",
                snap.owner
            ))));
        }
        // Phase 21 P1-8: classic SPL mints are exactly 82 bytes.
        if snap.data.len() != 82 {
            return Err(ArbError::Decode(DecodeError::Malformed {
                field: "mint",
                reason: format!(
                    "mint {mint} account length {} is not the classic SPL mint length 82",
                    snap.data.len()
                ),
            }));
        }
        match snap.data.get(45) {
            Some(&1) => Ok(()),
            _ => Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "mint {mint} is not initialized"
            )))),
        }
    }

    fn load_quote_context(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<QuoteContext> {
        view.coherent(self.max_slot_skew)?;
        let state = self.decode_pool_snapshot(view.require(pool)?)?;
        // Phase 21 P1-8: the stored nonce must be the canonical AMM
        // authority bump on the quote path too (previously checked only
        // when building the swap instruction).
        let (_, canonical_bump) = Pubkey::find_program_address(&[AUTHORITY_SEED], &self.program_id);
        if state.nonce != u64::from(canonical_bump) {
            return Err(ArbError::Protocol(format!(
                "pool {pool}: stored nonce {} does not match canonical authority bump {canonical_bump}",
                state.nonce
            )));
        }
        swap_permitted(&state, view.clock.unix_timestamp)?;
        if state.coin_vault_mint == state.pc_vault_mint {
            return Err(ArbError::Protocol(format!(
                "pool {pool}: coin and pc mints are identical"
            )));
        }
        self.load_classic_mint(&state.coin_vault_mint, view)?;
        self.load_classic_mint(&state.pc_vault_mint, view)?;
        let coin_vault_amount = token_account_amount(
            view.require(&state.coin_vault)?,
            &state.coin_vault_mint,
            &self.authority,
            "coin vault",
        )?;
        let pc_vault_amount = token_account_amount(
            view.require(&state.pc_vault)?,
            &state.pc_vault_mint,
            &self.authority,
            "pc vault",
        )?;
        // `calc_total_without_take_pnl_no_orderbook`: checked subtractions.
        let coin_reserve = coin_vault_amount
            .checked_sub(state.need_take_pnl_coin)
            .ok_or_else(|| {
                ArbError::Protocol(format!("pool {pool}: coin vault balance below accrued PnL"))
            })?;
        let pc_reserve = pc_vault_amount
            .checked_sub(state.need_take_pnl_pc)
            .ok_or_else(|| {
                ArbError::Protocol(format!("pool {pool}: pc vault balance below accrued PnL"))
            })?;
        Ok(QuoteContext {
            state,
            coin_reserve,
            pc_reserve,
        })
    }

    fn required_account_list(pool: &Pubkey, state: &AmmInfoState) -> Vec<Pubkey> {
        vec![
            *pool,
            state.coin_vault_mint,
            state.pc_vault_mint,
            state.coin_vault,
            state.pc_vault,
        ]
    }
}

impl DexAdapter for AmmV4Adapter {
    fn analytic_curve_profile(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<AnalyticCurveProfile> {
        // AMM v4 quoting is full-range constant-product on reserves net of
        // accrued PnL, with a ceil fee taken on input. The exact curve is
        // the same rational form as DAMM v2 compounding mode.
        let ctx = self.load_quote_context(pool, view).ok()?;
        let state = &ctx.state;
        let den = u128::from(state.swap_fee_denominator);
        let num = u128::from(state.swap_fee_numerator);
        let keep = den.checked_sub(num)?;
        if keep == 0 {
            return None;
        }
        let (reserve_in, reserve_out) = if swap_for_y.0 {
            (ctx.coin_reserve, ctx.pc_reserve)
        } else {
            (ctx.pc_reserve, ctx.coin_reserve)
        };
        if reserve_in == 0 || reserve_out == 0 {
            return None;
        }
        // Virtual input reserve: fee is taken off the input, so the curve
        // input is scaled by den/keep (reduced).
        let virtual_in = u128::from(reserve_in).checked_mul(den)?;
        let g = gcd_u128(virtual_in, keep);
        Some(AnalyticCurveProfile {
            segments: vec![AnalyticCurveSegment {
                fee_rate: None,
                volatility_fee_state: None,
                input_start: 0,
                output_start: 0,
                input_capacity: u128::MAX,
                marginal_rate_num: u128::from(reserve_out).checked_mul(keep)?,
                marginal_rate_den: u128::from(reserve_in).checked_mul(den)?,
                virtual_input_reserve_num: virtual_in / g,
                virtual_input_reserve_den: keep / g,
            }],
            monotone_concave: true,
            complete: true,
        })
    }

    fn program_id(&self) -> Pubkey {
        self.program_id
    }

    fn verification_status(&self) -> AdapterVerificationStatus {
        VERIFICATION_STATUS
    }

    fn mechanism(&self, _pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
        PoolMechanism::ConstantProduct
    }

    fn pool_mints(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<TokenPair> {
        let state = self.decode_pool_snapshot(view.require(pool)?)?;
        Ok(TokenPair {
            x: state.coin_vault_mint,
            y: state.pc_vault_mint,
        })
    }

    fn mint_identity(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        mint: &Pubkey,
    ) -> ArbResult<MintIdentity> {
        let state = self.decode_pool_snapshot(view.require(pool)?)?;
        if state.coin_vault_mint != *mint && state.pc_vault_mint != *mint {
            return Err(ArbError::Routing(format!(
                "pool {pool}: mint {mint} is neither coin nor pc mint"
            )));
        }
        let snap = view.require(mint)?;
        if snap.owner != SPL_TOKEN_PROGRAM_ID {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "mint {mint} is owned by {}; AMM v4 adapter requires classic SPL mints",
                snap.owner
            ))));
        }
        Ok(MintIdentity {
            token_program: snap.owner,
            decimals: spl_mint_decimals(&snap.data)?,
        })
    }

    fn discover_account_keys(
        &self,
        pool: &Pubkey,
        bootstrap: &SnapshotView,
        _swap_for_y: SwapForY,
    ) -> ArbResult<DiscoveredKeys> {
        let state = self.decode_pool_snapshot(bootstrap.require(pool)?)?;
        Ok(DiscoveredKeys {
            required: Self::required_account_list(pool, &state),
            optional: Vec::new(),
        })
    }

    fn quote_exact_in(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        amount_in: u64,
        swap_for_y: SwapForY,
    ) -> ArbResult<ProtocolQuote> {
        if amount_in == 0 {
            return Err(ArbError::Protocol("amount_in is zero".into()));
        }
        let ctx = self.load_quote_context(pool, view)?;
        let state = &ctx.state;
        let (in_reserve, out_reserve) = if swap_for_y.0 {
            (ctx.coin_reserve, ctx.pc_reserve)
        } else {
            (ctx.pc_reserve, ctx.coin_reserve)
        };
        let (input_mint, _output_mint) = if swap_for_y.0 {
            (state.coin_vault_mint, state.pc_vault_mint)
        } else {
            (state.pc_vault_mint, state.coin_vault_mint)
        };
        if in_reserve == 0 || out_reserve == 0 {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: AMM v4 reserve is zero (in {in_reserve}, out {out_reserve})"
            ))));
        }
        // Gross swap fee: ceil(amount_in * swap_fee_num / swap_fee_den)
        // (processor `checked_ceil_div`, simple ceiling).
        let fee_gross = (u128::from(amount_in) * u128::from(state.swap_fee_numerator))
            .checked_div(u128::from(state.swap_fee_denominator))
            .ok_or_else(|| ArbError::Protocol("AMM v4 fee division by zero".into()))?;
        let fee_gross = if u128::from(amount_in) * u128::from(state.swap_fee_numerator)
            % u128::from(state.swap_fee_denominator)
            == 0
        {
            fee_gross
        } else {
            fee_gross + 1
        };
        let fee_gross = u64::try_from(fee_gross)
            .map_err(|_| ArbError::Protocol("AMM v4 fee exceeds u64".into()))?;
        let after_fee = amount_in
            .checked_sub(fee_gross)
            .ok_or_else(|| ArbError::Protocol("AMM v4 fee exceeds input".into()))?;
        // amount_out = floor(out_reserve * after_fee / (in_reserve + after_fee))
        let numerator = u128::from(out_reserve) * u128::from(after_fee);
        let denominator = u128::from(in_reserve) + u128::from(after_fee);
        let amount_out = u64::try_from(numerator / denominator)
            .map_err(|_| ArbError::Protocol("AMM v4 output exceeds u64".into()))?;
        if amount_out == 0 {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: swap rounds to zero output"
            ))));
        }
        if amount_out >= out_reserve {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: AMM v4 out amount {amount_out} reaches reserve {out_reserve}"
            ))));
        }
        // Protocol (PnL) share of the gross fee, floor-divided exactly as
        // `calc_take_pnl` divides its delta amounts. Diagnostic allocation:
        // already inside the output math, never subtracted again.
        let protocol_fee = u64::try_from(
            (u128::from(fee_gross) * u128::from(state.pnl_numerator))
                / u128::from(state.pnl_denominator),
        )
        .map_err(|_| ArbError::Protocol("AMM v4 protocol fee exceeds u64".into()))?;
        let lp_fee = fee_gross
            .checked_sub(protocol_fee)
            .ok_or_else(|| ArbError::Protocol("AMM v4 fee split underflow".into()))?;

        let execution_price_x64 =
            arb_math::mul_div_floor(u128::from(amount_out), 1u128 << 64, u128::from(amount_in))
                .ok();
        let spot_price_x64 =
            arb_math::mul_div_floor(u128::from(out_reserve), 1u128 << 64, u128::from(in_reserve))
                .ok();
        // Pure fee-excluded reserve spot move (aligned with CPMM, DAMM v2, and Pump).
        let price_impact_bps = in_reserve
            .checked_add(after_fee)
            .zip(out_reserve.checked_sub(amount_out))
            .and_then(|(new_in, new_out)| {
                let post_spot_x64 =
                    arb_math::price_x64_from_ratio(u128::from(new_out), u128::from(new_in))?;
                arb_math::price_impact_bps_from_prices(post_spot_x64, spot_price_x64?)
            });
        if price_impact_bps.is_none() || execution_price_x64.is_none() {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: AMM v4 quote could not measure execution price or impact"
            ))));
        }
        let required_accounts = Self::required_account_list(pool, state);
        let snapshot_refs: Vec<&AccountSnapshot> = required_accounts
            .iter()
            .map(|key| view.require(key))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ProtocolQuote {
            amount_out,
            consumed_input: amount_in,
            fee: lp_fee,
            fee_mint: input_mint,
            protocol_fee,
            creator_fee: 0,
            creator_fee_mint: input_mint,
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            execution_price_x64,
            spot_price_x64,
            price_impact_bps,
            next_initialized_tick: None,
            swap_for_y,
            end_bin: None,
            traversed_aux_accounts: Vec::new(),
            required_accounts,
            provenance: QuoteProvenance::from_snapshots(&view.clock, now_unix_ns(), snapshot_refs),
        })
    }

    fn depth_profile(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<PoolDepth> {
        if view.coherent(self.max_slot_skew).is_err() {
            return None;
        }
        let state = self.decode_pool_snapshot(view.get(pool)?).ok()?;
        let coin_amount = token_account_amount(
            view.get(&state.coin_vault)?,
            &state.coin_vault_mint,
            &self.authority,
            "coin vault",
        )
        .ok()?;
        let pc_amount = token_account_amount(
            view.get(&state.pc_vault)?,
            &state.pc_vault_mint,
            &self.authority,
            "pc vault",
        )
        .ok()?;
        let coin_reserve = coin_amount.checked_sub(state.need_take_pnl_coin)?;
        let pc_reserve = pc_amount.checked_sub(state.need_take_pnl_pc)?;
        let (input, output) = if swap_for_y.0 {
            (coin_reserve, pc_reserve)
        } else {
            (pc_reserve, coin_reserve)
        };
        if input == 0 || output == 0 {
            return None;
        }
        Some(PoolDepth {
            absorbable_input: u128::from(input),
            marginal_rate: (u128::from(output), u128::from(input)),
            first_step_depth: 0,
            step_bps: 25,
        })
    }

    fn depth_boundaries(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<Vec<DepthBoundary>> {
        let depth = self.depth_profile(pool, view, swap_for_y)?;
        let input = u64::try_from(depth.absorbable_input).ok()?;
        if input == 0 {
            return None;
        }
        let quote = self.quote_exact_in(pool, view, input, swap_for_y).ok()?;
        let (rate_num, rate_den) = depth.rate()?;
        Some(vec![DepthBoundary {
            cumulative_input: u128::from(input),
            segment_input: u128::from(input),
            segment_output: u128::from(quote.amount_out),
            marginal_rate: (rate_num, rate_den),
        }])
    }

    fn build_swap_instruction(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        quote: &ProtocolQuote,
        min_amount_out: u64,
        user: &Pubkey,
        user_token_in: &Pubkey,
        user_token_out: &Pubkey,
    ) -> ArbResult<Instruction> {
        let amount_in = quote.consumed_input;
        if amount_in == 0 {
            return Err(ArbError::Protocol("quote consumed_input is zero".into()));
        }
        view.coherent(self.max_slot_skew)?;
        let mut current_digests: Vec<(Pubkey, u64)> = quote
            .required_accounts
            .iter()
            .map(|key| view.require(key).map(|s| (s.pubkey, s.data_digest())))
            .collect::<Result<Vec<_>, _>>()?;
        current_digests.sort_unstable();
        if current_digests != quote.provenance.account_digests {
            return Err(ArbError::Protocol(
                "quote provenance drifted from current snapshot state; re-quote required".into(),
            ));
        }
        let state = self.decode_pool_snapshot(view.require(pool)?)?;
        if !quote.required_accounts.iter().any(|key| key == pool) {
            return Err(ArbError::Protocol(
                "quote was not produced for this pool".into(),
            ));
        }
        // The processor derives the authority from `amm.nonce` via
        // create_program_address; require the canonical PDA bump to match.
        let (authority, bump) = Pubkey::find_program_address(&[AUTHORITY_SEED], &self.program_id);
        if authority != self.authority || u64::from(bump) != state.nonce {
            return Err(ArbError::Protocol(format!(
                "pool {pool}: AMM v4 authority/nonce mismatch (bump {bump} != nonce {})",
                state.nonce
            )));
        }
        // `SwapBaseInV2` 8-account layout (instruction.rs::swap_base_in_v2).
        let accounts = vec![
            AccountMeta::new_readonly(SPL_TOKEN_PROGRAM_ID, false),
            AccountMeta::new(*pool, false),
            AccountMeta::new_readonly(authority, false),
            AccountMeta::new(state.coin_vault, false),
            AccountMeta::new(state.pc_vault, false),
            AccountMeta::new(*user_token_in, false),
            AccountMeta::new(*user_token_out, false),
            AccountMeta::new_readonly(*user, true),
        ];
        let mut data = Vec::with_capacity(1 + 16);
        data.push(SWAP_BASE_IN_V2_TAG);
        data.extend_from_slice(&amount_in.to_le_bytes());
        data.extend_from_slice(&min_amount_out.to_le_bytes());
        Ok(Instruction {
            program_id: self.program_id,
            accounts,
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::{ClockContext, ProviderId, Slot, UnixTimestampNs, WriteVersion};
    use std::collections::HashMap;
    use std::sync::Arc;

    const NOW: i64 = 1_700_000_000;

    fn snap(pubkey: Pubkey, owner: Pubkey, data: Vec<u8>) -> (Pubkey, AccountSnapshot) {
        (
            pubkey,
            AccountSnapshot {
                pubkey,
                owner,
                data: Arc::from(data),
                slot: Slot(100),
                write_version: WriteVersion(1),
                provider: ProviderId::new("test"),
                received_at_ns: UnixTimestampNs(0),
            },
        )
    }

    fn put_u64(data: &mut [u8], offset: usize, v: u64) {
        data[offset..offset + 8].copy_from_slice(&v.to_le_bytes());
    }

    fn put_pubkey(data: &mut [u8], offset: usize, k: &Pubkey) {
        data[offset..offset + 32].copy_from_slice(k.as_ref());
    }

    #[allow(clippy::too_many_arguments)]
    fn amm_bytes(
        coin_mint: &Pubkey,
        pc_mint: &Pubkey,
        coin_vault: &Pubkey,
        pc_vault: &Pubkey,
        status: u64,
        nonce: u64,
        need_coin: u64,
        need_pc: u64,
        open_time: u64,
    ) -> Vec<u8> {
        let mut data = vec![0u8; AMM_INFO_LEN];
        put_u64(&mut data, 0, status);
        put_u64(&mut data, 8, nonce);
        // Fees: min_separate 5/10000, trade 25/10000, pnl 12/100, swap 25/10000.
        put_u64(&mut data, 128, 5);
        put_u64(&mut data, 136, 10_000);
        put_u64(&mut data, 144, 25);
        put_u64(&mut data, 152, 10_000);
        put_u64(&mut data, 160, 12);
        put_u64(&mut data, 168, 100);
        put_u64(&mut data, 176, 25);
        put_u64(&mut data, 184, 10_000);
        put_u64(&mut data, 192, need_coin);
        put_u64(&mut data, 200, need_pc);
        put_u64(&mut data, 224, open_time);
        put_pubkey(&mut data, 336, coin_vault);
        put_pubkey(&mut data, 368, pc_vault);
        put_pubkey(&mut data, 400, coin_mint);
        put_pubkey(&mut data, 432, pc_mint);
        data
    }

    fn token_account_bytes(mint: &Pubkey, amount: u64, authority: &Pubkey) -> Vec<u8> {
        let mut data = vec![0u8; 165];
        put_pubkey(&mut data, 0, mint);
        // Phase 21 P1-8: vault hygiene now requires the AMM authority PDA
        // at offset 32 and Initialized state (byte 108 == 1).
        put_pubkey(&mut data, 32, authority);
        put_u64(&mut data, 64, amount);
        data[108] = 1;
        data
    }

    fn mint_bytes() -> Vec<u8> {
        let mut data = vec![0u8; 82];
        put_u64(&mut data, 36, 1_000_000_000_000);
        data[44] = 6;
        data[45] = 1;
        data
    }

    struct Fixture {
        adapter: AmmV4Adapter,
        pool: Pubkey,
        coin: Pubkey,
        pc: Pubkey,
        entries: Vec<(Pubkey, AccountSnapshot)>,
    }

    /// Coin vault 1,000,000 with 10,000 accrued PnL (reserve 990,000);
    /// pc vault 2,000,000 with 20,000 accrued (reserve 1,980,000).
    /// Authority bump is read from the canonical derivation so the
    /// instruction builder's nonce check passes.
    fn fixture(status: u64, open_time: u64) -> Fixture {
        let adapter = AmmV4Adapter::mainnet(0);
        let (_, bump) = Pubkey::find_program_address(&[AUTHORITY_SEED], &AMM_V4_PROGRAM_ID);
        let pool = Pubkey::new_unique();
        let coin = Pubkey::new_unique();
        let pc = Pubkey::new_unique();
        let coin_vault = Pubkey::new_unique();
        let pc_vault = Pubkey::new_unique();
        let entries = vec![
            snap(
                pool,
                AMM_V4_PROGRAM_ID,
                amm_bytes(
                    &coin,
                    &pc,
                    &coin_vault,
                    &pc_vault,
                    status,
                    u64::from(bump),
                    10_000,
                    20_000,
                    open_time,
                ),
            ),
            snap(coin, SPL_TOKEN_PROGRAM_ID, mint_bytes()),
            snap(pc, SPL_TOKEN_PROGRAM_ID, mint_bytes()),
            snap(
                coin_vault,
                SPL_TOKEN_PROGRAM_ID,
                token_account_bytes(&coin, 1_000_000, &adapter.authority),
            ),
            snap(
                pc_vault,
                SPL_TOKEN_PROGRAM_ID,
                token_account_bytes(&pc, 2_000_000, &adapter.authority),
            ),
        ];
        Fixture {
            adapter,
            pool,
            coin,
            pc,
            entries,
        }
    }

    fn view_of(entries: Vec<(Pubkey, AccountSnapshot)>) -> SnapshotView {
        SnapshotView::new(
            ClockContext {
                slot: Slot(100),
                epoch: 0,
                unix_timestamp: NOW,
            },
            entries.into_iter().collect::<HashMap<_, _>>(),
        )
    }

    #[test]
    fn decode_offsets_and_fee_validation() {
        let coin = Pubkey::new_unique();
        let pc = Pubkey::new_unique();
        let coin_vault = Pubkey::new_unique();
        let pc_vault = Pubkey::new_unique();
        let data = amm_bytes(
            &coin,
            &pc,
            &coin_vault,
            &pc_vault,
            6,
            254,
            10_000,
            20_000,
            123,
        );
        let state = decode_amm_info(&data).unwrap();
        assert_eq!(state.coin_vault_mint, coin);
        assert_eq!(state.pc_vault_mint, pc);
        assert_eq!(state.swap_fee_numerator, 25);
        assert_eq!(state.pnl_denominator, 100);
        assert_eq!(state.need_take_pnl_coin, 10_000);
        assert_eq!(state.pool_open_time, 123);
        // Wrong size rejects (load_checked parity).
        assert!(decode_amm_info(&data[..751]).is_err());
    }

    #[test]
    fn quote_coin_to_pc_matches_python_port() {
        let fx = fixture(STATUS_SWAP_ONLY, 0);
        let view = view_of(fx.entries);
        let quote = fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 10_000, SwapForY::X_TO_Y)
            .expect("coin->pc quote");
        // fee=ceil(10000*25/10000)=25, after=9975,
        // out=floor(1_980_000*9975/999_975)=19_750; protocol=floor(25*12/100)=3.
        assert_eq!(quote.amount_out, 19_750);
        assert_eq!(quote.consumed_input, 10_000);
        assert_eq!(quote.protocol_fee, 3);
        assert_eq!(quote.fee, 22);
        assert_eq!(quote.fee_mint, fx.coin);
        // Pure fee-excluded spot move: pre=1_980_000/990_000, post=1_960_250/999_975 -> 198 bps floor.
        assert_eq!(quote.price_impact_bps, Some(198));
        quote
            .validate_exact_in(10_000, &fx.coin, &fx.pc, SwapForY::X_TO_Y)
            .expect("shared exact-in validation");
    }

    #[test]
    fn quote_pc_to_coin_matches_python_port() {
        let fx = fixture(STATUS_SWAP_ONLY, 0);
        let view = view_of(fx.entries);
        let quote = fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 10_000, SwapForY::Y_TO_X)
            .expect("pc->coin quote");
        assert_eq!(quote.amount_out, 4_962);
        assert_eq!(quote.fee_mint, fx.pc);
        quote
            .validate_exact_in(10_000, &fx.pc, &fx.coin, SwapForY::Y_TO_X)
            .expect("shared exact-in validation");
    }

    #[test]
    fn tiny_input_fee_rounds_up_to_one() {
        let fx = fixture(STATUS_SWAP_ONLY, 0);
        let view = view_of(fx.entries);
        let quote = fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 3, SwapForY::X_TO_Y)
            .expect("tiny quote");
        // fee=ceil(3*25/10000)=1, after=2, out=floor(1_980_000*2/990_002)=3,
        // protocol=floor(1*12/100)=0, lp fee=1.
        assert_eq!(quote.amount_out, 3);
        assert_eq!(quote.fee, 1);
        assert_eq!(quote.protocol_fee, 0);
        // Fee is 33.3% (1 of 3 raw units), but pure curve spot move on 2 units is 0 bps.
        assert_eq!(quote.price_impact_bps, Some(0));
    }

    #[test]
    fn phase21_vault_wrong_authority_and_frozen_state_reject() {
        // Phase 21 P1-8 regression: a vault whose authority is not the AMM
        // authority PDA, or whose account state is Frozen, must never
        // contribute a reserve amount to a quote.
        let fx = fixture(STATUS_SWAP_ONLY, 0);
        let mut entries = fx.entries.clone();
        entries[3].1.data = Arc::from(token_account_bytes(
            &fx.coin,
            1_000_000,
            &Pubkey::new_unique(),
        ));
        let view = view_of(entries);
        let err = fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 10_000, SwapForY::X_TO_Y)
            .expect_err("wrong vault authority must reject");
        assert!(err.to_string().contains("authority"), "unexpected: {err}");

        let fx = fixture(STATUS_SWAP_ONLY, 0);
        let mut entries = fx.entries.clone();
        let mut frozen = token_account_bytes(&fx.coin, 1_000_000, &fx.adapter.authority);
        frozen[108] = 2; // Frozen
        entries[3].1.data = Arc::from(frozen);
        let view = view_of(entries);
        let err = fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 10_000, SwapForY::X_TO_Y)
            .expect_err("frozen vault must reject");
        assert!(err.to_string().contains("Initialized"), "unexpected: {err}");
    }

    #[test]
    fn disabled_and_early_waiting_pools_reject() {
        let fx = fixture(2, 0); // Disabled
        let view = view_of(fx.entries.clone());
        assert!(fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 10_000, SwapForY::X_TO_Y)
            .is_err());
        let fx = fixture(STATUS_WAITING_TRADE, NOW as u64 + 1_000);
        let view = view_of(fx.entries);
        let err = fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 10_000, SwapForY::X_TO_Y)
            .expect_err("pre-open waiting pool must reject");
        assert!(err.to_string().contains("open time"), "{err}");
    }

    #[test]
    fn build_swap_base_in_v2_layout() {
        let fx = fixture(STATUS_SWAP_ONLY, 0);
        let view = view_of(fx.entries);
        let quote = fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 10_000, SwapForY::X_TO_Y)
            .unwrap();
        let user = Pubkey::new_unique();
        let ix = fx
            .adapter
            .build_swap_instruction(
                &fx.pool,
                &view,
                &quote,
                19_000,
                &user,
                &Pubkey::new_unique(),
                &Pubkey::new_unique(),
            )
            .expect("swap ix");
        assert_eq!(ix.program_id, AMM_V4_PROGRAM_ID);
        assert_eq!(ix.accounts.len(), 8);
        assert_eq!(ix.accounts[0].pubkey, SPL_TOKEN_PROGRAM_ID);
        assert_eq!(ix.accounts[1].pubkey, fx.pool);
        assert_eq!(ix.accounts[2].pubkey, fx.adapter.authority);
        assert!(ix.accounts[7].is_signer);
        assert_eq!(ix.accounts[7].pubkey, user);
        assert_eq!(ix.data[0], SWAP_BASE_IN_V2_TAG);
        assert_eq!(
            u64::from_le_bytes(ix.data[1..9].try_into().unwrap()),
            10_000
        );
        assert_eq!(
            u64::from_le_bytes(ix.data[9..17].try_into().unwrap()),
            19_000
        );
    }
}
