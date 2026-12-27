#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Protocol-agnostic DEX adapter surface.
//!
//! Contract (docs/06 + AGENTS.md):
//! - Adapters never open RPC/WebSocket connections; every account they need must
//!   already be present in the [`SnapshotView`] supplied by the ingestion layer.
//! - Every quote carries full provenance (slot, provider, account digests).
//! - Adapters reject explicitly when any required account or state is missing;
//!   they never substitute defaults for missing data.
//! - Instructions are built only from state that was quoted, never re-fetched.

mod router;

pub use router::MultiDexRouter;

use arb_errors::{ArbError, ArbResult, DecodeError};
use arb_types::{QuoteProvenance, SnapshotView, SwapForY, TokenPair};
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;

/// SPL Token and Token-2022 store mint decimals at this offset of the base mint.
pub const SPL_MINT_DECIMALS_OFFSET: usize = 44;

/// Token program and decimals of one mint, as one pool records them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MintIdentity {
    /// Token program that owns accounts of this mint, as recorded by the pool.
    pub token_program: Pubkey,
    /// Decimal places reported by the mint account.
    pub decimals: u8,
}

/// Read mint decimals from the base mint layout. Token-2022 keeps the same
/// prefix and appends TLV extensions after it.
pub fn spl_mint_decimals(data: &[u8]) -> ArbResult<u8> {
    data.get(SPL_MINT_DECIMALS_OFFSET)
        .copied()
        .ok_or(ArbError::Decode(DecodeError::TooShort {
            need: SPL_MINT_DECIMALS_OFFSET + 1,
            got: data.len(),
        }))
}

/// A protocol-native exact-in quote with complete accounting of what it consumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolQuote {
    /// Net output token units the swapper receives, after output-side
    /// protocol-native and Token-2022 transfer fees.
    pub amount_out: u64,
    /// Gross input token units debited from the swapper, including any
    /// input-side protocol-native and Token-2022 transfer fees.
    pub consumed_input: u64,
    /// Non-protocol portion of the swap fee, denominated in `fee_mint`.
    /// This may include LP/claiming, compounding, market-maker, and
    /// limit-order-maker shares, depending on the protocol. It is
    /// informational, not an extra debit. Zero means a known zero fee.
    /// Adapters must reject the quote when the fee cannot be determined.
    pub fee: u64,
    /// Mint in which the non-protocol and protocol/fund swap-fee shares
    /// are charged.
    pub fee_mint: Pubkey,
    /// Protocol/fund share of the gross trade fee, denominated in `fee_mint`.
    /// This is a subset of the gross trade fee, not an additional fee.
    pub protocol_fee: u64,
    /// Pool creator fee. Denominated in the mint identified by creator_fee_mint.
    /// Zero when the pool charges no creator fee; disjoint from the trade-fee split.
    /// Zero is a known absence, not an unknown-fee sentinel. Unknown creator
    /// fees must reject before a quote is emitted.
    pub creator_fee: u64,
    /// Mint in which the creator fee is charged (input or output).
    pub creator_fee_mint: Pubkey,
    /// True when the creator fee is charged on the output mint.
    pub creator_fee_on_output: bool,
    /// Token-2022 transfer fee withheld from the input transfer.
    /// Zero means the mint has no transfer fee, or a known zero epoch fee.
    /// Unknown mint extension state must reject.
    pub input_transfer_fee: u64,
    /// Token-2022 transfer fee withheld from the output transfer.
    /// Zero means the mint has no transfer fee, or a known zero epoch fee.
    /// Unknown mint extension state must reject.
    pub output_transfer_fee: u64,
    /// Raw output/input execution price encoded as Q64.64 when supported.
    pub execution_price_x64: Option<u128>,
    /// Pre-trade marginal output/input spot price in Q64.64, raw units.
    pub spot_price_x64: Option<u128>,
    /// Signed price impact in basis points when supported (diagnostic only).
    pub price_impact_bps: Option<i32>,
    /// First initialized tick selected by the quote walk when supported.
    pub next_initialized_tick: Option<i32>,
    /// Direction the quote was computed for; required to rebuild the exact
    /// account set of the matching swap instruction.
    pub swap_for_y: SwapForY,
    /// Pool-internal bin id the swap lands on, when the protocol exposes one.
    pub end_bin: Option<i32>,
    /// Auxiliary accounts the quote actually traversed (bin arrays, tick arrays).
    pub traversed_aux_accounts: Vec<Pubkey>,
    /// Every account that must be readable (and, where required, writable) for
    /// the matching swap instruction to reproduce this quote.
    pub required_accounts: Vec<Pubkey>,
    /// Slot/provider/digest provenance of the state this quote was computed from.
    pub provenance: QuoteProvenance,
}

impl ProtocolQuote {
    /// Gross input token units debited from the swapper, including fees.
    ///
    /// This deliberately does not claim to be the net amount credited to the
    /// pool: protocol swap fees may be collected on either side, depending on
    /// the adapter and pool mode. A generic net-input value requires an
    /// explicit adapter-computed fee-side contract.
    pub fn gross_input_debit(&self) -> u64 {
        self.consumed_input
    }

