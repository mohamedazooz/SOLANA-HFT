//! Core value types for the two-stage pool filter.
//!
//! All amounts are raw integer token units; all fees are integer `u32`
//! parts-per-million (`1_000_000 = 100%`) or basis points for Token-2022
//! transfer fees (converted at the use site). No floating point anywhere.

use solana_pubkey::Pubkey;

/// Parts-per-million denominator: `1_000_000 = 100%`.
pub const PPM_ONE: u32 = 1_000_000;
/// Basis-points denominator: `10_000 = 100%`.
pub const BPS_ONE: u32 = 10_000;
/// Q64.64 one, for spot-price products.
pub const Q64_ONE: u128 = 1u128 << 64;

/// Every typed rejection from either gate. One variant per
/// [`crate::metrics::FilterMetrics`] counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RejectReason {
    /// Pool lifecycle is not `Active` (uninitialized/paused/disabled/migrating).
    PoolNotActive,
    /// A required input is structurally invalid (zero fee denominator,
    /// hops out of range, non-cycle route, repeated pool, arithmetic overflow).
    InvalidRoute,
    /// Borrow mint has no allowlisted, active Kamino reserve with flash enabled.
    NoKaminoReserve,
    /// Kamino reserve is present but unusable (paused/emergency/disabled sentinel).
    KaminoReserveInactive,
    /// Kamino fee ppm exceeds 100% or is otherwise unmodelable.
    KaminoFeeInvalid,
    /// Candidate loan exceeds (or cannot fit under) the Kamino liquidity cap.
    KaminoLiquidityCap,
    /// Mint is not on the quote/borrow allowlist.
    MintNotAllowlisted,
    /// Mint failed Token-2022 safety (hook/delegate/non-transferable/frozen/paused).
    MintUnsafe,
    /// Mint carries an unknown (potentially mandatory) TLV extension.
    UnknownTokenExtension,
    /// Freeze authority is active and config rejects it.
    FreezeAuthorityActive,
    /// Mint account is uninitialized or of a wrong token program.
    MintUninitialized,
    /// Curve classification fields are inconsistent (e.g. CLMM without tick spacing).
    CurveMismatch,
    /// WebSocket heartbeat silence exceeded `max_ws_silence_ms`.
    WsStale,
    /// A leg slot is missing or older than `max_slot_lag`.
    StaleLeg,
    /// Cross-leg slot spread exceeded `max_leg_slot_skew`.
    LegSlotSkew,
    /// A leg was marked Dirty after disconnect/reconnect and not yet refreshed.
    DirtyAfterReconnect,
    /// Leg index not registered in the snapshot.
    LegNotRegistered,
    /// Raw spot product after proportional fees does not strictly exceed 1.0.
    SpotSpreadTooThin,
    /// Effective (active ±N / reserve) depth below `min_depth_multiplier` requirement.
    InsufficientActiveDepth,
    /// StableSwap vault imbalance exceeded `max_imbalance_bps`.
    StableImbalance,
    /// Serialized Transaction v1 estimate exceeded `max_tx_bytes`.
    TxV1BytesExceeded,
    /// More deduplicated static keys than the v1 inline-address limit (64).
    TooManyStaticAccounts,
    /// Worst-case CU estimate exceeded `max_cu`.
    CuBudgetExceeded,
    /// Arithmetic overflowed a checked intermediate.
    ArithmeticOverflow,
    /// `quote_fn` returned `None` (no quote at the candidate size).
    QuoteUnavailable,
    /// Net profit after all costs and buffers is at/below the required buffer.
    ProfitBufferNotMet,
    /// Lamport costs cannot be converted to borrow-mint raw units (no rate).
    CostConversionUnavailable,
}

