#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Composition and exact profit evaluation of a two-pool DLMM flash-loan
//! arbitrage loop (docs/04).
//!
//! Pipeline: borrow `A` of mint X from kLend -> swap X->Y on pool 1 -> swap
//! Y->X on pool 2 -> repay `A + origination_fee`.
//!
//! `net_X = final_X - principal_X - kamino_fee_X - converted_lamport_costs_X`.
//! Every cost is counted exactly once; a cost that cannot be valued is a
//! rejection, never an omission. All arithmetic is integer with checked
//! intermediates; no floating point in decisions.

pub mod analytical;
mod marginal_stepper;

use arb_errors::{ArbError, ArbResult, MathError, RiskRejection};
use arb_protocol_interface::{DexAdapter, FlashLoanSource, FlashLoanTerms, ProtocolQuote};
use arb_types::{
    now_unix_ns, FeeComponent, FeeLedger, QuoteProvenance, SnapshotView, SwapForY, UnixTimestampNs,
};
use solana_pubkey::Pubkey;

pub mod bamos;
pub mod clmm_dlmm;
pub mod costs;
pub mod evaluation;
pub mod fee_decay;
pub mod graph;
pub mod optimizer;
pub mod risk;
pub mod segments;
pub mod single_bin;
pub mod slot_cadence;
pub mod tx_limits;

pub use graph::{
    bellman_best_cycle, converge_multi_hop_tip_with_sizing, evaluate_multi_hop_route,
    optimize_bellman_loan_amount, optimize_multi_hop_loan_amount, rank_multi_hop_plans,
    BellmanSearchOptions, BellmanSearchReport, BellmanSizingReport, MultiHopArbPlan, MultiHopRoute,
    MultiHopSizingReport, MultiHopTipConvergence, PoolEdge, RouteGraph, RouteHop,
    RouteRankingScore,
};

/// External per-transaction costs the executor intends to pay. Each component
/// is recorded in the plan's fee ledger exactly once and converted
/// conservatively (ceiling) into loan-mint units before being subtracted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalCosts {
    /// Base transaction fee (lamports).
    pub network_fee_lamports: u64,
    /// Compute-budget priority fee (lamports).
    pub priority_fee_lamports: u64,
    /// Validator/Jito tip (lamports).
    pub tip_lamports: u64,
    /// Valuation of one lamport in loan-mint raw units as `num / den`.
    /// `None` is only acceptable when all lamport costs are zero.
    pub raw_per_lamport: Option<(u64, u64)>,
}

impl ExternalCosts {
    /// Total lamports paid, checked.
    pub fn total_lamports(&self) -> Result<u64, arb_errors::MathError> {
        arb_math::checked_add(
            arb_math::checked_add(self.network_fee_lamports, self.priority_fee_lamports)?,
            self.tip_lamports,
        )
    }
}

/// Transaction version whose fee representation a [`FeeSnapshot`] uses.
///
/// Legacy/V0 priority fees are a per-CU **price** (`ceil(price × CU limit /
/// 1_000_000)` lamports); Transaction V1 carries an **absolute** lamport
/// total in its message configuration (SIMD-0385). The production builder
/// in this workspace is V1-only, and snapshots record the version so a
/// Legacy/V0 price can never be silently consumed as a V1 total.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransactionVersion {
    /// Solana Transaction V1: priority fee is an absolute lamport total.
    #[default]
    V1,
    /// Legacy or V0: priority fee derives from a micro-lamport/CU price.
    LegacyOrV0,
}

impl TransactionVersion {
    /// Stable lowercase label for reports/metrics.
    pub fn label(&self) -> &'static str {
        match self {
            Self::V1 => "v1",
            Self::LegacyOrV0 => "legacy_v0",
        }
    }
}

/// Which components of a [`FeeSnapshot`] came from labeled fallbacks or
/// stale provider data instead of live observations. Fallbacks are always
/// explicit; a snapshot never claims dynamic data it did not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FeeFallbackFlags {
    /// Priority fee is the configured flat fallback (no usable samples).
    pub priority_fallback: bool,
    /// Priority-fee observations existed but were stale.
    pub priority_stale: bool,
    /// Tip data was stale or unavailable (profit-share/protocol minimum).
    pub tip_stale_or_unavailable: bool,
    /// Base fee used the protocol-default per-signature lamports.
    pub base_fee_defaulted: bool,
}

/// Legacy/V0 priority fee: `ceil(cu_price_micro_lamports_per_cu × cu_limit /
/// 1_000_000)`, checked. This formula must never be applied to a V1 total.
pub fn legacy_priority_fee_lamports(
    cu_price_micro_lamports_per_cu: u64,
    cu_limit: u32,
) -> ArbResult<u64> {
    let product = u128::from(cu_price_micro_lamports_per_cu) * u128::from(cu_limit);
    u64::try_from(product.div_ceil(1_000_000)).map_err(|_| ArbError::Math(MathError::MulOverflow))
}

/// Nearest-rank percentile over integer samples: rank =
/// `ceil(percentile_bps × n / 10_000)` clamped to `1..=n`. `None` for an
/// empty sample set.
pub fn percentile_nearest_rank(samples: &[u64], percentile_bps: u16) -> Option<u64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let rank = (usize::from(percentile_bps.min(10_000))
        .saturating_mul(sorted.len())
        .div_ceil(10_000))
    .clamp(1, sorted.len());
    Some(sorted[rank - 1])
}

/// Convert per-CU market samples (`getRecentPrioritizationFees` rates in
/// micro-lamports/CU) into a **V1 absolute lamport total** at the
/// configured percentile: `ceil(rate × cu_limit / 1_000_000)`, floored at
/// the flat fallback (capped) and capped at `max_cap`. Returns the amount
/// plus its basis label (`"sample_converted"` or `"flat_fallback"`); the
/// fallback is never relabeled as dynamic data.
pub fn v1_total_from_cu_price_samples(
    samples: &[u64],
    percentile_bps: u16,
    cu_limit: u64,
    flat_fallback_lamports: u64,
    max_cap_lamports: u64,
) -> (u64, &'static str) {
    let flat = flat_fallback_lamports.min(max_cap_lamports);
    // Phase 21 P0-4: the flat amount is a policy floor applied to a live
    // sample, not a missing-sample fallback. The two cases charge the same
    // lamports (policy unchanged) but must stay distinguishable: a present
    // sample floored to `flat` is "sample_floored_to_fallback", while only
    // a genuinely missing sample is "flat_fallback".
    let Some(rate) = percentile_nearest_rank(samples, percentile_bps) else {
        return (flat, "flat_fallback");
    };
    if cu_limit == 0 {
        return (flat, "sample_floored_to_fallback");
    }
    let converted = (u128::from(rate) * u128::from(cu_limit)).div_ceil(1_000_000);
    let converted = u64::try_from(converted).unwrap_or(u64::MAX);
    if converted > flat {
        (converted.min(max_cap_lamports), "sample_converted")
    } else {
        (flat, "sample_floored_to_fallback")
    }
}

/// Exact base (network) fee: `lamports_per_signature × billed_signatures`,
/// where billed signatures = required transaction signers + precompile
/// signature verifications. Checked; zero per-signature lamports rejected.
pub fn base_fee_lamports(
    lamports_per_signature: u64,
    billed_signature_count: u64,
) -> ArbResult<u64> {
    if lamports_per_signature == 0 {
        return Err(ArbError::Math(MathError::InvalidFixedOperand));
    }
    billed_signature_count
        .checked_mul(lamports_per_signature)
        .ok_or(ArbError::Math(MathError::MulOverflow))
}

/// Inputs for [`FeeSnapshot::v1`]. One snapshot is built per candidate
/// evaluation and then treated as immutable: repricing constructs a new
/// snapshot via `with_priority_fee`/`with_jito_tip` instead of mutating.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V1FeeSnapshotParams {
    /// Protocol/configured lamports per billed signature (currently 5,000).
    pub lamports_per_signature: u64,
    /// Billed signatures: required signers + precompile verifications.
    pub billed_signature_count: u64,
    /// Absolute V1 priority-fee lamports (never a per-CU price).
    pub priority_fee_lamports: u64,
    /// Jito tip lamports; must be zero when `bundle_enabled` is false.
    pub jito_tip_lamports: u64,
    /// Whether Jito bundle execution is enabled for this evaluation.
    pub bundle_enabled: bool,
    /// CU limit the priority estimate was sized for, where applicable.
    pub compute_unit_limit: Option<u32>,
    /// Provenance of the priority-fee figure.
    pub priority_fee_source: String,
    /// Provenance of the tip figure.
    pub jito_tip_source: String,
    /// Observation timestamp, Unix milliseconds.
    pub observation_timestamp_ms: u64,
    /// Fallback/staleness labels for this snapshot's components.
    pub fallback_flags: FeeFallbackFlags,
    /// True when the per-signature base fee is the protocol default.
    pub base_fee_defaulted: bool,
}