    /// Output before the output-side Token-2022 transfer fee is withheld:
    /// `amount_out + output_transfer_fee` (checked).
    ///
    /// This is the normalized `output_before_transfer_fee_raw` of
    /// `Solana-DeFi-Knowledge/03-ARBITRAGE-HFT/PROTOCOL-QUOTE-MATH.md`.
    /// It is *not* before protocol-native fees: a creator fee charged on the
    /// output (see [`Self::creator_fee_on_output`]) is already deducted by
    /// the adapter before the transfer fee is applied.
    pub fn output_before_output_transfer_fee(&self) -> Result<u64, arb_errors::MathError> {
        self.amount_out
            .checked_add(self.output_transfer_fee)
            .ok_or(arb_errors::MathError::AddOverflow)
    }

    /// Gross trade fee in `fee_mint`: non-protocol share plus its protocol
    /// subset, `fee + protocol_fee` (checked).
    ///
    /// `creator_fee` is deliberately excluded: it is disjoint from the
    /// trade-fee split and may be denominated in the input or the output
    /// mint (`creator_fee_mint`), so adding it here could mix mints. The
    /// result is an allocation total for reporting, never an extra debit on
    /// top of `consumed_input` / `amount_out`.
    pub fn gross_trade_fee(&self) -> Result<u64, arb_errors::MathError> {
        self.fee
            .checked_add(self.protocol_fee)
            .ok_or(arb_errors::MathError::AddOverflow)
    }

    /// Whether the trade fee is denominated in the input mint, i.e. charged
    /// on the input side, for a quote whose input mint is `input_mint`.
    ///
    /// Derived solely from `fee_mint` equality: adapters set `fee_mint` to
    /// the mint the fee is actually collected in (input mint for
    /// fee-on-input pools, output mint for fee-on-output pools). When the
    /// gross trade fee is zero this reports the denomination side only and
    /// carries no economic weight.
    pub fn fee_on_input(&self, input_mint: &Pubkey) -> bool {
        &self.fee_mint == input_mint
    }