impl RejectReason {
    /// Stable snake_case code for metrics/logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PoolNotActive => "pool_not_active",
            Self::InvalidRoute => "invalid_route",
            Self::NoKaminoReserve => "no_kamino_reserve",
            Self::KaminoReserveInactive => "kamino_reserve_inactive",
            Self::KaminoFeeInvalid => "kamino_fee_invalid",
            Self::KaminoLiquidityCap => "kamino_liquidity_cap",
            Self::MintNotAllowlisted => "mint_not_allowlisted",
            Self::MintUnsafe => "mint_unsafe",
            Self::UnknownTokenExtension => "unknown_token_extension",
            Self::FreezeAuthorityActive => "freeze_authority_active",
            Self::MintUninitialized => "mint_uninitialized",
            Self::CurveMismatch => "curve_mismatch",
            Self::WsStale => "ws_stale",
            Self::StaleLeg => "stale_leg",
            Self::LegSlotSkew => "leg_slot_skew",
            Self::DirtyAfterReconnect => "dirty_after_reconnect",
            Self::LegNotRegistered => "leg_not_registered",
            Self::SpotSpreadTooThin => "spot_spread_too_thin",
            Self::InsufficientActiveDepth => "insufficient_active_depth",
            Self::StableImbalance => "stable_imbalance",
            Self::TxV1BytesExceeded => "tx_v1_bytes_exceeded",
            Self::TooManyStaticAccounts => "too_many_static_accounts",
            Self::CuBudgetExceeded => "cu_budget_exceeded",
            Self::ArithmeticOverflow => "arithmetic_overflow",
            Self::QuoteUnavailable => "quote_unavailable",
            Self::ProfitBufferNotMet => "profit_buffer_not_met",
            Self::CostConversionUnavailable => "cost_conversion_unavailable",
        }
    }

    /// All variants, for zero-initializing metric counter arrays.
    pub const ALL: [RejectReason; 27] = [
        RejectReason::PoolNotActive,
        RejectReason::InvalidRoute,
        RejectReason::NoKaminoReserve,
        RejectReason::KaminoReserveInactive,
        RejectReason::KaminoFeeInvalid,
        RejectReason::KaminoLiquidityCap,
        RejectReason::MintNotAllowlisted,
        RejectReason::MintUnsafe,
        RejectReason::UnknownTokenExtension,
        RejectReason::FreezeAuthorityActive,
        RejectReason::MintUninitialized,
        RejectReason::CurveMismatch,
        RejectReason::WsStale,
        RejectReason::StaleLeg,
        RejectReason::LegSlotSkew,
        RejectReason::DirtyAfterReconnect,
        RejectReason::LegNotRegistered,
        RejectReason::SpotSpreadTooThin,
        RejectReason::InsufficientActiveDepth,
        RejectReason::StableImbalance,
        RejectReason::TxV1BytesExceeded,
        RejectReason::TooManyStaticAccounts,
        RejectReason::CuBudgetExceeded,
        RejectReason::ArithmeticOverflow,
        RejectReason::QuoteUnavailable,
        RejectReason::ProfitBufferNotMet,
        RejectReason::CostConversionUnavailable,
    ];

    /// Dense counter index (`as_str` is for logs; this is for arrays).
    pub const fn index(self) -> usize {
        match self {
            Self::PoolNotActive => 0,
            Self::InvalidRoute => 1,
            Self::NoKaminoReserve => 2,
            Self::KaminoReserveInactive => 3,
            Self::KaminoFeeInvalid => 4,
            Self::KaminoLiquidityCap => 5,
            Self::MintNotAllowlisted => 6,
            Self::MintUnsafe => 7,
            Self::UnknownTokenExtension => 8,
            Self::FreezeAuthorityActive => 9,
            Self::MintUninitialized => 10,
            Self::CurveMismatch => 11,
            Self::WsStale => 12,
            Self::StaleLeg => 13,
            Self::LegSlotSkew => 14,
            Self::DirtyAfterReconnect => 15,
            Self::LegNotRegistered => 16,
            Self::SpotSpreadTooThin => 17,
            Self::InsufficientActiveDepth => 18,
            Self::StableImbalance => 19,
            Self::TxV1BytesExceeded => 20,
            Self::TooManyStaticAccounts => 21,
            Self::CuBudgetExceeded => 22,
            Self::ArithmeticOverflow => 23,
            Self::QuoteUnavailable => 24,
            Self::ProfitBufferNotMet => 25,
            Self::CostConversionUnavailable => 26,
        }
    }
}