/// One immutable fee snapshot per candidate evaluation. The same snapshot
/// feeds borrow-size optimization, net-profit calculation, final
/// selection, and transaction-composition validation, so the optimizer
/// and the builder can never disagree about fees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeeSnapshot {
    /// Base network fee in lamports (per-signature × billed signatures).
    pub base_fee_lamports: u64,
    /// Priority fee in lamports (absolute total on V1).
    pub priority_fee_lamports: u64,
    /// Jito tip in lamports (zero when bundle execution is disabled).
    pub jito_tip_lamports: u64,
    /// Transaction version whose representation this snapshot uses.
    pub transaction_version: TransactionVersion,
    /// Billed signatures: required signers + precompile verifications.
    pub signature_count: u64,
    /// CU limit the estimate was sized for, where applicable.
    pub compute_unit_limit: Option<u32>,
    /// Provenance of the priority-fee figure.
    pub priority_fee_source: String,
    /// Provenance of the tip figure.
    pub jito_tip_source: String,
    /// Observation timestamp, Unix milliseconds.
    pub observation_timestamp_ms: u64,
    /// Fallback/staleness labels.
    pub fallback_flags: FeeFallbackFlags,
    /// Whether Jito bundle execution was enabled for this evaluation.
    pub bundle_enabled: bool,
}

impl FeeSnapshot {
    /// Build a V1 snapshot: base fee derives from the billed signature
    /// count, the priority fee is taken as the absolute V1 total, and a
    /// nonzero tip with bundle execution disabled is rejected.
    pub fn v1(params: V1FeeSnapshotParams) -> ArbResult<Self> {
        if !params.bundle_enabled && params.jito_tip_lamports > 0 {
            return Err(ArbError::Risk(RiskRejection::UnknownFeeInput(
                "jito tip is set while Jito bundle execution is disabled".to_string(),
            )));
        }
        let base_fee_lamports =
            base_fee_lamports(params.lamports_per_signature, params.billed_signature_count)?;
        let mut fallback_flags = params.fallback_flags;
        fallback_flags.base_fee_defaulted = params.base_fee_defaulted;
        Ok(Self {
            base_fee_lamports,
            priority_fee_lamports: params.priority_fee_lamports,
            jito_tip_lamports: params.jito_tip_lamports,
            transaction_version: TransactionVersion::V1,
            signature_count: params.billed_signature_count,
            compute_unit_limit: params.compute_unit_limit,
            priority_fee_source: params.priority_fee_source,
            jito_tip_source: params.jito_tip_source,
            observation_timestamp_ms: params.observation_timestamp_ms,
            fallback_flags,
            bundle_enabled: params.bundle_enabled,
        })
    }

    /// Total lamports (base + priority + tip), checked. Never double-counts:
    /// each component appears exactly once.
    pub fn total_lamports(&self) -> Result<u64, MathError> {
        ExternalCosts {
            network_fee_lamports: self.base_fee_lamports,
            priority_fee_lamports: self.priority_fee_lamports,
            tip_lamports: self.jito_tip_lamports,
            raw_per_lamport: None,
        }
        .total_lamports()
    }

    /// Project into the optimizer's cost struct with a valuation ratio.
    pub fn to_external_costs(&self, raw_per_lamport: Option<(u64, u64)>) -> ExternalCosts {
        ExternalCosts {
            network_fee_lamports: self.base_fee_lamports,
            priority_fee_lamports: self.priority_fee_lamports,
            tip_lamports: self.jito_tip_lamports,
            raw_per_lamport,
        }
    }

    /// New snapshot with a repriced tip (the original stays unchanged).
    /// Repricing requires the caller to re-verify profitability against
    /// the new snapshot before execution.
    pub fn with_jito_tip(&self, tip_lamports: u64, source: &str) -> Self {
        Self {
            jito_tip_lamports: tip_lamports,
            jito_tip_source: source.to_string(),
            ..self.clone()
        }
    }

    /// New snapshot with a repriced (still absolute, V1) priority fee.
    pub fn with_priority_fee(&self, priority_fee_lamports: u64, source: &str) -> Self {
        Self {
            priority_fee_lamports,
            priority_fee_source: source.to_string(),
            ..self.clone()
        }
    }

    /// Exact equality check against the amounts a composed transaction
    /// commits to. Any mismatch is a typed rejection, never a silent
    /// reprice after optimization.
    pub fn validate_against(
        &self,
        network_fee_lamports: u64,
        priority_fee_lamports: u64,
        jito_tip_lamports: u64,
    ) -> ArbResult<()> {
        if self.transaction_version != TransactionVersion::V1
            || self.base_fee_lamports != network_fee_lamports
            || self.priority_fee_lamports != priority_fee_lamports
            || self.jito_tip_lamports != jito_tip_lamports
        {
            return Err(ArbError::Risk(RiskRejection::TransactionConstraints(
                format!(
                    "fee snapshot mismatch: snapshot(version={}, base={}, priority={}, tip={}) \
                     != composed(base={network_fee_lamports}, priority={priority_fee_lamports}, \
                     tip={jito_tip_lamports}); reprice and re-verify the route before execution",
                    self.transaction_version.label(),
                    self.base_fee_lamports,
                    self.priority_fee_lamports,
                    self.jito_tip_lamports,
                ),
            )));
        }
        Ok(())
    }
}

/// Unified profitability classification for one evaluated candidate.
///
/// Every candidate that reaches exact-quote evaluation is assigned
/// exactly one state. The waterfall is evaluated in raw loan-mint units:
///
/// `gross_edge_raw` (final output − principal, before the flash fee)
/// → `after_flash_fee_raw` → `after_network_fees_raw`
/// (base + priority, before any Jito tip) → `net_profit_raw`.
///
/// Structural failures (invalid route, stale data, quote failure,
/// insufficient liquidity/borrow) outrank economic failures. A positive
/// net below `min_required_net_raw` is attributed to the first waterfall
/// stage that dropped the cumulative value below the configured minimum,
/// so the funnel explains *which* cost eliminated the edge. Above the
/// minimum, `PROFITABLE_SHADOW` additionally requires a completed fresh
/// re-evaluation/simulation (`simulation_verified`); otherwise the
/// candidate is only `PROVISIONAL_PROFITABLE`. Missing-ATA wallet funding
/// never reduces profit (see `arb_tx::AtaInventory`); it only blocks
/// execution-readiness when *known* insufficient.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProfitabilityClassification {
    /// Gross edge (before flash fee) is not positive.
    UnprofitableGross,
    /// Gross edge does not cover the Kamino flash-loan fee.
    UnprofitableAfterFlashFee,
    /// Edge survives the flash fee but not base + priority network fees.
    UnprofitableAfterNetworkFees,
    /// Edge survives network fees but not the Jito tip (or ends positive
    /// yet below the configured minimum after the final deduction).
    UnprofitableAfterJito,
    /// Pool depth cannot absorb even a minimal meaningful test size.
    InsufficientLiquidity,
    /// Quote snapshots are stale or slot-incoherent.
    StaleMarketData,
    /// Route is structurally invalid (repeated pool, account limits, …).
    InvalidRoute,
    /// Kamino reserve cannot lend the required size.
    InsufficientBorrowLiquidity,
    /// Wallet cannot fund genuinely missing ATA creation (known, not assumed).
    InsufficientWalletFunding,
    /// Exact DEX quote failed or could not be completed.
    ExactQuoteFailed,
    /// Profitable on exact quotes, but borrow-size optimization did not
    /// complete its evaluation budget, so the size is unverified.
    OptimizerUnverified,
    /// Fresh exact quote, verified borrow size, all costs (incl. the
    /// transaction's `FeeSnapshot`) included, at/above the configured
    /// minimum, and independently re-evaluated/simulated.
    ProfitableShadow,
    /// Above the configured minimum on exact quotes but not yet
    /// independently re-evaluated/simulated.
    ProvisionalProfitable,
}