    /// Validate the adapter result against the exact-in request and the
    /// route's resolved mint direction. This is the shared boundary contract
    /// used by both fixed and multi-hop evaluation.
    pub fn validate_exact_in(
        &self,
        requested_input: u64,
        input_mint: &Pubkey,
        output_mint: &Pubkey,
        swap_for_y: SwapForY,
    ) -> ArbResult<()> {
        if requested_input == 0 {
            return Err(ArbError::Routing(
                "exact-in quote request amount is zero".into(),
            ));
        }
        if self.consumed_input != requested_input {
            return Err(ArbError::Routing(format!(
                "exact-in quote consumed {} raw input units, expected {requested_input}",
                self.consumed_input
            )));
        }
        if self.amount_out == 0 {
            return Err(ArbError::Routing(
                "exact-in quote returned zero output".into(),
            ));
        }
        if self.swap_for_y != swap_for_y {
            return Err(ArbError::Routing(
                "exact-in quote direction differs from the requested pool direction".into(),
            ));
        }
        if input_mint == output_mint {
            return Err(ArbError::Routing(
                "exact-in quote input and output mints are identical".into(),
            ));
        }
        let gross_trade_fee = self.gross_trade_fee().map_err(ArbError::from)?;
        if gross_trade_fee > 0 && self.fee_mint != *input_mint && self.fee_mint != *output_mint {
            return Err(ArbError::Protocol(format!(
                "quote fee mint {} is neither input mint {} nor output mint {}",
                self.fee_mint, input_mint, output_mint
            )));
        }
        if self.input_transfer_fee > requested_input {
            return Err(ArbError::Protocol(format!(
                "input transfer fee {} exceeds requested input {requested_input}",
                self.input_transfer_fee
            )));
        }
        self.output_before_output_transfer_fee()
            .map_err(ArbError::from)?;
        if self.creator_fee > 0 {
            if self.creator_fee_mint != *input_mint && self.creator_fee_mint != *output_mint {
                return Err(ArbError::Protocol(format!(
                    "creator fee mint {} is neither input mint {} nor output mint {}",
                    self.creator_fee_mint, input_mint, output_mint
                )));
            }
            let creator_fee_is_output = self.creator_fee_mint == *output_mint;
            if self.creator_fee_on_output != creator_fee_is_output {
                return Err(ArbError::Protocol(
                    "creator fee side flag disagrees with creator fee mint".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Explicit verification gate for each DEX adapter before live eligibility.
///
/// Unit tests or synthetic formulas alone NEVER qualify an adapter for
/// [`Self::OnchainDifferentialVerified`] or [`Self::LiveApproved`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AdapterVerificationStatus {
    /// No same-slot on-chain or public integer-exact reference proof yet.
    Unverified,
    /// Verified in raw integer units against an independent reference
    /// implementation of the pinned official SDK/program formula, without
    /// same-slot on-chain program execution parity.
    ReferenceTested,
    /// Verified in raw integer units against the deployed on-chain program
    /// (or exact BPF artifact via LiteSVM/simulation) at the same slot.
    OnchainDifferentialVerified,
    /// Explicitly approved for live execution after passing all required gates.
    LiveApproved,
}

impl AdapterVerificationStatus {
    /// Canonical uppercase label used in reports, logs, and readiness gates.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unverified => "UNVERIFIED",
            Self::ReferenceTested => "REFERENCE_TESTED",
            Self::OnchainDifferentialVerified => "ONCHAIN_DIFFERENTIAL_VERIFIED",
            Self::LiveApproved => "LIVE_APPROVED",
        }
    }

    /// Returns `true` only when the adapter passed every gate required for live trading.
    pub const fn is_live_eligible(self) -> bool {
        matches!(self, Self::LiveApproved)
    }
}

/// Fail reasons that are intrinsic to adapter/pool compatibility, surfaced as
/// typed rejections so the router can blacklist a pool deterministically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterRejection {
    /// Pool state cannot be decoded or is structurally incompatible.
    PoolState(String),
    /// A required account is absent from the snapshot view.
    MissingAccount(String),
    /// The pool/mint configuration is supported for quoting but not for
    /// instruction building under current policy (e.g. transfer hooks).
    Unsupported(String),
}

impl From<AdapterRejection> for ArbError {
    fn from(r: AdapterRejection) -> Self {
        match r {
            AdapterRejection::PoolState(m) => ArbError::Protocol(format!("pool state: {m}")),
            AdapterRejection::MissingAccount(m) => ArbError::Protocol(format!("missing: {m}")),
            AdapterRejection::Unsupported(m) => ArbError::Protocol(format!("unsupported: {m}")),
        }
    }
}

/// Exact economics of one flash loan, derived from reserve state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashLoanTerms {
    /// Principal received by the user's destination token account.
    pub principal: u64,
    /// Amount pulled back from the repay source at repay time
    /// (principal; the origination fee is a second, separate transfer).
    pub repay_amount: u64,
    /// Origination fee pulled from the repay source into the fee vault.
    /// Zero when the reserve has no flash-loan fee.
    pub origination_fee: u64,
    /// Mint of principal and fee (always the reserve liquidity mint).
    pub mint: Pubkey,
    /// Accounts that must be in the view for these terms to be valid.
    pub required_accounts: Vec<Pubkey>,
    /// Provenance of the state these terms were computed from.
    pub provenance: QuoteProvenance,
}

impl FlashLoanTerms {
    /// Validate the shared lender contract before using terms for economics
    /// or instruction construction. For the current KLend adapter the repay
    /// principal must exactly equal the borrowed principal; the fee is
    /// accounted separately.
    pub fn validate(&self) -> ArbResult<()> {
        if self.principal == 0 {
            return Err(ArbError::Protocol("flash-loan principal is zero".into()));
        }
        if self.repay_amount != self.principal {
            return Err(ArbError::Protocol(format!(
                "flash-loan repay principal {} differs from borrowed principal {}",
                self.repay_amount, self.principal
            )));
        }
        self.principal
            .checked_add(self.origination_fee)
            .ok_or_else(|| ArbError::from(arb_errors::MathError::AddOverflow))?;
        Ok(())
    }

    /// Total raw units that must be present in the repay source account for
    /// the transaction to succeed (repay transfer + fee transfer).
    pub fn total_repayment(&self) -> Result<u64, arb_errors::MathError> {
        self.principal
            .checked_add(self.origination_fee)
            .ok_or(arb_errors::MathError::AddOverflow)
    }
}

/// One flash-loan source (Kamino kLend today). Borrow and repay instructions
/// must be placed inside a single transaction, with the arb trades in between.
pub trait FlashLoanSource: Send + Sync {
    /// On-chain program implementing this flash-loan source.
    fn program_id(&self) -> Pubkey;

    /// Validate reserve state (enabled, active, liquidity present) and compute
    /// the exact terms. Rejects explicitly on any unsupported state.
    fn flash_loan_terms(
        &self,
        reserve: &Pubkey,
        view: &SnapshotView,
        amount: u64,
    ) -> ArbResult<FlashLoanTerms>;

    /// Build the borrow/repay instruction pair from previously computed
    /// `terms`. The current view must be bit-identical to the state the terms
    /// were computed from (digest parity), otherwise this is a hard error.
    /// `borrow_instruction_index` is the flash-borrow index inside the final
    /// composed transaction.
    #[allow(clippy::too_many_arguments)]
    fn build_flash_instructions(
        &self,
        reserve: &Pubkey,
        view: &SnapshotView,
        terms: &FlashLoanTerms,
        user: &Pubkey,
        user_destination_liquidity: &Pubkey,
        repay_source_liquidity: &Pubkey,
        borrow_instruction_index: u8,
    ) -> ArbResult<(Instruction, Instruction)>;