/// Pool lifecycle as classified by the (background) discovery/decode layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolLifecycle {
    /// Initialized, enabled, not paused, not migrating.
    Active,
    /// Account exists but is not initialized.
    Uninitialized,
    /// Trading paused by pool governance/config.
    Paused,
    /// Disabled by governance/config.
    Disabled,
    /// Mid-migration (e.g. bonding curve -> PumpSwap/Raydium graduation).
    Migrating,
}

/// Unified curve classification. DLMM is classic `lb_clmm` bins only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurveKind {
    /// Constant-product AMM (Raydium CPMM, PumpSwap, DAMM v1).
    ConstantProduct,
    /// Concentrated liquidity ticks (Raydium CLMM, Orca Whirlpool).
    Clmm,
    /// Meteora DLMM (`lb_clmm` bin ladder).
    Dlmm,
    /// StableSwap / tight-stable curve (incl. Raydium Stable).
    StableSwap,
    /// Raydium AMM v4 (constant-product lineage, distinct program/layout).
    AmmV4,
    /// Meteora DAMM v1 (dynamic AMM v1).
    DammV1,
    /// Meteora DAMM v2 (`cp-amm`; dynamic fees — `fee_ppm` is the live snapshot).
    DammV2,
    /// Meteora DLMM Pro (tick-based concentrated liquidity, *not* `lb_clmm` bins).
    DlmmPro,
}

/// Background-supplied pool metadata (decoded off the hot path).
#[derive(Debug, Clone, Copy)]
pub struct PoolMeta {
    /// Pool account address.
    pub pubkey: Pubkey,
    /// Pool mint X (canonical first side).
    pub mint_x: Pubkey,
    /// Pool mint Y (canonical second side).
    pub mint_y: Pubkey,
    /// Lifecycle state.
    pub lifecycle: PoolLifecycle,
    /// Curve classification.
    pub curve: CurveKind,
    /// Owning venue when classified by discovery (`None` = unclassified).
    pub venue: Option<crate::majors::Venue>,
    /// Venue fee in ppm (base fee; CLMM fee tier / DLMM base fee).
    pub fee_ppm: u32,
    /// CLMM tick spacing; required iff `curve == Clmm`.
    pub tick_spacing: Option<u32>,
    /// DLMM bin step (bps); required iff `curve == Dlmm`.
    pub bin_step: Option<u16>,
}

/// Exact Token-2022 transfer-fee schedule extracted at the current epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferFeeInfo {
    /// Fee in basis points effective at the evaluation epoch.
    pub current_bps: u16,
    /// Maximum fee (raw units) the mint may ever charge in one transfer.
    pub maximum_fee: u64,
}

/// Background-supplied mint metadata (decoded off the hot path).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MintMeta {
    /// Mint address.
    pub pubkey: Pubkey,
    /// Decimals (informational; raw-unit math does not rescale by it).
    pub decimals: u8,
    /// Owning token program (classic SPL Token or Token-2022).
    pub token_program: Pubkey,
    /// Mint account is initialized.
    pub is_initialized: bool,
    /// Current/peak Token-2022 transfer fee, if the extension is present.
    pub transfer_fee: Option<TransferFeeInfo>,
    /// A TransferHook with an active program (or a still-set authority).
    pub has_active_transfer_hook: bool,
    /// A PermanentDelegate with a delegate set.
    pub has_permanent_delegate: bool,
    /// Non-transferable mint extension present.
    pub is_non_transferable: bool,
    /// `DefaultAccountState::Frozen` on the mint.
    pub default_account_frozen: bool,
    /// Mint is paused via the Pausable extension.
    pub is_paused: bool,
    /// Freeze authority is set (active).
    pub has_freeze_authority: bool,
}

/// Kamino reserve metadata, decoded from the reserve account (background).
#[derive(Debug, Clone, Copy)]
pub struct KaminoReserveMeta {
    /// Reserve account address.
    pub reserve: Pubkey,
    /// Liquidity mint of the reserve.
    pub mint: Pubkey,
    /// Reserve status is Active (not paused/emergency/other).
    pub is_active: bool,
    /// Flash loans enabled (fee field is not the `u64::MAX` sentinel).
    pub flash_enabled: bool,
    /// Flash-loan fee in ppm, derived conservatively (ceil) from the
    /// reserve's SF60 `flash_loan_fee_sf`; never a hardcoded constant.
    pub flash_fee_ppm: u32,
    /// Live `available_amount` (supply vault amount available to borrow).
    pub available_amount: u64,
}