impl ProfitabilityClassification {
    /// Stable snake-case label used in reports and metrics.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::UnprofitableGross => "UNPROFITABLE_GROSS",
            Self::UnprofitableAfterFlashFee => "UNPROFITABLE_AFTER_FLASH_FEE",
            Self::UnprofitableAfterNetworkFees => "UNPROFITABLE_AFTER_NETWORK_FEES",
            Self::UnprofitableAfterJito => "UNPROFITABLE_AFTER_JITO",
            Self::InsufficientLiquidity => "INSUFFICIENT_LIQUIDITY",
            Self::StaleMarketData => "STALE_MARKET_DATA",
            Self::InvalidRoute => "INVALID_ROUTE",
            Self::InsufficientBorrowLiquidity => "INSUFFICIENT_BORROW_LIQUIDITY",
            Self::InsufficientWalletFunding => "INSUFFICIENT_WALLET_FUNDING",
            Self::ExactQuoteFailed => "EXACT_QUOTE_FAILED",
            Self::OptimizerUnverified => "OPTIMIZER_UNVERIFIED",
            Self::ProfitableShadow => "PROFITABLE_SHADOW",
            Self::ProvisionalProfitable => "PROVISIONAL_PROFITABLE",
        }
    }

    /// `true` only for `PROFITABLE_SHADOW`.
    pub fn is_profitable_shadow(&self) -> bool {
        matches!(self, Self::ProfitableShadow)
    }
}

/// Inputs for [`classify_profitability`], all monetary stages in raw
/// loan-mint units (for WSOL loans raw units are lamports).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfitabilityInputs {
    /// Route passed structural validation (pools, hops, account limits).
    pub route_valid: bool,
    /// Quote snapshots are slot-coherent and fresh.
    pub market_fresh: bool,
    /// Every leg produced an exact DEX-adapter quote.
    pub exact_quote_ok: bool,
    /// Pool depth absorbs at least one meaningful test size.
    pub liquidity_ok: bool,
    /// Flash reserve can lend the required size.
    pub borrow_liquidity_ok: bool,
    /// Wallet funding for genuinely missing ATAs is *known* insufficient
    /// (unknown funding status must be `false`; the candidate then stays
    /// provisional rather than being blocked on an assumption).
    pub wallet_funding_known_insufficient: bool,
    /// Borrow optimizer completed its bounded exact-quote search.
    pub optimizer_verified: bool,
    /// Independent fresh re-evaluation/simulation passed.
    pub simulation_verified: bool,
    /// Final output − principal, before the flash-loan fee.
    pub gross_edge_raw: i128,
    /// Cumulative value after deducting the flash-loan fee.
    pub after_flash_fee_raw: i128,
    /// Cumulative value after base + priority fees (before Jito tip).
    pub after_network_fees_raw: i128,
    /// Final net after every cost including any Jito tip.
    pub net_profit_raw: i128,
    /// Configured minimum net profit (same units). `PROFITABLE_SHADOW`
    /// requires `net_profit_raw >= min_required_net_raw`; this function
    /// never lowers the caller's threshold.
    pub min_required_net_raw: i128,
}

/// Classify one candidate into exactly one [`ProfitabilityClassification`].
/// Pure and total: every input combination maps to exactly one state.
pub fn classify_profitability(input: &ProfitabilityInputs) -> ProfitabilityClassification {
    use ProfitabilityClassification::*;
    if !input.route_valid {
        return InvalidRoute;
    }
    if !input.market_fresh {
        return StaleMarketData;
    }
    if !input.exact_quote_ok {
        return ExactQuoteFailed;
    }
    if !input.liquidity_ok {
        return InsufficientLiquidity;
    }
    if !input.borrow_liquidity_ok {
        return InsufficientBorrowLiquidity;
    }
    if input.gross_edge_raw <= 0 {
        return UnprofitableGross;
    }
    // Waterfall against the configured minimum: attribute a below-minimum
    // result to the first stage that dropped the cumulative value under
    // the minimum (zero-crossings are the special case min == 0 stages).
    if input.after_flash_fee_raw < input.min_required_net_raw && input.after_flash_fee_raw <= 0 {
        return UnprofitableAfterFlashFee;
    }
    if input.after_network_fees_raw < input.min_required_net_raw
        && input.after_network_fees_raw <= 0
    {
        return UnprofitableAfterNetworkFees;
    }
    if input.net_profit_raw <= 0 {
        return UnprofitableAfterJito;
    }
    if input.net_profit_raw < input.min_required_net_raw {
        // Positive but below the configured floor: blame the first stage
        // whose cumulative value already fell below the floor.
        if input.after_flash_fee_raw < input.min_required_net_raw {
            return UnprofitableAfterFlashFee;
        }
        if input.after_network_fees_raw < input.min_required_net_raw {
            return UnprofitableAfterNetworkFees;
        }
        return UnprofitableAfterJito;
    }
    if input.wallet_funding_known_insufficient {
        return InsufficientWalletFunding;
    }
    if !input.optimizer_verified {
        return OptimizerUnverified;
    }
    if input.simulation_verified {
        ProfitableShadow
    } else {
        ProvisionalProfitable
    }
}

/// Topology of one candidate arbitrage loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArbLoop {
    /// kLend reserve providing the flash loan.
    pub flash_reserve: Pubkey,
    /// Loan asset mint (must equal the reserve's liquidity mint).
    pub loan_mint: Pubkey,
    /// First DLMM pool: loan_mint -> mid_mint.
    pub pool_a: Pubkey,
    /// Second DLMM pool: mid_mint -> loan_mint.
    pub pool_b: Pubkey,
}

/// Direction of one pool leg, derived from pool mints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegDirection {
    /// Swap direction for this leg (`SwapForY::X_TO_Y` sells X for Y; `Y_TO_X` sells Y for X).
    pub swap_for_y: SwapForY,
    /// Mint sold / paid into this leg.
    pub input_mint: Pubkey,
    /// Mint bought / received from this leg.
    pub output_mint: Pubkey,
}

/// Full evaluation of one loop at one loan size, with all costs accounted.
#[derive(Debug, Clone)]
pub struct ArbPlan {
    /// Loop topology evaluated: flash reserve, loan mint, and both pools.
    pub loop_def: ArbLoop,
    /// Flash-loan principal borrowed, in raw loan-mint units.
    pub loan_amount: u64,
    /// Flash-loan terms for `loan_amount` (origination fee and repayment inputs).
    pub flash_terms: FlashLoanTerms,
    /// Exact quote of the first swap (`pool_a`: loan mint to mid mint) at `loan_amount`.
    pub leg_a: ProtocolQuote,
    /// Exact quote of the second swap (`pool_b`: mid mint back to loan mint) at the first leg's output.
    pub leg_b: ProtocolQuote,
    /// Derived input/output mints and direction of the first leg.
    pub leg_a_direction: LegDirection,
    /// Derived input/output mints and direction of the second leg.
    pub leg_b_direction: LegDirection,
    /// Repayment required in raw loan-mint units (principal + origination fee).
    pub total_repayment: u64,
    /// External lamport costs counted into net profit (network + priority + tip).
    pub cost_lamports: u64,
    /// `final_X - total_repayment` (>= 0 for a feasible loop).
    pub gross_profit_raw: i128,
    /// Conservative net profit in raw loan-mint units after lamport costs.
    pub net_profit_raw: i128,
    /// Fee breakdown for observability and reconciliation only. Swap and
    /// Token-2022 fees already affect each quote's net `amount_out`; this
    /// ledger must never be subtracted from `net_profit_raw` again.
    pub fee_ledger: FeeLedger,
    /// Combined provenance of the state used for all quotes.
    pub provenance: QuoteProvenance,
}

impl ArbPlan {
    /// Pre-flash-fee gross edge (`final_out - borrowed principal`):
    /// `gross_profit_raw + origination_fee`. The waterfall deducts the
    /// flash fee from this value exactly once.
    pub fn gross_edge_raw(&self) -> Option<i128> {
        self.gross_profit_raw
            .checked_add(i128::from(self.flash_terms.origination_fee))
    }

    /// Canonical net profit in lamports (the single accounting currency
    /// for cross-route ranking and thresholds). `None` when no fresh
    /// valuation ratio is available — never treated as zero.
    pub fn net_profit_lamports(&self, raw_per_lamport: Option<(u64, u64)>) -> Option<i128> {
        costs::convert_loan_raw_to_lamports(self.net_profit_raw, raw_per_lamport)
    }

