//! Engine orchestration: account store -> coherent view -> analytical sizing ->
//! risk gate -> composition -> sealing -> simulation-first execution.
//!
//! The engine is pure orchestration: every protocol decision lives in the
//! adapters, every math decision in `arb-strategy`, every safety decision in
//! the risk gate and executor. Each cycle is driven by injected transports, so
//! the whole pipeline is testable offline against fixtures.

use crate::funnel::DiscoveryFunnel;
use crate::landing::LandingTracker;
use crate::tip_floor::TipFloorSource;
use crate::{ExecutionOutcome, Executor};
use arb_config::{RiskConfig, StrategyConfig};
use arb_errors::{ArbError, ArbResult};
use arb_protocol_interface::{DexAdapter, FlashLoanSource, ProtocolQuote};
use arb_state::AccountStore;
use arb_strategy::costs::{OracleQuote, PriceOracle};
use arb_strategy::optimizer::SizingBounds;
use arb_strategy::risk::{PoolExposureLedger, RiskLedger};
use arb_strategy::ArbLoop;
use arb_types::FeeEntry;
use std::sync::Arc;

mod config;
mod cycle;
mod discovery;
mod multihop;
mod reprice;
mod seal;

/// Upper bound on discovery->fetch rounds before a view is rejected. Discovery
/// can reveal new accounts (bitmap extensions, additional bin/tick arrays) only
/// after the previous round's accounts are present, so the key set must reach a
/// fixpoint; a non-converging set means the working set cannot be made coherent
/// and the loop must not be quoted on partial state.
const MAX_DISCOVERY_ROUNDS: usize = 8;

/// Exact-quote budget for ranking every ready multi-hop route before selecting
/// one for the full execution sizing pass.
const MULTI_HOP_PRESELECT_CANDIDATES: usize = 12;
/// Anti-spam priority-fee ceiling (lamports) when Jito bundle dispatch +
/// tipping is active, because bundle inclusion is decided by the Jito tip.
const BUNDLE_PRIORITY_FEE_ANTI_SPAM_LAMPORTS: u64 = 1_000;
/// Dynamic-tip convergence is deterministic and normally settles in 1-2
/// passes; bound pathological integer-rounding oscillations.
const MAX_DYNAMIC_TIP_SIZING_PASSES: usize = 4;

/// Derive a legal loan-size domain from the live reserve liquidity and the
/// operator's risk notional. Unknown reserve capacity is never treated as an
/// unbounded or zero-fee loan.
pub(crate) fn reserve_capped_sizing_bounds(
    min_loan_amount: u64,
    _max_notional_raw: u64,
    reserve_available: Option<u64>,
) -> ArbResult<SizingBounds> {
    let reserve_available = reserve_available.ok_or_else(|| {
        ArbError::Optimizer(
            "flash reserve available liquidity is unknown; refusing loan sizing".into(),
        )
    })?;
    // No arbitrary strategic borrow cap: the sizing domain tops out at the
    // reserve's real available liquidity. Pool depth, CU, loaded-accounts,
    // and transaction-size limits are enforced by the quote optimizer and
    // V1 builder downstream. `_max_notional_raw` is retained (ignored) for
    // call-site compatibility; a finite configured value must never shrink
    // the domain below real liquidity.
    let max_loan_amount = reserve_available;
    if min_loan_amount == 0 || min_loan_amount > max_loan_amount {
        return Err(ArbError::Optimizer(format!(
            "no legal loan-size range: minimum {min_loan_amount}, reserve available {reserve_available}"
        )));
    }
    Ok(SizingBounds {
        min_loan_amount,
        max_loan_amount,
    })
}

/// Route selection must explore more than the minimum loan size, but stay
/// cheaper than the full execution sizing pass across all ready routes.
/// Keep multi-hop preselection bounded even when the execution optimizer uses
/// its adaptive/default budget. Zero means the default preselection budget.
/// Clamp operator-configured discovery convergence work to the documented
/// safety budget. Zero is treated as one round for legacy/deserialized configs;
/// config validation rejects zero on normal startup.
fn bounded_discovery_rounds(configured: usize) -> usize {
    configured.clamp(1, MAX_DISCOVERY_ROUNDS)
}

#[cfg(test)]
mod reserve_sizing_bounds_tests {
    use super::reserve_capped_sizing_bounds;

    #[test]
    fn loan_size_is_bounded_only_by_live_reserve_liquidity() {
        let by_reserve = reserve_capped_sizing_bounds(100, 1_000, Some(600)).expect("bounds");
        assert_eq!(by_reserve.min_loan_amount, 100);
        assert_eq!(by_reserve.max_loan_amount, 600);

        // A finite legacy configured notional must not shrink the domain
        // below real reserve liquidity (no arbitrary borrow cap).
        let by_reserve_only = reserve_capped_sizing_bounds(100, 500, Some(900)).expect("bounds");
        assert_eq!(by_reserve_only.max_loan_amount, 900);
    }