    /// Every account that must be in the view to quote and build.
    fn required_accounts(&self, reserve: &Pubkey, view: &SnapshotView) -> ArbResult<Vec<Pubkey>>;

    /// Origination-fee fraction of this reserve as an exact `num / den`
    /// fraction (fee = amount * num / den, before the on-chain rounding), or
    /// `None` when it cannot be derived from the current view. Advisory only:
    /// the sizing layer uses it for the closed-form model (docs/11); exact
    /// fees always come from [`FlashLoanTerms`].
    fn flash_fee_fraction(&self, _reserve: &Pubkey, _view: &SnapshotView) -> Option<(u64, u64)> {
        None
    }

    /// Flat minimum origination fee, in raw loan-mint units. Returns None
    /// when the fee schedule cannot be modeled analytically.
    fn flash_fee_minimum_raw(&self, _reserve: &Pubkey, _view: &SnapshotView) -> Option<u64> {
        Some(0)
    }

    /// Maximum currently borrowable principal, in raw reserve units.
    /// Returns None when the source cannot establish a coherent liquidity cap.
    fn flash_loan_max_amount(&self, _reserve: &Pubkey, _view: &SnapshotView) -> Option<u64> {
        None
    }
}

/// Accounts discovered for one pool: `required` keys must exist in every view
/// used for quoting/building; `optional` keys are included when available and
/// refine the quote when present (e.g. bitmap extensions).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredKeys {
    /// Keys that must be present in every view used for quoting or building.
    pub required: Vec<Pubkey>,
    /// Keys included when available; they refine the quote when present (e.g. bitmap extensions).
    pub optional: Vec<Pubkey>,
}

/// Pricing mechanism of one pool, as declared by its adapter. Used by the
/// sizing layer to pick the matching analytic model (docs/11): the closed-form
/// AMM-times-single-bin optimum applies only to a constant-product leg paired
/// with a single-bin (DLMM) leg; anything else falls back to the numeric
/// search and the linearized estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PoolMechanism {
    /// Adapter does not declare a mechanism (default).
    #[default]
    Unknown,
    /// Constant-product reserves (`x * y = k`), e.g. Raydium CPMM or
    /// Meteora DAMM v2 in compounding mode. This describes curve shape only;
    /// fee semantics remain protocol-adapter-specific.
    ConstantProduct,
    /// Tick-indexed concentrated liquidity with initialized tick crossings,
    /// e.g. Raydium CLMM. Not interchangeable with a single bounded range.
    ConcentratedTick,
    /// A single concentrated price range bounded by sqrt_min/sqrt_max,
    /// e.g. Meteora DAMM v2 non-compounding modes. No tick-array traversal.
    ConcentratedRange,
    /// Discrete-bin liquidity book with fixed price per bin, e.g. Meteora DLMM.
    SingleBinLadder,
}

/// Liquidity-depth profile of one pool for one swap direction, read from the
/// state currently in the view. Used by the sizing layer to bound the loan
/// amount by what the pool can actually absorb (depth-based sizing).
///
/// All values are raw token units; the rate is an exact `num / den` fraction.
/// Profiles are advisory hints: `None` (unknown) must never block evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolDepth {
    /// Input-side depth hint in raw input-mint units. For finite mechanisms
    /// (DLMM bins, CLMM tick working set, DAMM v2 range) this is the hydrated
    /// finite boundary; for ConstantProduct it is only a reserve reference
    /// scale and MUST NOT be treated as a maximum input. Interpret by
    /// `DexAdapter::mechanism`.
    pub absorbable_input: u128,
    /// Marginal output-per-input rate at the active price point, as an exact
    /// `num / den` fraction of raw units (`0/0` means unknown).
    pub marginal_rate: (u128, u128),
    /// Input-mint raw units that move the marginal price by one discrete
    /// price step (input-side liquidity of the first non-empty step).
    pub first_step_depth: u64,
    /// Price-step granularity in bps (step multiplier = `1 + step_bps/10_000`).
    pub step_bps: u16,
}

impl PoolDepth {
    /// Marginal rate as `num / den`, or `None` when unknown/degenerate.
    pub fn rate(&self) -> Option<(u128, u128)> {
        match self.marginal_rate {
            (n, d) if n > 0 && d > 0 => Some((n, d)),
            _ => None,
        }
    }
}

/// Cumulative input amount at a discrete liquidity boundary, in raw input-mint units.
/// The value is derived from the currently loaded snapshot and is advisory only:
/// exact protocol quotes remain authoritative.
/// Result of writing cumulative swap-direction liquidity boundaries into a caller buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BoundaryFill {
    /// Number of ascending raw-input boundary capacities written to `out`.
    pub written: usize,
    /// True when additional certified boundaries existed beyond `out.len()`.
    pub truncated: bool,
    /// True when boundary enumeration is unsupported or could not certify boundaries
    /// for this pool/state, so `written == 0` must not be treated as complete/empty.
    pub unsupported: bool,
}