    /// Canonical gross profit in lamports (same conversion as net).
    pub fn gross_profit_lamports(&self, raw_per_lamport: Option<(u64, u64)>) -> Option<i128> {
        costs::convert_loan_raw_to_lamports(self.gross_profit_raw, raw_per_lamport)
    }

    /// Reprice transaction-level lamport costs while preserving the exact AMM
    /// quotes, flash-loan terms and state provenance. Safe for dynamic tip
    /// changes because the tip does not alter either swap's input/output.
    /// External fee entries are rebuilt so repeated calls cannot double-count.
    pub fn reprice_external_costs(&mut self, costs: &ExternalCosts) -> ArbResult<()> {
        let cost_lamports = costs.total_lamports()?;
        let cost_in_loan_units = convert_costs_conservative(
            cost_lamports,
            &self.loop_def.loan_mint,
            costs.raw_per_lamport,
        )?;
        let cost_in_loan_i128 =
            i128::try_from(cost_in_loan_units).map_err(|_| MathError::NotU64)?;
        let net_profit_raw = self
            .gross_profit_raw
            .checked_sub(cost_in_loan_i128)
            .ok_or(MathError::SubUnderflow)?;

        self.fee_ledger.retain_non_lamport_denominated();
        if costs.network_fee_lamports > 0 {
            self.fee_ledger.add(
                FeeComponent::NetworkFeeLamports,
                costs.network_fee_lamports,
                Pubkey::default(),
            );
        }
        if costs.priority_fee_lamports > 0 {
            self.fee_ledger.add(
                FeeComponent::PriorityFeeLamports,
                costs.priority_fee_lamports,
                Pubkey::default(),
            );
        }
        if costs.tip_lamports > 0 {
            self.fee_ledger.add(
                FeeComponent::JitoTipLamports,
                costs.tip_lamports,
                Pubkey::default(),
            );
        }
        self.cost_lamports = cost_lamports;
        self.net_profit_raw = net_profit_raw;
        Ok(())
    }
}

/// Derive a leg direction from pool mints. The leg must consume `input_mint`;
/// when `expected_output_mint` is `Some`, the pool must produce exactly that
/// mint (used for the closing leg); anything else is a topology error.
pub fn derive_leg_direction(
    dex: &dyn DexAdapter,
    pool: &Pubkey,
    view: &SnapshotView,
    input_mint: &Pubkey,
    expected_output_mint: Option<&Pubkey>,
) -> ArbResult<LegDirection> {
    let pair = dex.pool_mints(pool, view)?;
    let swap_for_y = if pair.x == *input_mint {
        if let Some(expected) = expected_output_mint {
            if pair.y != *expected {
                return Err(ArbError::Routing(format!(
                    "pool {pool}: mints ({}, {}) do not connect {} -> {}",
                    pair.x, pair.y, input_mint, expected
                )));
            }
        }
        SwapForY::X_TO_Y
    } else if pair.y == *input_mint {
        if let Some(expected) = expected_output_mint {
            if pair.x != *expected {
                return Err(ArbError::Routing(format!(
                    "pool {pool}: mints ({}, {}) do not connect {} -> {}",
                    pair.x, pair.y, input_mint, expected
                )));
            }
        }
        SwapForY::Y_TO_X
    } else {
        return Err(ArbError::Routing(format!(
            "pool {pool}: input mint {input_mint} not in pool"
        )));
    };
    let output_mint = if swap_for_y.0 { pair.y } else { pair.x };
    Ok(LegDirection {
        swap_for_y,
        input_mint: *input_mint,
        output_mint,
    })
}

/// Convert lamport costs into loan-asset units, conservatively rounding up.
/// `raw_per_lamport = num / den` expressed as a fraction of loan-mint raw
/// units per lamport. Rejects when costs exist but no valuation is available.
pub fn convert_costs_conservative(
    cost_lamports: u64,
    loan_mint: &Pubkey,
    raw_per_lamport: Option<(u64, u64)>,
) -> ArbResult<u128> {
    if cost_lamports == 0 {
        return Ok(0);
    }
    match raw_per_lamport {
        Some((num, den)) if num > 0 && den > 0 => {
            arb_math::mul_div_ceil(u128::from(cost_lamports), u128::from(num), u128::from(den))
                .map_err(ArbError::from)
        }
        _ => Err(ArbError::Risk(RiskRejection::UnknownFeeInput(format!(
            "lamport cost {cost_lamports} cannot be valued in {loan_mint}: no price provided"
        )))),
    }
}

/// Resolve the effective minimum net profit in the borrowed mint's raw units.
/// The optional lamport floor is denominated in WSOL raw units (1 WSOL =
/// 1_000_000_000 lamports), so the same fresh valuation used for external
/// costs converts it into the loan mint with conservative ceiling rounding.
/// The raw-mint floor remains a compatible lower bound.
pub fn effective_min_net_profit_raw(
    min_net_profit_raw: i128,
    min_net_profit_lamports: u64,
    loan_mint: &Pubkey,
    raw_per_lamport: Option<(u64, u64)>,
) -> ArbResult<i128> {
    if min_net_profit_raw < 0 || min_net_profit_raw > i128::from(u64::MAX) {
        return Err(ArbError::Risk(RiskRejection::UnknownFeeInput(
            "raw minimum net-profit floor must fit u64 and cannot be negative".into(),
        )));
    }
    if min_net_profit_lamports == 0 {
        return Ok(min_net_profit_raw);
    }
    let converted =
        convert_costs_conservative(min_net_profit_lamports, loan_mint, raw_per_lamport)?;
    let converted = i128::try_from(converted).map_err(|_| MathError::NotU64)?;
    Ok(min_net_profit_raw.max(converted))
}

/// Two pools that trade the same mint must record the same token program and
/// the same decimals. A missing identity is a rejection, not a skip.
pub(crate) fn require_same_mint_identity(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    mint: &Pubkey,
    left_pool: &Pubkey,
    right_pool: &Pubkey,
) -> ArbResult<()> {
    let left = dex.mint_identity(left_pool, view, mint)?;
    let right = dex.mint_identity(right_pool, view, mint)?;
    if left != right {
        return Err(ArbError::Routing(format!(
            "mint {mint} identity mismatch: pool {left_pool} program {} decimals {} vs pool {right_pool} program {} decimals {}",
            left.token_program, left.decimals, right.token_program, right.decimals
        )));
    }
    Ok(())
}

/// Pre-resolved, loan-size-invariant loop directions and mint-identity checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedLoopDirections {
    pub dir_a: LegDirection,
    pub dir_b: LegDirection,
}

/// Resolve and validate loop topology, leg directions, and mint identities
/// once per `(loop_def, view)` so candidate-sizing searches do not repeat
/// invariant pool/mint decodes for every loan amount.
pub(crate) fn resolve_loop_directions(
    loop_def: &ArbLoop,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
) -> ArbResult<ResolvedLoopDirections> {
    view.coherent(0).map_err(ArbError::from)?;
    if loop_def.pool_a == loop_def.pool_b {
        return Err(ArbError::Routing(format!(
            "pool_a and pool_b cannot be identical ({})",
            loop_def.pool_a
        )));
    }

    let dir_a = derive_leg_direction(dex, &loop_def.pool_a, view, &loop_def.loan_mint, None)?;

    // The mid mint must differ from the loan mint; otherwise the loop is a
    // self-swap and cannot create profit.
    if dir_a.output_mint == loop_def.loan_mint {
        return Err(ArbError::Routing(
            "leg A output equals the loan mint; loop is degenerate".into(),
        ));
    }

    // Resolve pool B before comparing mint identity. A pool that does not
    // list the mint is a routing disconnect, not an identity mismatch.
    let dir_b = derive_leg_direction(
        dex,
        &loop_def.pool_b,
        view,
        &dir_a.output_mint,
        Some(&loop_def.loan_mint),
    )?;
    require_same_mint_identity(
        dex,
        view,
        &loop_def.loan_mint,
        &loop_def.pool_a,
        &loop_def.pool_b,
    )?;
    require_same_mint_identity(
        dex,
        view,
        &dir_a.output_mint,
        &loop_def.pool_a,
        &loop_def.pool_b,
    )?;

    Ok(ResolvedLoopDirections { dir_a, dir_b })
}