    #[test]
    fn unknown_or_insufficient_reserve_liquidity_fails_closed() {
        assert!(reserve_capped_sizing_bounds(100, 1_000, None).is_err());
        assert!(reserve_capped_sizing_bounds(100, 1_000, Some(99)).is_err());
        assert!(reserve_capped_sizing_bounds(100, 1_000, Some(0)).is_err());
    }
}

/// Fully wired engine over one flash-loan source and one DEX adapter.
pub struct Engine {
    /// DEX adapter used to quote and build swap instructions for every hop.
    pub dex: Arc<dyn DexAdapter>,
    /// Optional multi-DEX router used to resolve per-pool adapter verification
    /// status via [`arb_protocol_interface::MultiDexRouter::pool_verification_status`].
    pub dex_router: Option<Arc<arb_protocol_interface::MultiDexRouter>>,
    /// Flash-loan source used to borrow and repay the loan mint.
    pub flash: Arc<dyn FlashLoanSource>,
    /// Account store holding the latest known account snapshots.
    pub store: Arc<AccountStore>,
    /// Risk configuration applied by the risk gate and staleness checks.
    pub risk: RiskConfig,
    /// Strategy configuration controlling discovery and sizing.
    pub strategy: StrategyConfig,
    /// Simulation-first executor used to compose, simulate, and submit plans.
    pub executor: Executor,
    /// Jito tip accounts; when the dynamic tip is positive, one of these is
    /// chosen pseudorandomly per cycle (by slot) for the trailing transfer.
    pub tip_accounts: Vec<solana_pubkey::Pubkey>,
    /// Landed-observation V1 priority-fee estimator: the single
    /// authoritative source of the V1 total priority fee. When absent
    /// (library/test engines), the configured flat V1 fallback applies.
    /// Per-CU sample conversion is never used.
    pub v1_priority_estimator: Option<Arc<crate::v1_priority::V1PriorityEstimator>>,
    /// Optional cached Jito market tip-floor source (lamports).
    pub tip_floor_source: Option<Arc<dyn TipFloorSource>>,
    /// Optional mutable risk ledger (daily loss + trade rate). When absent,
    /// only the stateless risk gate runs.
    pub risk_ledger: Option<Arc<RiskLedger>>,
    /// Measured fee-bucketed landing probability used only for candidate
    /// ranking. Admission remains exclusively controlled by the risk gate.
    pub landing_tracker: Option<Arc<LandingTracker>>,
    /// Observed slot cadence; widens the staleness floor dynamically on slow
    /// clusters while every other risk check stays at its configured value.
    pub slot_cadence: arb_strategy::slot_cadence::SlotCadenceEstimator,
    /// Optional freshness-bounded oracle for lamports -> loan_mint valuation.
    pub price_oracle: Option<Arc<dyn PriceOracle>>,
    /// Optional per-pool notional exposure ledger.
    pub pool_exposure: Option<Arc<PoolExposureLedger>>,
    /// Network base fee per signature and ceiling guard (A1 / F11).
    pub lamports_per_signature: u64,
    /// Ceiling guard in lamports for `lamports_per_signature`.
    pub max_lamports_per_signature: u64,
    /// Optional Jito `jitodontfront` sandwich-protection account.
    pub dont_front_account: Option<solana_pubkey::Pubkey>,
    /// Optional set of WebSocket-confirmed account subscriptions shared with the
    /// runner so live unchanged accounts can be re-stamped at Clock slot.
    pub confirmed_live_keys:
        Option<Arc<std::sync::RwLock<std::collections::HashSet<solana_pubkey::Pubkey>>>>,
    /// Per-cycle discovery funnel counters (reset at cycle start).
    pub funnel: DiscoveryFunnel,
    /// Bounded CU-estimate cache keyed by route shape / bin-or-tick count.
    pub(crate) cu_estimate_cache: seal::CuEstimateCache,
}

/// Exact token flow and fee components for one quoted DEX hop.
#[derive(Debug, Clone)]
pub struct HopQuoteReport {
    /// Pool address quoted for this hop.
    pub pool: solana_pubkey::Pubkey,
    /// Mint of the token consumed by this hop.
    pub input_mint: solana_pubkey::Pubkey,
    /// Mint of the token produced by this hop.
    pub output_mint: solana_pubkey::Pubkey,
    /// Raw input amount consumed by this hop.
    pub amount_in_raw: u64,
    /// Raw output amount produced by this hop.
    pub amount_out_raw: u64,
    /// Total fee charged by this hop wrapper, in raw fee-mint units.
    pub fee_raw: u64,
    /// Mint in which `fee_raw` is denominated.
    pub fee_mint: solana_pubkey::Pubkey,
    /// Protocol-fee component of this hop, in raw fee-mint units.
    pub protocol_fee_raw: u64,
    /// Creator-fee component of this hop, in raw creator-fee-mint units.
    pub creator_fee_raw: u64,
    /// Mint in which `creator_fee_raw` is denominated.
    pub creator_fee_mint: solana_pubkey::Pubkey,
    /// Whether the creator fee is charged on the hop output instead of its input.
    pub creator_fee_on_output: bool,
    /// Input token-transfer fee withheld for this hop, in raw input-mint units.
    pub input_transfer_fee_raw: u64,
    /// Output token-transfer fee withheld for this hop, in raw output-mint units.
    pub output_transfer_fee_raw: u64,
}