impl BoundaryFill {
    /// Boundary enumeration is unsupported or failed for this pool/state.
    pub const fn unsupported_only() -> Self {
        Self {
            written: 0,
            truncated: false,
            unsupported: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// One segment of a pool's discrete liquidity-depth profile for one swap direction.
pub struct DepthBoundary {
    /// Cumulative raw input consumed through this segment.
    pub cumulative_input: u128,
    /// Raw input consumed by this segment alone.
    pub segment_input: u128,
    /// Raw output liquidity available in this segment.
    pub segment_output: u128,
    /// Exact fee-free marginal output/input rate for this segment.
    pub marginal_rate: (u128, u128),
}

/// One exact analytical swap-curve segment, expressed in cumulative raw-token
/// coordinates. Trading fees must already be reflected in the curve.
///
/// Within a segment:
/// y = output_start + p * (x - input_start) / (1 + (x - input_start) / R)
/// where p is marginal_rate_num / marginal_rate_den and
/// R is virtual_input_reserve_num / virtual_input_reserve_den.
/// Dynamic DLMM volatility-fee state captured after updating the accumulator
/// for the corresponding non-empty Bin. This allows exact audit/replay of why
/// that Bin received its particular variable fee rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnalyticVolatilityFeeState {
    /// Id of the DLMM bin whose volatility fee this state describes.
    pub active_bin_id: i32,
    /// Index-reference bin from the pool's volatility parameters, against which bin drift is measured.
    pub index_reference: i32,
    /// Baseline volatility reference from the pool's volatility parameters.
    pub volatility_reference: u32,
    /// Volatility accumulator after updating it for the active bin.
    pub volatility_accumulator: u32,
    /// Unix timestamp of the last volatility-accumulator update, as stored in the pool parameters.
    pub last_update_timestamp: i64,
}
/// A zero virtual-reserve numerator denotes a linear segment (DLMM bin).
///
/// input_capacity is the gross input width, including input-side fees.
/// Token-2022 transfer-fee curves and amount-dependent fee schedules must not
/// be represented unless their exact piecewise behavior is segmented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnalyticCurveSegment {
    /// Exact protocol/LP fee fraction on the fee-bearing side for this
    /// segment. DLMM stores the per-bin epoch/volatility fee here; None
    /// means the adapter folded fees into the curve but has no segment-local fraction.
    pub fee_rate: Option<(u128, u128)>,
    /// DLMM state at this segment's Bin; None for fixed-fee curves or
    /// protocols whose dynamic fee state is represented differently.
    pub volatility_fee_state: Option<AnalyticVolatilityFeeState>,
    /// Cumulative raw input at the start of this segment.
    pub input_start: u128,
    /// Cumulative raw output produced before this segment starts.
    pub output_start: u128,
    /// Gross raw-input width of this segment, including input-side fees.
    pub input_capacity: u128,
    /// Numerator of the segment's exact marginal output-per-input rate.
    pub marginal_rate_num: u128,
    /// Denominator of `marginal_rate_num`.
    pub marginal_rate_den: u128,
    /// Numerator of the virtual input reserve `R` in this segment's curve; zero denotes a linear segment.
    pub virtual_input_reserve_num: u128,
    /// Denominator of `virtual_input_reserve_num`.
    pub virtual_input_reserve_den: u128,
}

/// The analytical profile may be incomplete at its final hydrated boundary.
/// A global optimum is still valid when the derivative has crossed the
/// repayment slope before that boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalyticCurveProfile {
    /// Ordered analytical segments for this swap direction, in ascending cumulative input.
    pub segments: Vec<AnalyticCurveSegment>,
    /// True only when the adapter certifies non-increasing marginal output.
    pub monotone_concave: bool,
    /// True only when the adapter certifies the segments cover the pool's entire reachable
    /// depth for this direction; false when coverage ends at the hydrated boundary.
    pub complete: bool,
}

/// One DEX integration. Implemented by protocol crates (`arb-meteora-dlmm`,
/// future `arb-raydium-cpmm`, ...); consumed by the routing/optimizer layer.
pub trait DexAdapter: Send + Sync {
    /// On-chain program this adapter builds instructions for.
    fn program_id(&self) -> Pubkey;

    /// Current differential-verification gate status for this adapter.
    /// Defaults to [`AdapterVerificationStatus::Unverified`] (fail-closed).
    fn verification_status(&self) -> AdapterVerificationStatus {
        AdapterVerificationStatus::Unverified
    }

    /// Pricing mechanism of `pool` (docs/11). Adapters that serve one program
    /// with a single mechanism may ignore the arguments; the router dispatches
    /// by pool owner exactly as for quotes.
    fn mechanism(&self, _pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
        PoolMechanism::Unknown
    }