/// Evaluate the full loop at `loan_amount` on a coherent view.
/// `costs` are the external per-transaction costs (network + priority + tip)
/// the executor intends to pay; each component is recorded in the plan's fee
/// ledger and converted into loan-mint units conservatively (ceiling).
#[allow(clippy::too_many_arguments)]
pub fn evaluate_loop(
    loop_def: &ArbLoop,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_amount: u64,
    costs: &ExternalCosts,
) -> ArbResult<ArbPlan> {
    let resolved = resolve_loop_directions(loop_def, dex, view)?;
    evaluate_loop_with_directions(
        loop_def,
        &resolved,
        flash_source,
        dex,
        view,
        loan_amount,
        costs,
    )
}

struct LoopQuoteBundle {
    flash_terms: FlashLoanTerms,
    leg_a: ProtocolQuote,
    leg_b: ProtocolQuote,
    total_repayment: u64,
    cost_lamports: u64,
    gross_profit_raw: i128,
    net_profit_raw: i128,
}

#[allow(clippy::too_many_arguments)]
fn quote_and_compute_loop_economics(
    loop_def: &ArbLoop,
    resolved: &ResolvedLoopDirections,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_amount: u64,
    costs: &ExternalCosts,
) -> ArbResult<LoopQuoteBundle> {
    if loan_amount == 0 {
        return Err(ArbError::Protocol("loan amount is zero".into()));
    }

    let flash_terms = flash_source.flash_loan_terms(&loop_def.flash_reserve, view, loan_amount)?;
    flash_terms.validate()?;
    if flash_terms.principal != loan_amount {
        return Err(ArbError::Routing(format!(
            "flash-loan principal {} does not match requested loan amount {loan_amount}",
            flash_terms.principal
        )));
    }
    if flash_terms.mint != loop_def.loan_mint {
        return Err(ArbError::Routing(format!(
            "reserve liquidity mint {} does not match loop loan mint {}",
            flash_terms.mint, loop_def.loan_mint
        )));
    }

    let dir_a = resolved.dir_a;
    let dir_b = resolved.dir_b;

    let leg_a = dex.quote_exact_in(&loop_def.pool_a, view, loan_amount, dir_a.swap_for_y)?;
    leg_a.validate_exact_in(
        loan_amount,
        &dir_a.input_mint,
        &dir_a.output_mint,
        dir_a.swap_for_y,
    )?;
    let leg_b = dex.quote_exact_in(&loop_def.pool_b, view, leg_a.amount_out, dir_b.swap_for_y)?;
    leg_b.validate_exact_in(
        leg_a.amount_out,
        &dir_b.input_mint,
        &dir_b.output_mint,
        dir_b.swap_for_y,
    )?;

    let total_repayment = flash_terms.total_repayment().map_err(ArbError::from)?;
    let cost_lamports = costs.total_lamports()?;
    // Both quote.amount_out values are already net of the fees charged by
    // their adapters. Therefore DEX/transfer fee ledger entries below are
    // diagnostic only; only flash repayment and external lamport costs are
    // subtracted here.
    let gross = i128::from(leg_b.amount_out) - i128::from(total_repayment);
    let cost_in_loan_units =
        convert_costs_conservative(cost_lamports, &loop_def.loan_mint, costs.raw_per_lamport)?;
    // Canonical waterfall: gross_edge (pre-flash) - flash fee - external.
    // gross_edge == gross + flash_fee, so this is algebraically the
    // post-repayment gross minus external costs, with one subtraction path.
    let gross_edge = gross
        .checked_add(i128::from(flash_terms.origination_fee))
        .ok_or(MathError::AddOverflow)?;
    let net = costs::net_profit_waterfall(
        gross_edge,
        flash_terms.origination_fee,
        i128::try_from(cost_in_loan_units).map_err(|_| MathError::NotU64)?,
    )
    .ok_or(MathError::SubUnderflow)?;

    Ok(LoopQuoteBundle {
        flash_terms,
        leg_a,
        leg_b,
        total_repayment,
        cost_lamports,
        gross_profit_raw: gross,
        net_profit_raw: net,
    })
}

/// Lightweight exact-quote economics probe used during candidate search so
/// intermediate candidates do not allocate `FeeLedger` or `QuoteProvenance`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn probe_loop_economics(
    loop_def: &ArbLoop,
    resolved: &ResolvedLoopDirections,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_amount: u64,
    costs: &ExternalCosts,
) -> ArbResult<(i128, i128)> {
    let bundle = quote_and_compute_loop_economics(
        loop_def,
        resolved,
        flash_source,
        dex,
        view,
        loan_amount,
        costs,
    )?;
    Ok((bundle.gross_profit_raw, bundle.net_profit_raw))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_loop_with_directions(
    loop_def: &ArbLoop,
    resolved: &ResolvedLoopDirections,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_amount: u64,
    costs: &ExternalCosts,
) -> ArbResult<ArbPlan> {
    let LoopQuoteBundle {
        flash_terms,
        leg_a,
        leg_b,
        total_repayment,
        cost_lamports,
        gross_profit_raw: gross,
        net_profit_raw: net,
    } = quote_and_compute_loop_economics(
        loop_def,
        resolved,
        flash_source,
        dex,
        view,
        loan_amount,
        costs,
    )?;
    let dir_a = resolved.dir_a;
    let dir_b = resolved.dir_b;

    let mut fee_ledger = FeeLedger::new();
    for (quote, direction) in [(&leg_a, &dir_a), (&leg_b, &dir_b)] {
        fee_ledger.add(FeeComponent::DexFee, quote.fee, quote.fee_mint);
        fee_ledger.add(
            FeeComponent::DexProtocolFee,
            quote.protocol_fee,
            quote.fee_mint,
        );
        fee_ledger.add(
            FeeComponent::DexCreatorFee,
            quote.creator_fee,
            quote.creator_fee_mint,
        );
        fee_ledger.add(
            FeeComponent::TokenTransferFee,
            quote.input_transfer_fee,
            direction.input_mint,
        );
        fee_ledger.add(
            FeeComponent::TokenTransferFee,
            quote.output_transfer_fee,
            direction.output_mint,
        );
    }
    fee_ledger.add(
        FeeComponent::KaminoOriginationFee,
        flash_terms.origination_fee,
        loop_def.loan_mint,
    );
    if costs.network_fee_lamports > 0 {
        fee_ledger.add(
            FeeComponent::NetworkFeeLamports,
            costs.network_fee_lamports,
            Pubkey::default(),
        );
    }
    if costs.priority_fee_lamports > 0 {
        fee_ledger.add(
            FeeComponent::PriorityFeeLamports,
            costs.priority_fee_lamports,
            Pubkey::default(),
        );
    }
    if costs.tip_lamports > 0 {
        fee_ledger.add(
            FeeComponent::JitoTipLamports,
            costs.tip_lamports,
            Pubkey::default(),
        );
    }

    let provenance = combined_provenance(
        &view.clock,
        UnixTimestampNs(now_unix_ns().0),
        [
            &flash_terms.provenance,
            &leg_a.provenance,
            &leg_b.provenance,
        ],
    );

    Ok(ArbPlan {
        loop_def: loop_def.clone(),
        loan_amount,
        flash_terms,
        leg_a,
        leg_b,
        leg_a_direction: dir_a,
        leg_b_direction: dir_b,
        total_repayment,
        cost_lamports,
        gross_profit_raw: gross,
        net_profit_raw: net,
        fee_ledger,
        provenance,
    })
}

/// Merge provenances: earliest slot, digests of all inputs (deduplicated).
pub fn combined_provenance<'a>(
    clock: &arb_types::ClockContext,
    computed_at_ns: UnixTimestampNs,
    provenances: impl IntoIterator<Item = &'a QuoteProvenance>,
) -> QuoteProvenance {
    let mut digests: Vec<(Pubkey, u64)> = Vec::new();
    let mut slot: Option<arb_types::Slot> = None;
    for p in provenances {
        slot = Some(match slot {
            Some(cur) => cur.min(p.slot),
            None => p.slot,
        });
        if !p.account_digests.is_empty() {
            digests.extend_from_slice(&p.account_digests);
        }
    }
    if digests.len() > 1 {
        digests.sort_unstable();
        digests.dedup();
    }
    QuoteProvenance {
        slot: slot.unwrap_or(clock.slot),
        provider: arb_types::ProviderId::new("strategy-composition"),
        account_digests: digests,
        computed_at_ns,
    }
}

#[cfg(test)]
mod external_cost_repricing_tests {
    use super::*;
    use arb_types::{ProviderId, Slot};

    fn provenance() -> QuoteProvenance {
        QuoteProvenance {
            slot: Slot(7),
            provider: ProviderId::new("unit-test"),
            account_digests: Vec::new(),
            computed_at_ns: UnixTimestampNs(1),
        }
    }