fn hop_quote_report(
    pool: solana_pubkey::Pubkey,
    input_mint: solana_pubkey::Pubkey,
    output_mint: solana_pubkey::Pubkey,
    quote: &ProtocolQuote,
) -> HopQuoteReport {
    HopQuoteReport {
        pool,
        input_mint,
        output_mint,
        amount_in_raw: quote.consumed_input,
        amount_out_raw: quote.amount_out,
        fee_raw: quote.fee,
        fee_mint: quote.fee_mint,
        protocol_fee_raw: quote.protocol_fee,
        creator_fee_raw: quote.creator_fee,
        creator_fee_mint: quote.creator_fee_mint,
        creator_fee_on_output: quote.creator_fee_on_output,
        input_transfer_fee_raw: quote.input_transfer_fee,
        output_transfer_fee_raw: quote.output_transfer_fee,
    }
}

/// One engine cycle result, with everything needed for observability.
#[derive(Debug, Clone)]
pub struct CycleReport {
    /// Loop definition evaluated in this cycle.
    pub loop_def: ArbLoop,
    /// Terminal execution outcome of this cycle.
    pub outcome: ExecutionOutcome,
    /// Selected flash-loan amount, in raw loan-mint units.
    pub loan_amount: u64,
    /// Flash-loan fee for `loan_amount`, in raw loan-mint units.
    pub flash_fee_raw: u64,
    /// Total amount repayable on the flash loan, in raw loan-mint units.
    pub total_repayment_raw: u64,
    /// Per-hop quote reports for the executed route, in route order.
    pub hop_quotes: Vec<HopQuoteReport>,
    /// Net profit of the executed plan, in raw loan-mint units.
    pub net_profit_raw: i128,
    /// Gross profit before external cost deductions, in raw loan-mint units.
    pub gross_profit_raw: i128,
    /// Effective profit floor in raw loan-mint units after WSOL-equivalent conversion.
    pub min_required_profit_raw: i128,
    /// Total external execution costs charged for this plan, in lamports.
    pub cost_lamports: u64,
    /// Priority fee charged for this plan, in lamports.
    pub priority_fee_lamports: u64,
    /// Jito tip charged for this plan, in lamports.
    pub tip_lamports: u64,
    /// Borrow-size candidates evaluated by the optimizer.
    pub candidates_evaluated: usize,
    /// Borrow-size candidates rejected as infeasible by the optimizer.
    pub candidates_infeasible: usize,
    /// Elapsed nanoseconds spent in borrow-size optimization.
    pub optimization_elapsed_ns: u64,
    /// Elapsed nanoseconds spent composing and simulating the transaction.
    pub compose_simulate_elapsed_ns: u64,
    /// Elapsed nanoseconds spent signing and dispatching the transaction.
    pub sign_send_elapsed_ns: u64,
    /// Expected landing probability for this plan, in basis points.
    pub expected_p_land_bps: u16,
    /// Compute-unit limit measured for this plan.
    pub measured_cu_limit: u32,
    /// Fee entries expected to be charged for this plan.
    pub expected_fee_entries: Vec<FeeEntry>,
    /// Oracle quote used to value lamport-denominated costs, when available.
    pub oracle_quote: Option<OracleQuote>,
    /// Number of hops in the executed route.
    pub hop_count: usize,
}

/// Discovery evaluation plus optional execution report for one loop.
#[derive(Debug)]
pub struct RunOnceResult {
    /// Discovery-stage evaluation outcome for the loop.
    pub discovery: crate::loop_eval::LoopEvaluationOutcome,
    /// Execution report, present only when the loop was executed.
    pub report: Option<CycleReport>,
}

/// Oracle quote plus its derived lamport conversion price.
pub(crate) struct ResolvedOracleQuote {
    pub(crate) quote: Option<OracleQuote>,
    pub(crate) raw_per_lamport: Option<(u64, u64)>,
}

/// SplitMix64 finalizer: a cheap, well-distributed integer mix used to pick a
/// Jito tip account per cycle without an RNG dependency or any float math.
fn mix64(x: u64) -> u64 {
    let mut z = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod final_output_floor_tests {
    use arb_strategy::tx_limits::required_final_leg_output;

    #[test]
    fn final_swap_floor_covers_repayment_costs_and_minimum_net_profit() {
        // Gross = 100, net = 70 means 30 raw units of external costs.
        assert_eq!(
            required_final_leg_output(1_000, 100, 70, 20).unwrap(),
            1_050
        );
    }

    #[test]
    fn final_swap_floor_rejects_inconsistent_profit_ledger() {
        assert!(required_final_leg_output(1_000, 70, 100, 20).is_err());
    }

    #[test]
    fn final_swap_floor_checks_negative_threshold_and_overflow() {
        assert!(required_final_leg_output(1_000, 100, 70, -1).is_err());
        assert!(required_final_leg_output(u64::MAX, 100, 70, 20).is_err());
        assert!(required_final_leg_output(1_000, i128::MAX, i128::MIN, 1).is_err());
    }
}