    /// Canonical (x, y) mints of `pool`, decoded from the snapshot view.
    fn pool_mints(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<TokenPair>;

    /// Token program and decimals of `mint` on `pool`.
    ///
    /// A route that uses the same mint on two pools must see the same program
    /// and the same decimals. The default rejects: a venue that quotes must
    /// override this from the mint account it already validated.
    fn mint_identity(
        &self,
        pool: &Pubkey,
        _view: &SnapshotView,
        mint: &Pubkey,
    ) -> ArbResult<MintIdentity> {
        Err(ArbError::Protocol(format!(
            "pool {pool}: mint {mint} token program and decimals were not provided"
        )))
    }

    /// Every account that must (and, optionally, may) be in the view before a
    /// quote on `pool` can be attempted. `bootstrap` must contain at least the
    /// pool account itself; `swap_for_y` is the intended trade direction and
    /// selects the bin-array working set.
    fn discover_account_keys(
        &self,
        pool: &Pubkey,
        bootstrap: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> ArbResult<DiscoveredKeys>;

    /// Quote an exact-in swap of `amount_in` raw input-mint units.
    /// `swap_for_y = X_TO_Y` means sell X, buy Y.
    fn quote_exact_in(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        amount_in: u64,
        swap_for_y: SwapForY,
    ) -> ArbResult<ProtocolQuote>;

    /// Liquidity-depth profile of `pool` in `swap_for_y` direction, derived
    /// from the state in the view. `None` when the adapter cannot compute a
    /// reliable profile (callers must treat sizing as unbounded then).
    fn depth_profile(
        &self,
        _pool: &Pubkey,
        _view: &SnapshotView,
        _swap_for_y: SwapForY,
    ) -> Option<PoolDepth> {
        None
    }

    /// Discrete liquidity boundaries in ascending cumulative input units.
    /// `None` means the adapter cannot expose a trustworthy boundary ladder.
    /// Implementations must use only accounts already present in `view`.
    fn depth_boundaries(
        &self,
        _pool: &Pubkey,
        _view: &SnapshotView,
        _swap_for_y: SwapForY,
    ) -> Option<Vec<DepthBoundary>> {
        None
    }

    /// Cumulative gross input that reaches the next swap-direction liquidity
    /// boundaries, nearest first.
    ///
    /// Writes at most four ascending raw-input capacities into `out` and
    /// returns how many were written. `0` means this pool has no certified
    /// interior breakpoint (constant product, an unbounded range, or a walk
    /// that could not certify a boundary). Slots at and after the count are
    /// zero. A constant-product reserve scale is not a breakpoint and must
    /// not be written here.
    ///
    /// Capacities come from the same walk and fee state as
    /// [`DexAdapter::quote_exact_in`]. They are sizing hints. The exact quote
    /// remains the admission number.
    fn swap_boundary_capacities(
        &self,
        _pool: &Pubkey,
        _view: &SnapshotView,
        _swap_for_y: SwapForY,
        out: &mut [u128; 4],
    ) -> usize {
        out.fill(0);
        0
    }

    /// Cumulative gross input that reaches swap-direction liquidity boundaries,
    /// written into a caller-provided slice without heap allocation.
    ///
    /// Returns how many ascending raw-input capacities were written and whether
    /// additional certified boundaries existed beyond `out.len()`.
    /// Default implementation delegates to [`DexAdapter::swap_boundary_capacities`].
    fn swap_boundary_capacities_into(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
        out: &mut [u128],
    ) -> BoundaryFill {
        out.fill(0);
        let mut fixed = [0u128; 4];
        let count = self
            .swap_boundary_capacities(pool, view, swap_for_y, &mut fixed)
            .min(4);
        let copy_len = count.min(out.len());
        out[..copy_len].copy_from_slice(&fixed[..copy_len]);
        let unsupported =
            count == 0 && self.mechanism(pool, view) != PoolMechanism::ConstantProduct;
        BoundaryFill {
            written: copy_len,
            truncated: count > copy_len,
            unsupported,
        }
    }

    /// Exact piecewise rational curve for analytical loan sizing. None means
    /// fees, transfer fees, liquidity transitions or rounding cannot be
    /// represented faithfully by this adapter.
    fn analytic_curve_profile(
        &self,
        _pool: &Pubkey,
        _view: &SnapshotView,
        _swap_for_y: SwapForY,
    ) -> Option<AnalyticCurveProfile> {
        None
    }

    /// Explain why an exact analytical curve is unavailable for this pool.
    /// Diagnostics are advisory only: callers must still require the exact
    /// curve profile before sizing or simulation.
    fn analytic_curve_profile_rejection_reason(
        &self,
        _pool: &Pubkey,
        _view: &SnapshotView,
        _swap_for_y: SwapForY,
    ) -> Option<String> {
        None
    }

    /// Build the swap instruction reproducing `quote` on-chain.
    /// `min_amount_out` is the minimum net amount credited to the user's
    /// output token account after any protocol/token transfer fees. Adapters
    /// translate this net receipt floor only when their on-chain instruction
    /// explicitly compares a different amount. `user*` are the trader's
    /// token accounts. Must reject (never silently degrade) if the quote and
    /// instruction cannot be reproduced from the same view.
    #[allow(clippy::too_many_arguments)]
    fn build_swap_instruction(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        quote: &ProtocolQuote,
        min_amount_out: u64,
        user: &Pubkey,
        user_token_in: &Pubkey,
        user_token_out: &Pubkey,
    ) -> ArbResult<Instruction>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::{
        AccountSnapshot, ClockContext, ProviderId, Slot, UnixTimestampNs, WriteVersion,
    };
    use std::collections::HashMap;
    use std::sync::Arc;

    fn view() -> SnapshotView {
        let p = Pubkey::new_unique();
        let snap = AccountSnapshot {
            pubkey: p,
            owner: Pubkey::new_unique(),
            data: Arc::from(&[0u8, 1, 2, 3][..]),
            slot: Slot(7),
            write_version: WriteVersion(1),
            provider: ProviderId::new("test"),
            received_at_ns: UnixTimestampNs(0),
        };
        SnapshotView::new(
            ClockContext {
                slot: Slot(7),
                epoch: 0,
                unix_timestamp: 0,
            },
            HashMap::from([(p, snap)]),
        )
    }

    struct RejectingAdapter;

    impl DexAdapter for RejectingAdapter {
        fn program_id(&self) -> Pubkey {
            Pubkey::new_unique()
        }

        fn pool_mints(&self, _pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
            Err(AdapterRejection::PoolState("not decodable".into()).into())
        }

        fn discover_account_keys(
            &self,
            _pool: &Pubkey,
            _bootstrap: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> ArbResult<DiscoveredKeys> {
            Err(AdapterRejection::MissingAccount("bin_array".into()).into())
        }

        fn quote_exact_in(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _amount_in: u64,
            _swap_for_y: SwapForY,
        ) -> ArbResult<ProtocolQuote> {
            Err(AdapterRejection::MissingAccount("bin_array".into()).into())
        }

        fn build_swap_instruction(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _quote: &ProtocolQuote,
            _min_amount_out: u64,
            _user: &Pubkey,
            _user_token_in: &Pubkey,
            _user_token_out: &Pubkey,
        ) -> ArbResult<Instruction> {
            Err(AdapterRejection::Unsupported("transfer hook".into()).into())
        }
    }

    #[test]
    fn rejections_are_explicit_and_typed() {
        let a = RejectingAdapter;
        let v = view();
        let pool = Pubkey::new_unique();

        assert!(a.program_id() != pool);
        assert!(a.pool_mints(&pool, &v).is_err());

        let q_err = a
            .quote_exact_in(&pool, &v, 100, SwapForY::X_TO_Y)
            .unwrap_err();
        assert!(q_err.to_string().contains("missing: bin_array"), "{q_err}");

        let i_err = a
            .build_swap_instruction(
                &pool,
                &v,
                &ProtocolQuote {
                    amount_out: 1,
                    consumed_input: 1,
                    fee: 0,
                    fee_mint: Pubkey::default(),
                    protocol_fee: 0,
                    creator_fee: 0,
                    creator_fee_mint: Pubkey::default(),
                    creator_fee_on_output: false,
                    input_transfer_fee: 0,
                    output_transfer_fee: 0,
                    execution_price_x64: None,
                    spot_price_x64: None,
                    price_impact_bps: Some(0),
                    next_initialized_tick: None,
                    swap_for_y: SwapForY::X_TO_Y,
                    end_bin: None,
                    traversed_aux_accounts: vec![],
                    required_accounts: vec![],
                    provenance: QuoteProvenance::from_snapshots(&v.clock, UnixTimestampNs(0), []),
                },
                1,
                &Pubkey::new_unique(),
                &Pubkey::new_unique(),
                &Pubkey::new_unique(),
            )
            .unwrap_err();
        assert!(
            i_err.to_string().contains("unsupported: transfer hook"),
            "{i_err}"
        );
    }

    #[test]
    fn default_swap_boundary_capacities_are_zero() {
        let adapter = RejectingAdapter;
        let mut out = [7u128; 4];
        let count = adapter.swap_boundary_capacities(
            &Pubkey::new_unique(),
            &view(),
            SwapForY::X_TO_Y,
            &mut out,
        );
        assert_eq!(count, 0);
        assert_eq!(out, [0; 4]);
    }

    #[test]
    fn gross_input_debit_reports_consumed_input() {
        let q = ProtocolQuote {
            amount_out: 90,
            consumed_input: 100,
            fee: 10,
            fee_mint: Pubkey::default(),
            protocol_fee: 1,
            creator_fee: 0,
            creator_fee_mint: Pubkey::default(),
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            execution_price_x64: None,
            spot_price_x64: None,
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            swap_for_y: SwapForY::X_TO_Y,
            end_bin: Some(42),
            traversed_aux_accounts: vec![Pubkey::new_unique()],
            required_accounts: vec![],
            provenance: QuoteProvenance::from_snapshots(&view().clock, UnixTimestampNs(1), []),
        };
        assert_eq!(q.gross_input_debit(), 100);
        assert_eq!(q.end_bin, Some(42));
    }

    #[test]
    fn normalized_quote_derivations_are_checked_and_mint_scoped() {
        let fee_mint = Pubkey::new_unique();
        let mut q = ProtocolQuote {
            amount_out: 90,
            consumed_input: 100,
            fee: 10,
            fee_mint,
            protocol_fee: 1,
            creator_fee: 7,
            creator_fee_mint: Pubkey::new_unique(),
            creator_fee_on_output: true,
            input_transfer_fee: 0,
            output_transfer_fee: 10,
            execution_price_x64: None,
            spot_price_x64: None,
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            swap_for_y: SwapForY::X_TO_Y,
            end_bin: None,
            traversed_aux_accounts: vec![],
            required_accounts: vec![],
            provenance: QuoteProvenance::from_snapshots(&view().clock, UnixTimestampNs(1), []),
        };
        // output_before = 90 + 10; gross trade fee = 10 + 1 (creator excluded).
        assert_eq!(q.output_before_output_transfer_fee().unwrap(), 100);
        assert_eq!(q.gross_trade_fee().unwrap(), 11);
        assert!(q.fee_on_input(&fee_mint));
        assert!(!q.fee_on_input(&Pubkey::new_unique()));

        q.amount_out = u64::MAX;
        assert_eq!(
            q.output_before_output_transfer_fee(),
            Err(arb_errors::MathError::AddOverflow)
        );
        q.amount_out = 90;
        q.fee = u64::MAX;
        assert_eq!(q.gross_trade_fee(), Err(arb_errors::MathError::AddOverflow));
    }

    #[test]
    fn exact_in_contract_rejects_partial_consumption_and_wrong_fee_mint() {
        let input = Pubkey::new_unique();
        let output = Pubkey::new_unique();
        let mut q = ProtocolQuote {
            amount_out: 90,
            consumed_input: 100,
            fee: 2,
            fee_mint: input,
            protocol_fee: 1,
            creator_fee: 0,
            creator_fee_mint: input,
            creator_fee_on_output: false,
            input_transfer_fee: 3,
            output_transfer_fee: 4,
            execution_price_x64: None,
            spot_price_x64: None,
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            swap_for_y: SwapForY::X_TO_Y,
            end_bin: None,
            traversed_aux_accounts: vec![],
            required_accounts: vec![],
            provenance: QuoteProvenance::from_snapshots(&view().clock, UnixTimestampNs(1), []),
        };

        assert!(q
            .validate_exact_in(100, &input, &output, SwapForY::X_TO_Y)
            .is_ok());
        assert!(q
            .validate_exact_in(100, &input, &output, SwapForY::Y_TO_X)
            .is_err());
        assert!(q
            .validate_exact_in(101, &input, &output, SwapForY::X_TO_Y)
            .is_err());

        q.fee_mint = Pubkey::new_unique();
        assert!(q
            .validate_exact_in(100, &input, &output, SwapForY::X_TO_Y)
            .is_err());
    }

    #[test]
    fn exact_in_contract_rejects_creator_fee_side_mismatch() {
        let input = Pubkey::new_unique();
        let output = Pubkey::new_unique();
        let mut q = ProtocolQuote {
            amount_out: 90,
            consumed_input: 100,
            fee: 2,
            fee_mint: output,
            protocol_fee: 1,
            creator_fee: 5,
            creator_fee_mint: input,
            creator_fee_on_output: true,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            execution_price_x64: None,
            spot_price_x64: None,
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            swap_for_y: SwapForY::X_TO_Y,
            end_bin: None,
            traversed_aux_accounts: vec![],
            required_accounts: vec![],
            provenance: QuoteProvenance::from_snapshots(&view().clock, UnixTimestampNs(1), []),
        };
        assert!(q
            .validate_exact_in(100, &input, &output, SwapForY::X_TO_Y)
            .is_err());
        q.creator_fee_on_output = false;
        assert!(q
            .validate_exact_in(100, &input, &output, SwapForY::X_TO_Y)
            .is_ok());
    }

    #[test]
    fn flash_loan_terms_require_repay_principal_to_match_borrow_principal() {
        let mint = Pubkey::new_unique();
        let terms = FlashLoanTerms {
            principal: 100,
            repay_amount: 99,
            origination_fee: 1,
            mint,
            required_accounts: vec![],
            provenance: QuoteProvenance::from_snapshots(&view().clock, UnixTimestampNs(1), []),
        };
        assert!(terms.validate().is_err());
        // Profit accounting uses the borrowed principal plus the separate fee,
        // matching the amount encoded by the borrow/repay instructions.
        assert_eq!(terms.total_repayment().unwrap(), 101);
    }

    #[test]
    fn spl_mint_decimals_reads_the_base_mint_offset() {
        let mut data = vec![0u8; SPL_MINT_DECIMALS_OFFSET + 1];
        data[SPL_MINT_DECIMALS_OFFSET] = 6;
        assert_eq!(spl_mint_decimals(&data).unwrap(), 6);
        assert!(spl_mint_decimals(&[0u8; 10]).is_err());
    }
}