    fn quote() -> ProtocolQuote {
        ProtocolQuote {
            amount_out: 100,
            consumed_input: 100,
            fee: 1,
            protocol_fee: 0,
            creator_fee: 0,
            fee_mint: Pubkey::default(),
            creator_fee_mint: Pubkey::default(),
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            spot_price_x64: None,
            execution_price_x64: None,
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            swap_for_y: SwapForY::X_TO_Y,
            end_bin: None,
            traversed_aux_accounts: Vec::new(),
            required_accounts: Vec::new(),
            provenance: provenance(),
        }
    }

    fn plan() -> ArbPlan {
        let mint = Pubkey::new_unique();
        let mut fee_ledger = FeeLedger::new();
        fee_ledger.add(FeeComponent::DexFee, 2, mint);
        fee_ledger.add(FeeComponent::NetworkFeeLamports, 99, Pubkey::default());
        ArbPlan {
            loop_def: ArbLoop {
                flash_reserve: Pubkey::new_unique(),
                loan_mint: mint,
                pool_a: Pubkey::new_unique(),
                pool_b: Pubkey::new_unique(),
            },
            loan_amount: 100,
            flash_terms: FlashLoanTerms {
                principal: 100,
                repay_amount: 100,
                origination_fee: 1,
                mint,
                required_accounts: Vec::new(),
                provenance: provenance(),
            },
            leg_a: quote(),
            leg_b: quote(),
            leg_a_direction: LegDirection {
                swap_for_y: SwapForY::X_TO_Y,
                input_mint: mint,
                output_mint: Pubkey::new_unique(),
            },
            leg_b_direction: LegDirection {
                swap_for_y: SwapForY::Y_TO_X,
                input_mint: Pubkey::new_unique(),
                output_mint: mint,
            },
            total_repayment: 101,
            cost_lamports: 99,
            gross_profit_raw: 1_000,
            net_profit_raw: 802,
            fee_ledger,
            provenance: provenance(),
        }
    }

    #[test]
    fn flash_fee_is_subtracted_exactly_once_in_plan_net() {
        // Regression (solana-info A1 analogue): final_out=2000,
        // principal=1000, flash fee=10, no external costs =>
        // net = 2000 - 1000 - 10 = 990. gross_profit_raw is already
        // post-repayment (2000 - 1010 = 990); gross_edge_raw() re-adds
        // the fee (back to the principal basis, 1000) so the single
        // waterfall deduction lands exactly once. A double subtraction
        // would report 980 instead.
        let mut plan = plan();
        plan.flash_terms.principal = 1_000;
        plan.flash_terms.repay_amount = 1_010;
        plan.flash_terms.origination_fee = 10;
        plan.gross_profit_raw = 990;
        assert_eq!(plan.gross_edge_raw(), Some(1_000));
        let net = costs::net_profit_waterfall(plan.gross_edge_raw().unwrap(), 10, 0);
        assert_eq!(net, Some(990));
    }

    #[test]
    fn dynamic_tip_repricing_preserves_quote_fees_and_replaces_external_costs() {
        let mut plan = plan();
        let costs = ExternalCosts {
            network_fee_lamports: 5,
            priority_fee_lamports: 2,
            tip_lamports: 3,
            raw_per_lamport: Some((2, 1)),
        };
        plan.reprice_external_costs(&costs).unwrap();
        assert_eq!(plan.cost_lamports, 10);
        assert_eq!(plan.net_profit_raw, 980);
        assert_eq!(plan.fee_ledger.total_lamports(), 10);
        assert_eq!(plan.fee_ledger.total_for(&plan.loop_def.loan_mint), 2);

        let updated = ExternalCosts {
            tip_lamports: 5,
            ..costs
        };
        plan.reprice_external_costs(&updated).unwrap();
        assert_eq!(plan.cost_lamports, 12);
        assert_eq!(plan.net_profit_raw, 976);
        assert_eq!(plan.fee_ledger.total_lamports(), 12);
        assert_eq!(
            plan.fee_ledger
                .entries()
                .iter()
                .filter(|entry| entry.component == FeeComponent::JitoTipLamports)
                .count(),
            1,
        );
    }

    #[test]
    fn repricing_rejects_unvalued_nonzero_lamport_costs_without_mutation() {
        let mut plan = plan();
        let original_cost = plan.cost_lamports;
        let original_net = plan.net_profit_raw;
        let result = plan.reprice_external_costs(&ExternalCosts {
            network_fee_lamports: 5,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            raw_per_lamport: None,
        });
        assert!(result.is_err());
        assert_eq!(plan.cost_lamports, original_cost);
        assert_eq!(plan.net_profit_raw, original_net);
    }
}

#[cfg(test)]
mod mint_identity_tests {
    use super::{require_same_mint_identity, resolve_loop_directions, ArbLoop};
    use arb_errors::ArbResult;
    use arb_protocol_interface::{DexAdapter, DiscoveredKeys, MintIdentity, ProtocolQuote};
    use arb_types::{
        AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, UnixTimestampNs,
        WriteVersion,
    };
    use solana_instruction::Instruction;
    use solana_pubkey::Pubkey;
    use std::{collections::HashMap, sync::Arc};

    struct IdentityDex {
        left: MintIdentity,
        right: MintIdentity,
        left_pool: Pubkey,
    }

    impl DexAdapter for IdentityDex {
        fn program_id(&self) -> Pubkey {
            Pubkey::default()
        }
        fn pool_mints(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
        ) -> ArbResult<arb_types::TokenPair> {
            Err(arb_errors::ArbError::Protocol("unused".into()))
        }
        fn discover_account_keys(
            &self,
            _pool: &Pubkey,
            _bootstrap: &SnapshotView,
            _swap_for_y: arb_types::SwapForY,
        ) -> ArbResult<DiscoveredKeys> {
            Err(arb_errors::ArbError::Protocol("unused".into()))
        }
        fn quote_exact_in(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _amount_in: u64,
            _swap_for_y: arb_types::SwapForY,
        ) -> ArbResult<ProtocolQuote> {
            Err(arb_errors::ArbError::Protocol("unused".into()))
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
            Err(arb_errors::ArbError::Protocol("unused".into()))
        }
        fn mint_identity(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
            _mint: &Pubkey,
        ) -> ArbResult<MintIdentity> {
            Ok(if *pool == self.left_pool {
                self.left
            } else {
                self.right
            })
        }
    }

    fn view() -> SnapshotView {
        SnapshotView::new(
            ClockContext {
                slot: Slot(1),
                epoch: 0,
                unix_timestamp: 0,
            },
            HashMap::new(),
        )
    }

    #[test]
    fn loop_direction_resolution_rejects_incoherent_snapshot_before_pool_decode() {
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let view = SnapshotView::new(
            ClockContext {
                slot: Slot(10),
                epoch: 0,
                unix_timestamp: 0,
            },
            HashMap::from([
                (
                    pool_a,
                    AccountSnapshot {
                        pubkey: pool_a,
                        owner,
                        data: Arc::from(Vec::<u8>::new()),
                        slot: Slot(10),
                        write_version: WriteVersion(0),
                        provider: ProviderId::new("rpc-a"),
                        received_at_ns: UnixTimestampNs(0),
                    },
                ),
                (
                    pool_b,
                    AccountSnapshot {
                        pubkey: pool_b,
                        owner,
                        data: Arc::from(Vec::<u8>::new()),
                        slot: Slot(11),
                        write_version: WriteVersion(0),
                        provider: ProviderId::new("rpc-a"),
                        received_at_ns: UnixTimestampNs(0),
                    },
                ),
            ]),
        );
        let identity = MintIdentity {
            token_program: Pubkey::new_unique(),
            decimals: 9,
        };
        let dex = IdentityDex {
            left: identity,
            right: identity,
            left_pool: pool_a,
        };
        let loop_def = ArbLoop {
            flash_reserve: reserve,
            loan_mint: mint,
            pool_a,
            pool_b,
        };

        let error = resolve_loop_directions(&loop_def, &dex, &view).unwrap_err();
        assert!(error.to_string().contains("snapshot incoherent"), "{error}");
    }