/// Output of the static gate: everything the hot gate needs per pool leg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticPoolProfile {
    /// Pool address.
    pub pool: Pubkey,
    /// Mint X.
    pub mint_x: Pubkey,
    /// Mint Y.
    pub mint_y: Pubkey,
    /// Curve classification.
    pub curve: CurveKind,
    /// Owning venue carried from discovery (`None` = unclassified).
    pub venue: Option<crate::majors::Venue>,
    /// Venue fee in ppm.
    pub fee_ppm: u32,
    /// Transfer fee (bps) charged when `mint_x` is transferred, if any.
    pub transfer_fee_x_bps: u16,
    /// Transfer fee (bps) charged when `mint_y` is transferred, if any.
    pub transfer_fee_y_bps: u16,
    /// Maximum transfer fee (raw units of `mint_x`) per transfer (`u64::MAX` = uncapped).
    pub transfer_fee_x_max: u64,
    /// Maximum transfer fee (raw units of `mint_y`) per transfer (`u64::MAX` = uncapped).
    pub transfer_fee_y_max: u64,
    /// CLMM tick spacing, when applicable.
    pub tick_spacing: Option<u32>,
    /// DLMM bin step, when applicable.
    pub bin_step: Option<u16>,
}

impl StaticPoolProfile {
    /// Transfer-fee bps for a side mint; `None` if the mint is not in the pool.
    pub fn transfer_fee_bps_for(&self, mint: &Pubkey) -> Option<u16> {
        if *mint == self.mint_x {
            Some(self.transfer_fee_x_bps)
        } else if *mint == self.mint_y {
            Some(self.transfer_fee_y_bps)
        } else {
            None
        }
    }

    /// Full transfer-fee schedule (`current_bps` and `maximum_fee`) for a side
    /// mint; `None` if the mint is not in the pool.
    pub fn transfer_fee_info_for(&self, mint: &Pubkey) -> Option<TransferFeeInfo> {
        if *mint == self.mint_x {
            Some(TransferFeeInfo {
                current_bps: self.transfer_fee_x_bps,
                maximum_fee: self.transfer_fee_x_max,
            })
        } else if *mint == self.mint_y {
            Some(TransferFeeInfo {
                current_bps: self.transfer_fee_y_bps,
                maximum_fee: self.transfer_fee_y_max,
            })
        } else {
            None
        }
    }
}

/// One leg of a candidate route (hot-path view; borrows static profiles).
#[derive(Debug, Clone, Copy)]
pub struct LegView<'a> {
    /// Static profile produced by the background gate.
    pub profile: &'a StaticPoolProfile,
    /// Input mint of this swap.
    pub input_mint: Pubkey,
    /// Output mint of this swap.
    pub output_mint: Pubkey,
    /// Index into [`crate::ws_adapter::MarketSnapshot`] slots for this pool.
    pub slot_index: usize,
    /// Marginal spot price, fee-exclusive: raw output per raw input scaled
    /// as `spot_num / spot_den` at zero trade size.
    pub spot_num: u128,
    /// Denominator of [`Self::spot_num`]; must be non-zero.
    pub spot_den: u128,
    /// Effective depth in raw units of the input mint:
    /// CP/AMMv4/DAMM/Stable = input-side vault balance; CLMM/DLMM/DLMM-Pro =
    /// liquidity in the active tick/bin plus `±N` adjacent initialized
    /// ticks/bins (caller supplied; total TVL must never be used here).
    pub effective_depth_in: u64,
    /// Output-side vault balance (StableSwap imbalance check; 0 = unused).
    pub vault_out: u64,
    /// Worst-case compute units for this swap leg (incl. tick/bin crossing).
    pub cu_cost: u32,
    /// Compiled-instruction data length in bytes for this swap.
    pub ix_data_len: u16,
    /// All static account pubkeys of this swap instruction (program,
    /// pool, vaults, tick/bin arrays, ...). Deduplicated by the hot gate.
    pub accounts: &'a [Pubkey],
}

/// A candidate multi-hop route view (hot-path; no allocation).
#[derive(Debug, Clone, Copy)]
pub struct RouteView<'a> {
    /// Borrow mint the cycle must start and end in.
    pub borrow_mint: Pubkey,
    /// Kamino reserve metadata for `borrow_mint` (live at evaluation).
    pub kamino: &'a KaminoReserveMeta,
    /// Swap legs in execution order.
    pub legs: &'a [LegView<'a>],
    /// Kamino borrow+repay static accounts (reserve, vaults, market,
    /// authority, mint, token programs, `Instructions` sysvar, user ATAs).
    pub kamino_accounts: &'a [Pubkey],
    /// Fee payer / signer pubkey.
    pub signer: Pubkey,
}

/// A route that passed the hot gate, with the evidence used to admit it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CandidateRoute {
    /// Borrow mint.
    pub borrow_mint: Pubkey,
    /// Number of hops.
    pub hop_count: usize,
    /// Candidate loan amount actually quoted (after Kamino cap).
    pub amount_in: u64,
    /// Raw output returned by `quote_fn` at `amount_in`.
    pub expected_out: u64,
    /// Kamino flash fee charged on `amount_in` (raw borrow-mint units).
    pub kamino_flash_fee: u64,
    /// Network + priority + Jito converted to borrow-mint raw units.
    pub lamport_costs_raw: u64,
    /// `expected_out - amount_in - kamino_fee - lamport_costs` (raw units).
    pub net_profit_raw: u64,
    /// Estimated serialized Transaction v1 size in bytes (no ALTs).
    pub tx_v1_bytes: u32,
    /// Worst-case CU estimate.
    pub estimated_cu: u32,
    /// Deduplicated static account count.
    pub static_account_count: usize,
}

/// Convert a Kamino SF60 flash fee (`2^60 = 100%`) to ppm, rounding up so
/// the modelled fee never understates the on-chain fee. `None` if the
/// rate exceeds 100% (incl. the `u64::MAX` disabled sentinel).
pub fn kamino_flash_fee_ppm_from_sf60(flash_loan_fee_sf: u64) -> Option<u32> {
    const SF_ONE: u128 = 1u128 << 60;
    if flash_loan_fee_sf == u64::MAX {
        return None;
    }
    let sf = u128::from(flash_loan_fee_sf);
    if sf > SF_ONE {
        return None;
    }
    let ppm = arb_math::mul_div_ceil(sf, u128::from(PPM_ONE), SF_ONE).ok()?;
    u32::try_from(ppm).ok()
}

/// Flash fee in raw units for `amount` at `fee_ppm`: `ceil(amount*ppm/1e6)`,
/// with the on-chain minimum of 1 unit when the rate is non-zero.
/// Returns `None` on overflow past `u64`.
pub fn flash_fee_raw(amount: u64, fee_ppm: u32) -> Option<u64> {
    if amount == 0 || fee_ppm == 0 {
        return Some(0);
    }
    let fee = arb_math::mul_div_ceil(u128::from(amount), u128::from(fee_ppm), u128::from(PPM_ONE))
        .ok()?;
    let fee = fee.max(1);
    u64::try_from(fee).ok()
}

/// Transfer fee in raw units for `amount` at `bps`, capped by `maximum_fee`
/// when a cap is known (`u64::MAX` = no effective cap). Floor rounding,
/// matching SPL Token-2022 `calculate_fee`.
pub fn transfer_fee_raw(amount: u64, bps: u16, maximum_fee: u64) -> u64 {
    // bps <= 10_000 by construction; saturate defensively without panic.
    let bps = u128::from(bps.min(BPS_ONE as u16));
    let raw = (u128::from(amount) * bps) / u128::from(BPS_ONE);
    let capped = raw.min(u128::from(maximum_fee));
    u64::try_from(capped).unwrap_or(u64::MAX)
}