    #[test]
    fn matching_mint_program_and_decimals_pass() {
        let left_pool = Pubkey::new_unique();
        let identity = MintIdentity {
            token_program: Pubkey::new_unique(),
            decimals: 6,
        };
        let dex = IdentityDex {
            left: identity,
            right: identity,
            left_pool,
        };
        require_same_mint_identity(
            &dex,
            &view(),
            &Pubkey::new_unique(),
            &left_pool,
            &Pubkey::new_unique(),
        )
        .unwrap();
    }

    #[test]
    fn different_decimals_or_token_program_reject_the_route() {
        let left_pool = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let dex = IdentityDex {
            left: MintIdentity {
                token_program: program,
                decimals: 9,
            },
            right: MintIdentity {
                token_program: program,
                decimals: 6,
            },
            left_pool,
        };
        let err = require_same_mint_identity(
            &dex,
            &view(),
            &Pubkey::new_unique(),
            &left_pool,
            &Pubkey::new_unique(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("identity mismatch"), "{err}");
    }
}

/// Shared WSOL-equivalent profit-floor conversion tests.
#[cfg(test)]
mod min_profit_floor_tests {
    use super::effective_min_net_profit_raw;
    use solana_pubkey::Pubkey;

    #[test]
    fn wsol_identity_floor_matches_lamports_and_respects_raw_floor() {
        let wsol = super::costs::WSOL_MINT;
        assert!(matches!(
            effective_min_net_profit_raw(1, 10_000, &wsol, Some((1, 1))),
            Ok(value) if value == 10_000
        ));
        assert!(matches!(
            effective_min_net_profit_raw(12_000, 10_000, &wsol, Some((1, 1))),
            Ok(value) if value == 12_000
        ));
    }

    #[test]
    fn non_wsol_floor_uses_conservative_ceiling_conversion() {
        let mint = Pubkey::new_unique();
        assert!(matches!(
            effective_min_net_profit_raw(1, 101, &mint, Some((5, 2))),
            Ok(value) if value == 253
        ));
    }

    #[test]
    fn positive_reference_floor_rejects_missing_or_invalid_price() {
        let mint = Pubkey::new_unique();
        assert!(effective_min_net_profit_raw(1, 10_000, &mint, None).is_err());
        assert!(effective_min_net_profit_raw(1, 10_000, &mint, Some((1, 0))).is_err());
    }

    #[test]
    fn zero_reference_floor_keeps_legacy_raw_threshold_without_an_oracle() {
        let mint = Pubkey::new_unique();
        assert!(matches!(
            effective_min_net_profit_raw(42, 0, &mint, None),
            Ok(value) if value == 42
        ));
    }
}

#[cfg(test)]
mod fee_snapshot_tests {
    use super::*;

    fn params(billed: u64, priority: u64, tip: u64, bundle_enabled: bool) -> V1FeeSnapshotParams {
        V1FeeSnapshotParams {
            lamports_per_signature: 5_000,
            billed_signature_count: billed,
            priority_fee_lamports: priority,
            jito_tip_lamports: tip,
            bundle_enabled,
            compute_unit_limit: Some(400_000),
            priority_fee_source: "test".to_string(),
            jito_tip_source: "test".to_string(),
            observation_timestamp_ms: 1_700_000_000_000,
            fallback_flags: FeeFallbackFlags::default(),
            base_fee_defaulted: true,
        }
    }

    #[test]
    fn base_fee_scales_with_billed_signatures_one_and_many() {
        // One required signer.
        let one = FeeSnapshot::v1(params(1, 0, 0, false)).unwrap();
        assert_eq!(one.base_fee_lamports, 5_000);
        assert_eq!(one.total_lamports().unwrap(), 5_000);
        // Two signers + one precompile verification = 3 billed.
        let three = FeeSnapshot::v1(params(3, 25_000, 1_000, true)).unwrap();
        assert_eq!(three.base_fee_lamports, 15_000);
        assert_eq!(three.signature_count, 3);
        // Total counts each component exactly once.
        assert_eq!(three.total_lamports().unwrap(), 15_000 + 25_000 + 1_000);
        assert_eq!(
            three.to_external_costs(Some((1, 1))).network_fee_lamports,
            15_000
        );
    }

    #[test]
    fn base_fee_overflow_and_zero_per_signature_rejected() {
        let mut p = params(u64::MAX, 0, 0, false);
        p.lamports_per_signature = u64::MAX;
        assert!(FeeSnapshot::v1(p).is_err());
        let mut p = params(1, 0, 0, false);
        p.lamports_per_signature = 0;
        assert!(FeeSnapshot::v1(p).is_err());
        assert!(base_fee_lamports(u64::MAX, 2).is_err());
    }

    #[test]
    fn legacy_priority_fee_is_ceil_price_times_limit() {
        // 100 micro-lamports/CU * 400_000 CU = 40_000_000 / 1e6 = 40.
        assert_eq!(legacy_priority_fee_lamports(100, 400_000).unwrap(), 40);
        // Ceiling: 1 * 1 / 1e6 -> 1 lamport (never rounds to free).
        assert_eq!(legacy_priority_fee_lamports(1, 1).unwrap(), 1);
        assert_eq!(legacy_priority_fee_lamports(1, 999_999).unwrap(), 1);
        assert_eq!(legacy_priority_fee_lamports(0, 400_000).unwrap(), 0);
        // Overflow rejected, not wrapped.
        assert!(legacy_priority_fee_lamports(u64::MAX, u32::MAX).is_err());
    }

    #[test]
    fn v1_priority_is_absolute_and_never_cu_scaled() {
        // Same absolute total regardless of the CU limit it was sized for.
        let mut p = params(1, 123_456, 0, false);
        p.compute_unit_limit = Some(100_000);
        let a = FeeSnapshot::v1(p.clone()).unwrap();
        p.compute_unit_limit = Some(1_400_000);
        let b = FeeSnapshot::v1(p).unwrap();
        assert_eq!(a.priority_fee_lamports, 123_456);
        assert_eq!(b.priority_fee_lamports, 123_456);
        assert_eq!(a.transaction_version, TransactionVersion::V1);
    }

    #[test]
    fn percentile_nearest_rank_and_v1_sample_conversion() {
        let samples = [1_000u64, 2_000, 3_000, 4_000];
        assert_eq!(percentile_nearest_rank(&samples, 5_000), Some(2_000));
        assert_eq!(percentile_nearest_rank(&samples, 9_000), Some(4_000));
        assert_eq!(percentile_nearest_rank(&samples, 0), Some(1_000));
        assert_eq!(percentile_nearest_rank(&[], 9_000), None);
        // 2_000 micro/CU at p50 over 400k CU -> ceil(2_000*400_000/1e6)=800.
        let (fee, basis) =
            v1_total_from_cu_price_samples(&samples, 5_000, 400_000, 25_000, 100_000);
        // Converted 800 < flat floor 25_000: live sample floored to the
        // policy amount, labeled distinctly from a missing-sample fallback.
        assert_eq!((fee, basis), (25_000, "sample_floored_to_fallback"));
        // Hot samples: 1_000_000 micro/CU * 400_000 / 1e6 = 400_000 -> capped.
        let hot = [1_000_000u64; 4];
        let (fee, basis) = v1_total_from_cu_price_samples(&hot, 9_000, 400_000, 25_000, 100_000);
        assert_eq!((fee, basis), (100_000, "sample_converted"));
        // Empty samples: labeled fallback, never claimed dynamic.
        assert_eq!(
            v1_total_from_cu_price_samples(&[], 9_000, 400_000, 25_000, 100_000),
            (25_000, "flat_fallback")
        );
    }

    #[test]
    fn congestion_scenarios_change_priority_and_net_once() {
        // Gross edge fixed at 1_000_000 raw (WSOL identity: 1 raw = 1 lamport).
        // CU limit 400_000. p90 samples per congestion level.
        let scenarios: [(&str, Vec<u64>, u64, &str, i128); 3] = [
            (
                "low",
                vec![10; 10],
                25_000,
                // Present-but-tiny live sample floored to the policy amount:
                // distinctly labeled, never a missing-sample fallback.
                "sample_floored_to_fallback",
                1_000_000 - 5_000 - 25_000,
            ),
            (
                "normal",
                // 500_000 micro-lamports/CU * 400_000 CU / 1e6 = 200_000 lamports.
                vec![500_000; 10],
                200_000,
                "sample_converted",
                1_000_000 - 5_000 - 200_000,
            ),
            (
                "high",
                // 5_000_000 micro-lamports/CU * 400_000 CU / 1e6 = 2_000_000.
                vec![5_000_000; 10],
                2_000_000,
                "sample_converted",
                1_000_000 - 5_000 - 2_000_000,
            ),
        ];
        assert_eq!(scenarios[0].4, 970_000);
        assert_eq!(scenarios[1].4, 795_000);
        assert_eq!(scenarios[2].4, -1_005_000);
        for (_name, samples, expected_priority, expected_basis, expected_net) in &scenarios {
            let (priority, basis) =
                v1_total_from_cu_price_samples(samples, 9_000, 400_000, 25_000, 10_000_000);
            assert_eq!(basis, *expected_basis);
            assert_eq!(priority, *expected_priority);
            let snap = FeeSnapshot::v1(params(1, priority, 0, false)).unwrap();
            let net = 1_000_000i128 - i128::from(snap.total_lamports().unwrap());
            assert_eq!(net, *expected_net);
        }
    }

    #[test]
    fn tip_with_bundles_disabled_rejected_and_zero_tip_allowed() {
        assert!(FeeSnapshot::v1(params(1, 0, 1_000, false)).is_err());
        let ok = FeeSnapshot::v1(params(1, 0, 0, false)).unwrap();
        assert_eq!(ok.jito_tip_lamports, 0);
        assert!(FeeSnapshot::v1(params(1, 0, 1_000, true)).is_ok());
    }

    #[test]
    fn snapshot_immutable_repricings_and_validation() {
        let snap = FeeSnapshot::v1(params(1, 25_000, 0, true)).unwrap();
        let repriced = snap.with_jito_tip(7_500, "jito-tip-floor-percentile");
        // Original unchanged (immutability); repriced carries the new tip.
        assert_eq!(snap.jito_tip_lamports, 0);
        assert_eq!(repriced.jito_tip_lamports, 7_500);
        assert_eq!(repriced.priority_fee_lamports, 25_000);
        // Exact match passes; any divergence rejects.
        assert!(repriced.validate_against(5_000, 25_000, 7_500).is_ok());
        assert!(repriced.validate_against(5_000, 25_000, 0).is_err());
        assert!(repriced.validate_against(10_000, 25_000, 7_500).is_err());
        assert!(repriced.validate_against(5_000, 26_000, 7_500).is_err());
        // Priority reprice likewise leaves the source snapshot intact.
        let repriced2 = repriced.with_priority_fee(30_000, "measured-cu-reprice");
        assert_eq!(repriced.priority_fee_lamports, 25_000);
        assert_eq!(repriced2.total_lamports().unwrap(), 5_000 + 30_000 + 7_500);
    }

    fn profitable_inputs() -> ProfitabilityInputs {
        // gross 1_000_000 -> after flash fee 990_000 -> after network
        // fees 970_000 -> after Jito tip 960_000 (all raw units).
        ProfitabilityInputs {
            route_valid: true,
            market_fresh: true,
            exact_quote_ok: true,
            liquidity_ok: true,
            borrow_liquidity_ok: true,
            wallet_funding_known_insufficient: false,
            optimizer_verified: true,
            simulation_verified: true,
            gross_edge_raw: 1_000_000,
            after_flash_fee_raw: 990_000,
            after_network_fees_raw: 970_000,
            net_profit_raw: 960_000,
            min_required_net_raw: 100_000,
        }
    }

    #[test]
    fn classification_profitable_shadow_requires_simulation() {
        let input = profitable_inputs();
        assert_eq!(
            classify_profitability(&input),
            ProfitabilityClassification::ProfitableShadow
        );
        assert!(classify_profitability(&input).is_profitable_shadow());
        // Without independent re-evaluation it stays merely provisional.
        let provisional = ProfitabilityInputs {
            simulation_verified: false,
            ..input
        };
        assert_eq!(
            classify_profitability(&provisional),
            ProfitabilityClassification::ProvisionalProfitable
        );
        // Labels are the spec's stable snake-case strings.
        assert_eq!(
            ProfitabilityClassification::ProfitableShadow.as_str(),
            "PROFITABLE_SHADOW"
        );
        assert_eq!(
            ProfitabilityClassification::ProvisionalProfitable.as_str(),
            "PROVISIONAL_PROFITABLE"
        );
    }

    #[test]
    fn classification_waterfall_attributes_each_cost_stage() {
        let base = profitable_inputs();
        let gross = ProfitabilityInputs {
            gross_edge_raw: 0,
            ..base
        };
        assert_eq!(
            classify_profitability(&gross),
            ProfitabilityClassification::UnprofitableGross
        );
        let flash = ProfitabilityInputs {
            after_flash_fee_raw: -1,
            ..base
        };
        assert_eq!(
            classify_profitability(&flash),
            ProfitabilityClassification::UnprofitableAfterFlashFee
        );
        let network = ProfitabilityInputs {
            after_network_fees_raw: 0,
            net_profit_raw: -10_000,
            ..base
        };
        assert_eq!(
            classify_profitability(&network),
            ProfitabilityClassification::UnprofitableAfterNetworkFees
        );
        let jito = ProfitabilityInputs {
            net_profit_raw: -1,
            ..base
        };
        assert_eq!(
            classify_profitability(&jito),
            ProfitabilityClassification::UnprofitableAfterJito
        );
    }

    #[test]
    fn classification_below_minimum_blames_first_stage_under_floor() {
        let base = profitable_inputs();
        // Positive net (50_000) below the 100_000 floor, but every stage
        // stayed above the floor until the Jito tip.
        let tip_caused = ProfitabilityInputs {
            net_profit_raw: 50_000,
            ..base
        };
        assert_eq!(
            classify_profitability(&tip_caused),
            ProfitabilityClassification::UnprofitableAfterJito
        );
        // Flash fee alone dropped the cumulative value below the floor.
        let flash_caused = ProfitabilityInputs {
            after_flash_fee_raw: 80_000,
            after_network_fees_raw: 60_000,
            net_profit_raw: 50_000,
            ..base
        };
        assert_eq!(
            classify_profitability(&flash_caused),
            ProfitabilityClassification::UnprofitableAfterFlashFee
        );
        // Exactly at the floor is profitable (>= required minimum).
        let at_floor = ProfitabilityInputs {
            net_profit_raw: 100_000,
            ..base
        };
        assert_eq!(
            classify_profitability(&at_floor),
            ProfitabilityClassification::ProfitableShadow
        );
    }

    #[test]
    fn classification_structural_failures_outrank_economics() {
        let base = profitable_inputs();
        let cases = [
            (
                ProfitabilityInputs {
                    route_valid: false,
                    ..base
                },
                ProfitabilityClassification::InvalidRoute,
            ),
            (
                ProfitabilityInputs {
                    market_fresh: false,
                    ..base
                },
                ProfitabilityClassification::StaleMarketData,
            ),
            (
                ProfitabilityInputs {
                    exact_quote_ok: false,
                    ..base
                },
                ProfitabilityClassification::ExactQuoteFailed,
            ),
            (
                ProfitabilityInputs {
                    liquidity_ok: false,
                    ..base
                },
                ProfitabilityClassification::InsufficientLiquidity,
            ),
            (
                ProfitabilityInputs {
                    borrow_liquidity_ok: false,
                    ..base
                },
                ProfitabilityClassification::InsufficientBorrowLiquidity,
            ),
            (
                ProfitabilityInputs {
                    wallet_funding_known_insufficient: true,
                    ..base
                },
                ProfitabilityClassification::InsufficientWalletFunding,
            ),
            (
                ProfitabilityInputs {
                    optimizer_verified: false,
                    ..base
                },
                ProfitabilityClassification::OptimizerUnverified,
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(classify_profitability(&input), expected);
        }
        // Even a deeply negative candidate reports its structural failure.
        let structural = ProfitabilityInputs {
            exact_quote_ok: false,
            gross_edge_raw: -5,
            net_profit_raw: -9,
            ..base
        };
        assert_eq!(
            classify_profitability(&structural),
            ProfitabilityClassification::ExactQuoteFailed
        );
    }

    #[test]
    fn snapshot_projection_reprices_without_double_counting() {
        // Repricing a plan twice from the same snapshot is idempotent:
        // ExternalCosts are rebuilt from the snapshot, never accumulated.
        let snap = FeeSnapshot::v1(params(2, 25_000, 1_000, true)).unwrap();
        let costs_a = snap.to_external_costs(Some((1, 1)));
        let costs_b = snap.to_external_costs(Some((1, 1)));
        assert_eq!(costs_a, costs_b);
        assert_eq!(costs_a.total_lamports().unwrap(), 10_000 + 25_000 + 1_000);
    }
}
