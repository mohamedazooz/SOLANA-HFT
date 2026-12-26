#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Typed errors and rejection reasons for the whole workspace.
//!
//! Policy (docs/07): every rejection is explicit and typed; nothing is silently
//! retried, defaulted, or swallowed.

use arb_types::SnapshotRejection;
use thiserror::Error;

pub type ArbResult<T> = Result<T, ArbError>;

#[derive(Debug, Error)]
pub enum ArbError {
    #[error("math: {0}")]
    Math(#[from] MathError),

    #[error("config: {0}")]
    Config(#[from] ConfigError),

    #[error("decode: {0}")]
    Decode(#[from] DecodeError),

    #[error("snapshot: {0}")]
    Snapshot(#[from] SnapshotRejection),

    #[error("state: {0}")]
    State(#[from] StateError),

    #[error("ingestion: {0}")]
    Ingestion(#[from] IngestionError),

    #[error("provider: {0}")]
    Provider(#[from] ProviderError),

    #[error("protocol: {0}")]
    Protocol(String),

    #[error("routing: {0}")]
    Routing(String),

    #[error("optimizer: {0}")]
    Optimizer(String),

    #[error("flash loan: {0}")]
    FlashLoan(#[from] FlashLoanError),

    #[error("transaction: {0}")]
    Transaction(#[from] TransactionError),

    #[error("simulation: {0}")]
    Simulation(#[from] SimulationError),

    #[error("risk rejection: {0}")]
    Risk(#[from] RiskRejection),

    #[error("executor: {0}")]
    Executor(String),

    #[error("io: {0}")]
    Io(#[from] std::io::Error),

    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MathError {
    #[error("checked add overflow")]
    AddOverflow,
    #[error("checked sub underflow")]
    SubUnderflow,
    #[error("checked neg overflow")]
    NegOverflow,
    #[error("checked mul overflow")]
    MulOverflow,
    #[error("division by zero")]
    DivByZero,
    #[error("value does not fit in u64")]
    NotU64,
    #[error("borrow amount is too small to cover fees")]
    BorrowTooSmall,
    #[error("invalid fixed point operand")]
    InvalidFixedOperand,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("missing required field: {0}")]
    MissingField(&'static str),
    #[error("invalid value for {field}: {reason}")]
    InvalidValue { field: &'static str, reason: String },
    #[error("live submission is not permitted in app mode {0:?}")]
    LiveSubmitForbidden(&'static str),
    #[error("live mode requires an rpc http url and a signer backend")]
    LiveModeIncomplete,
    #[error("mainnet-beta requires live-submit opt-in, signer isolation, and risk caps")]
    MainnetSafetyViolated,
    #[error("strict config rejected unknown environment variable: {0}")]
    StrictUnknownEnv(String),
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum DecodeError {
    #[error("account too short: need {need}, got {got}")]
    TooShort { need: usize, got: usize },
    #[error("unexpected discriminator: expected {expected:02x?} got {actual:02x?}")]
    Discriminator { expected: [u8; 8], actual: Vec<u8> },
    #[error("unexpected account owner: expected {expected}, got {actual}")]
    Owner { expected: String, actual: String },
    #[error("unsupported layout version: {0}")]
    UnsupportedVersion(u8),
    #[error("malformed field {field}: {reason}")]
    Malformed { field: &'static str, reason: String },
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum StateError {
    #[error("no snapshot for {0}")]
    MissingSnapshot(String),
    #[error("fork detected: {key} moved from slot {from} to lower slot {to}")]
    ForkDetected { key: String, from: u64, to: u64 },
    #[error("state marked uncertain after provider gap; rebuild required")]
    Uncertain,
    #[error("coherence violation: {0}")]
    Incoherent(String),
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum IngestionError {
    #[error("subscription channel closed")]
    ChannelClosed,
    #[error("malformed update for {0}")]
    MalformedUpdate(String),
    #[error("backpressure bound exceeded; update dropped by policy")]
    Backpressure,
}

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("rpc transport: {0}")]
    Transport(String),
    #[error("provider {0} unhealthy after repeated failures")]
    Unhealthy(String),
    #[error("no healthy provider available")]
    NoProvider,
    /// HTTP 429 from a provider. The display text keeps the "429" marker so
    /// legacy log scans still match; new code must match this variant
    /// instead of string matching. See ADR 0007.
    #[error("rpc rate limited (429); retry_after_ms={retry_after_ms:?}")]
    RateLimited { retry_after_ms: Option<u64> },
}

impl ProviderError {
    pub fn is_rate_limited(&self) -> bool {
        matches!(self, Self::RateLimited { .. })
    }
}

impl ArbError {
    /// True for typed provider rate-limit errors (HTTP 429). Replaces
    /// fragile string matching on error text (ADR 0007).
    pub fn is_rate_limited(&self) -> bool {
        matches!(self, Self::Provider(ProviderError::RateLimited { .. }))
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum FlashLoanError {
    #[error("flash loans disabled on reserve {0}")]
    Disabled(String),
    #[error("insufficient reserve liquidity: need {need}, have {have}")]
    InsufficientLiquidity { need: u64, have: u64 },
    #[error("repayment {repay} exceeds available output {available}")]
    RepaymentImpossible { repay: u64, available: u64 },
    #[error("borrow instruction index {0} not frozen before composition")]
    IndexNotFrozen(u8),
    #[error("reserve decode rejected: {0}")]
    Decode(String),
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TransactionError {
    #[error("instruction list exceeds {max} accounts (addressable)")]
    TooManyAccounts { max: usize },
    #[error("serialized message too large: {size} > {max}")]
    TooLarge { size: usize, max: usize },
    #[error("compute unit limit {cu} exceeds cap {max}")]
    ComputeBudget { cu: u32, max: u32 },
    #[error("blockhash expired or invalid")]
    Blockhash,
    #[error("flash borrow index {index} invalid for frozen instruction list of length {len}")]
    InvalidBorrowIndex { index: u8, len: usize },
    #[error("instruction compilation failed: {0}")]
    Compile(String),
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SimulationError {
    #[error("transaction simulation failed: {0}")]
    Failed(String),
    #[error("simulation reports {units} compute units, exceeding cap {max}")]
    ComputeUnits { units: u64, max: u64 },
    #[error("simulation log inspection rejected: {0}")]
    LogRejected(String),
    #[error("simulation unavailable in this mode")]
    Unavailable,
}

#[derive(Debug, Error, PartialEq, Eq, Clone)]
pub enum RiskRejection {
    #[error("kill switch engaged: {0}")]
    KillSwitch(String),
    #[error("net profit {net} below threshold {threshold}")]
    NetProfitBelowThreshold { net: i128, threshold: i128 },
    #[error("input {input} exceeds notional cap {cap}")]
    NotionalCap { input: u64, cap: u64 },
    #[error("state stale: age {age_slots} slots > {max_slots}")]
    StaleState { age_slots: u64, max_slots: u64 },
    #[error("snapshot incoherent: spread {spread_slots} slots > {max_slots}")]
    IncoherentState { spread_slots: u64, max_slots: u64 },
    #[error("required account {0} missing from snapshot")]
    MissingAccount(String),
    #[error("fee input unknown or ambiguous: {0}")]
    UnknownFeeInput(String),
    #[error("transaction constraints fail: {0}")]
    TransactionConstraints(String),
    #[error("blockhash/landing window unsafe: {0}")]
    LandingWindow(String),
    #[error("mint {0} not allowlisted")]
    MintNotAllowed(String),
    #[error("pool {0} not allowlisted")]
    PoolNotAllowed(String),
    #[error("bin array bound exceeded: need {need}, max {max}")]
    BinArrayBound { need: usize, max: usize },
    #[error("price impact {observed_bps} bps exceeds cap {limit_bps} bps")]
    PriceImpactLimit { observed_bps: u32, limit_bps: u32 },
    #[error("price impact unavailable for {unknown_legs} route legs")]
    PriceImpactUnavailable { unknown_legs: usize },
    #[error("priority fee {requested} exceeds cap {cap}")]
    PriorityFeeCap { requested: u64, cap: u64 },
    #[error("daily loss limit reached: loss {loss} lamports >= limit {limit}")]
    DailyLossLimit { loss: u64, limit: u64 },
    #[error("hourly loss limit reached: loss {loss} lamports >= limit {limit}")]
    HourlyLossLimit { loss: u64, limit: u64 },
    #[error("trade rate limit reached: {count} trades in {window_ms} ms >= limit {limit}")]
    TradeRateLimit {
        count: u32,
        window_ms: u64,
        limit: u32,
    },
    #[error("reconciliation divergence: {0}")]
    Reconciliation(String),
    #[error("signer/provider integrity uncertain: {0}")]
    Integrity(String),
    #[error("quote parity unproven for pinned program version")]
    ParityUnproven,
    #[error("pool inactive or incompatible: {0}")]
    PoolState(String),
    #[error("oracle quote stale: age {age_ms} ms > {max_age_ms} ms")]
    OracleStale { age_ms: u64, max_age_ms: u64 },
    #[error("oracle confidence too wide: {confidence_bps} bps > {max_confidence_bps} bps")]
    OracleConfidence {
        confidence_bps: u64,
        max_confidence_bps: u64,
    },
    #[error("pool {pool} exposure {exposure_raw} exceeds cap {cap}")]
    PoolExposureLimit {
        pool: String,
        exposure_raw: u64,
        cap: u64,
    },
    #[error("signer policy rejected transaction: {0}")]
    SignerPolicyViolation(String),
}

/// Canonical pipeline stage at which an opportunity was rejected.
///
/// This is the single stage vocabulary shared by the bot engine funnel
/// and the scanner report: every rejection, whether it arrives as a
/// typed [`RiskRejection`], an adapter error string, or a scanner
/// status string, classifies into exactly one stage + stable code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RejectionStage {
    /// Route/cycle generation did not produce the candidate.
    Discovery,
    /// Fee-free marginal product cannot cover the flash-loan fee.
    MarginalScreen,
    /// Snapshot coherence/freshness could not be established.
    SnapshotState,
    /// Protocol quote could not be produced (decode, liquidity, fees).
    Quote,
    /// No feasible integer loan amount exists inside the bounds.
    Sizing,
    /// Quote produced but economics (net/gross/cost inputs) negative.
    Economics,
    /// Hard risk limits (caps, kill switch, allowlists).
    Risk,
    /// Pre-submission simulation failed or was not trusted.
    Simulation,
    /// Signing/submission/landing/reconciliation failure.
    Submission,
}

impl RejectionStage {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Discovery => "discovery",
            Self::MarginalScreen => "marginal_screen",
            Self::SnapshotState => "snapshot_state",
            Self::Quote => "quote",
            Self::Sizing => "sizing",
            Self::Economics => "economics",
            Self::Risk => "risk",
            Self::Simulation => "simulation",
            Self::Submission => "submission",
        }
    }
}

/// A rejection classified into the canonical stage + stable code,
/// preserving the original diagnostic text in `detail`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedRejection {
    pub stage: RejectionStage,
    pub code: &'static str,
    pub detail: String,
}

impl ClassifiedRejection {
    fn new(stage: RejectionStage, code: &'static str, detail: &str) -> Self {
        Self {
            stage,
            code,
            detail: detail.to_string(),
        }
    }

    pub fn unclassified(detail: &str) -> Self {
        Self::new(RejectionStage::Quote, "unclassified", detail)
    }

    pub fn is_unclassified(&self) -> bool {
        self.code == "unclassified"
    }
}

impl RiskRejection {
    /// Canonical stage for this typed rejection.
    pub fn stage(&self) -> RejectionStage {
        match self {
            Self::KillSwitch(_)
            | Self::NotionalCap { .. }
            | Self::MintNotAllowed(_)
            | Self::PoolNotAllowed(_)
            | Self::PriceImpactLimit { .. }
            | Self::PriceImpactUnavailable { .. }
            | Self::PriorityFeeCap { .. }
            | Self::DailyLossLimit { .. }
            | Self::HourlyLossLimit { .. }
            | Self::TradeRateLimit { .. }
            | Self::PoolExposureLimit { .. } => RejectionStage::Risk,
            Self::NetProfitBelowThreshold { .. } | Self::UnknownFeeInput(_) => {
                RejectionStage::Economics
            }
            Self::StaleState { .. }
            | Self::IncoherentState { .. }
            | Self::MissingAccount(_)
            | Self::OracleStale { .. } => RejectionStage::SnapshotState,
            Self::BinArrayBound { .. } | Self::ParityUnproven | Self::PoolState(_) => {
                RejectionStage::Quote
            }
            Self::OracleConfidence { .. } => RejectionStage::Economics,
            Self::TransactionConstraints(_)
            | Self::LandingWindow(_)
            | Self::Reconciliation(_)
            | Self::Integrity(_)
            | Self::SignerPolicyViolation(_) => RejectionStage::Submission,
        }
    }

    /// Stable snake_case code for this typed rejection (report vocabulary).
    pub fn canonical_code(&self) -> &'static str {
        match self {
            Self::KillSwitch(_) => "kill_switch_engaged",
            Self::NetProfitBelowThreshold { .. } => "below_minimum_net_profit_floor",
            Self::NotionalCap { .. } => "notional_cap_exceeded",
            Self::StaleState { .. } => "stale_state",
            Self::IncoherentState { .. } => "incoherent_state",
            Self::MissingAccount(_) => "missing_account",
            Self::UnknownFeeInput(_) => "unknown_fee_input",
            Self::TransactionConstraints(_) => "transaction_constraints",
            Self::LandingWindow(_) => "landing_window_unsafe",
            Self::MintNotAllowed(_) => "mint_not_allowlisted",
            Self::PoolNotAllowed(_) => "pool_not_allowlisted",
            Self::BinArrayBound { .. } => "bin_array_bound_exceeded",
            Self::PriceImpactLimit { .. } => "price_impact_limit_exceeded",
            Self::PriceImpactUnavailable { .. } => "price_impact_unavailable",
            Self::PriorityFeeCap { .. } => "priority_fee_cap_exceeded",
            Self::DailyLossLimit { .. } => "daily_loss_limit_reached",
            Self::HourlyLossLimit { .. } => "hourly_loss_limit_reached",
            Self::TradeRateLimit { .. } => "trade_rate_limit_reached",
            Self::Reconciliation(_) => "reconciliation_divergence",
            Self::Integrity(_) => "integrity_uncertain",
            Self::ParityUnproven => "quote_parity_unproven",
            Self::PoolState(_) => "inactive_pool",
            Self::OracleStale { .. } => "oracle_stale",
            Self::OracleConfidence { .. } => "oracle_confidence_too_wide",
            Self::PoolExposureLimit { .. } => "pool_exposure_limit_exceeded",
            Self::SignerPolicyViolation(_) => "signer_policy_rejected",
        }
    }

    /// Classify this typed rejection into the shared vocabulary.
    pub fn classify(&self) -> ClassifiedRejection {
        ClassifiedRejection::new(self.stage(), self.canonical_code(), &self.to_string())
    }
}

/// Classify free-form rejection text (adapter errors, optimizer strings,
/// scanner statuses) into the canonical stage + code vocabulary.
///
/// Rule order is significant: specific protocol/fee causes are tested
/// before generic state/economics buckets so the corrective action
/// stays identifiable. Unknown text returns `unclassified` (stage
/// `Quote`) with the original detail preserved — never reworded.
pub fn classify_rejection_text(raw: &str) -> ClassifiedRejection {
    let lower = raw.to_ascii_lowercase();
    let has = |needle: &str| lower.contains(needle);

    if has("transfer hook")
        || has("transfer_hook")
        || has("extraaccountmeta")
        || has("hook account")
    {
        return ClassifiedRejection::new(RejectionStage::Quote, "token_transfer_hook", raw);
    }
    if has("transfer fee") || has("transfer_fee") {
        return ClassifiedRejection::new(RejectionStage::Quote, "token_transfer_fee", raw);
    }
    if has("flash loans are disabled")
        || has("flash loan disabled")
        || has("flash_loan_fee_sf == u64::max")
        || has("flashloandisabled")
    {
        return ClassifiedRejection::new(RejectionStage::Quote, "flash_loan_disabled", raw);
    }
    if has("fee model") || has("unsupported fee mode") || has("rate limiter") {
        return ClassifiedRejection::new(RejectionStage::Quote, "unsupported_fee_model", raw);
    }
    if has("fee_free_marginal_prices_do_not_cover_the_flash_loan_fee") {
        return ClassifiedRejection::new(
            RejectionStage::MarginalScreen,
            "flash_fee_not_covered_by_marginal_prices",
            raw,
        );
    }
    if has("marginal spread rejects the route before sizing") || has("marginal_spread_reject") {
        return ClassifiedRejection::new(RejectionStage::MarginalScreen, "marginal_spread", raw);
    }
    if has("unsupported token-2022 extension") || has("unsupported token extension") {
        return ClassifiedRejection::new(RejectionStage::Quote, "unsupported_token_extension", raw);
    }
    if has("unsupported token program") {
        return ClassifiedRejection::new(RejectionStage::Quote, "unsupported_token_program", raw);
    }
    if has("consumed_input")
        || has("partial input consumption")
        || has("consumed raw units")
        || has("raw units but route supplied")
    {
        return ClassifiedRejection::new(RejectionStage::Quote, "partial_input_consumption", raw);
    }
    if has("no bin array with liquidity within take range") {
        return ClassifiedRejection::new(
            RejectionStage::Quote,
            "insufficient_bin_array_coverage",
            raw,
        );
    }
    if has("no initialized tick") {
        return ClassifiedRejection::new(
            RejectionStage::Quote,
            "no_initialized_tick_in_range",
            raw,
        );
    }
    if has("provenance drifted") || has("re-quote required") || has("snapshot drift") {
        return ClassifiedRejection::new(
            RejectionStage::SnapshotState,
            "quote_snapshot_drift",
            raw,
        );
    }
    if has("mint identity mismatch") || has("token program or decimals mismatch") {
        return ClassifiedRejection::new(RejectionStage::Quote, "mint_identity_mismatch", raw);
    }
    if has("zero output") || has("rounds to zero output") || has("below the executable minimum") {
        return ClassifiedRejection::new(RejectionStage::Sizing, "below_minimum_trade_size", raw);
    }
    // Precise missing-state codes: a missing account is not the same failure
    // as a stale one, and each needs a different corrective action.
    if has("missing pool state") || (has("pool state") && (has("not found") || has("missing"))) {
        return ClassifiedRejection::new(RejectionStage::SnapshotState, "missing_pool_state", raw);
    }
    if has("stale pool state") || has("pool state is stale") || has("pool state too old") {
        return ClassifiedRejection::new(RejectionStage::SnapshotState, "stale_pool_state", raw);
    }
    if has("missing bin array") || (has("bin array") && (has("not found") || has("missing"))) {
        return ClassifiedRejection::new(RejectionStage::Quote, "missing_bin_array", raw);
    }
    if has("missing tick array") || (has("tick array") && (has("not found") || has("missing"))) {
        return ClassifiedRejection::new(RejectionStage::Quote, "missing_tick_array", raw);
    }
    if has("missing reserve data") || (has("reserve") && (has("not found") || has("missing"))) {
        return ClassifiedRejection::new(
            RejectionStage::SnapshotState,
            "missing_reserve_data",
            raw,
        );
    }
    if has("missing vault") || (has("vault") && has("not found")) {
        return ClassifiedRejection::new(RejectionStage::SnapshotState, "missing_vault_data", raw);
    }
    if has("invalid price")
        || has("zero price")
        || has("price is zero")
        || has("invalid sqrt price")
    {
        return ClassifiedRejection::new(RejectionStage::Quote, "invalid_price", raw);
    }
    if has("inactive pool") || has("pool is inactive") || has("reserve status") || has("not active")
    {
        // `pool inactive or incompatible: ...` is the typed PoolState
        // prefix; inner causes refined above (bin arrays, ticks) win.
        return ClassifiedRejection::new(RejectionStage::Quote, "inactive_pool", raw);
    }
    // Precise waterfall stages (checked before generic buckets below).
    if has("unprofitable_before_network_fees") || has("gross edge negative before network fees") {
        return ClassifiedRejection::new(
            RejectionStage::Economics,
            "unprofitable_before_network_fees",
            raw,
        );
    }
    if has("unprofitable_after_flash_fee") || has("negative after flash loan fee") {
        return ClassifiedRejection::new(
            RejectionStage::Economics,
            "unprofitable_after_flash_fee",
            raw,
        );
    }
    if has("unprofitable_after_network_fees") || has("negative after network fees") {
        return ClassifiedRejection::new(
            RejectionStage::Economics,
            "unprofitable_after_network_fees",
            raw,
        );
    }
    if has("unprofitable_after_jito_tip") || has("negative after jito tip") {
        return ClassifiedRejection::new(
            RejectionStage::Economics,
            "unprofitable_after_jito_tip",
            raw,
        );
    }
    if has("insufficient_borrow_capacity") || has("borrow capacity") || has("reserve available") {
        return ClassifiedRejection::new(
            RejectionStage::Sizing,
            "insufficient_borrow_capacity",
            raw,
        );
    }
    if has("v1_size_exceeded") || has("message size") && has("4096") {
        return ClassifiedRejection::new(RejectionStage::Submission, "v1_size_exceeded", raw);
    }
    if has("compute_limit_exceeded") || has("compute unit limit") && has("exceed") {
        return ClassifiedRejection::new(RejectionStage::Submission, "compute_limit_exceeded", raw);
    }
    if has("account_limit_exceeded") || has("too many accounts") {
        return ClassifiedRejection::new(RejectionStage::Submission, "account_limit_exceeded", raw);
    }
    if has("invalid_v1_configuration") || has("invalid v1 configuration") {
        return ClassifiedRejection::new(
            RejectionStage::Submission,
            "invalid_v1_configuration",
            raw,
        );
    }
    if has("stale_priority_fee") || has("stale priority fee") {
        return ClassifiedRejection::new(RejectionStage::Economics, "stale_priority_fee_data", raw);
    }
    if has("invalid_jito_tip")
        || has("invalid jito tip")
        || has("jito tip rejected before dispatch")
    {
        return ClassifiedRejection::new(RejectionStage::Economics, "invalid_jito_tip", raw);
    }
    if has("no jito tip accounts") {
        return ClassifiedRejection::new(
            RejectionStage::Economics,
            "jito_tip_accounts_missing",
            raw,
        );
    }
    if has("account discovery did not converge") {
        return ClassifiedRejection::new(
            RejectionStage::Discovery,
            "discovery_non_convergence",
            raw,
        );
    }
    if has("max_notional_lamports requires a fresh loan-mint valuation") {
        return ClassifiedRejection::new(RejectionStage::Economics, "valuation_unavailable", raw);
    }
    if has("bellman sizing found no feasible cycle") {
        return ClassifiedRejection::new(RejectionStage::Sizing, "bellman_no_feasible_cycle", raw);
    }
    if has("sealed v1 message") || has("signed v1") {
        return ClassifiedRejection::new(
            RejectionStage::Submission,
            "invalid_v1_configuration",
            raw,
        );
    }
    if has("simulation_failed") || has("simulation failed") {
        return ClassifiedRejection::new(RejectionStage::Simulation, "simulation_failed", raw);
    }
    if has("stale") || has("incoherent") || has("slot skew") || has("same-slot") {
        return ClassifiedRejection::new(
            RejectionStage::SnapshotState,
            "stale_or_incoherent_state",
            raw,
        );
    }
    if has("insufficient") && has("liquidity") {
        return ClassifiedRejection::new(RejectionStage::Quote, "insufficient_liquidity", raw);
    }
    // Commons reports pool exhaustion as "Pool out of liquidity" (no
    // "insufficient"): the sizing optimizer embeds this as the first
    // failure of a `no feasible loan amount` error, so it must be
    // classified before that generic fallback or every exhausted pool
    // looks like an unexplained sizing failure (RUN14).
    if has("pool out of liquidity") {
        return ClassifiedRejection::new(RejectionStage::Quote, "insufficient_liquidity", raw);
    }
    if has("price impact unavailable") || has("price_impact_unavailable") {
        return ClassifiedRejection::new(RejectionStage::Sizing, "price_impact_unavailable", raw);
    }
    if has("price impact limit exceeded") || has("price_impact_limit_exceeded") {
        return ClassifiedRejection::new(
            RejectionStage::Sizing,
            "price_impact_limit_exceeded",
            raw,
        );
    }
    if has("insufficient funds") {
        return ClassifiedRejection::new(
            RejectionStage::Simulation,
            "insufficient_funds_token_flow",
            raw,
        );
    }
    if has("valuation failed") || (has("kamino") && has("price")) || has("no fresh") && has("price")
    {
        return ClassifiedRejection::new(
            RejectionStage::Economics,
            "kamino_price_unavailable",
            raw,
        );
    }
    if has("no_evaluated_loan_size_has_positive_profit_after_modeled_costs") {
        return ClassifiedRejection::new(
            RejectionStage::Economics,
            "no_positive_size_after_modeled_costs",
            raw,
        );
    }
    if has("no feasible loan amount") || has("no feasible multi-hop loan amount") {
        return ClassifiedRejection::new(RejectionStage::Sizing, "no_feasible_loan_amount", raw);
    }
    if has("below minimum net profit") || has("below threshold") || has("below_min_profit") {
        return ClassifiedRejection::new(
            RejectionStage::Economics,
            "below_minimum_net_profit_floor",
            raw,
        );
    }
    ClassifiedRejection::unclassified(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_classifier_covers_unified_stages() {
        let cases: &[(&str, RejectionStage, &str)] = &[
            (
                "Token-2022 transfer hook requires ExtraAccountMetaList",
                RejectionStage::Quote,
                "token_transfer_hook",
            ),
            (
                "mint transfer fee is non-zero",
                RejectionStage::Quote,
                "token_transfer_fee",
            ),
            (
                "flash loans are disabled on this reserve (fee sentinel)",
                RejectionStage::Quote,
                "flash_loan_disabled",
            ),
            (
                "rate limiter fee mode is unsupported",
                RejectionStage::Quote,
                "unsupported_fee_model",
            ),
            (
                "fee_free_marginal_prices_do_not_cover_the_flash_loan_fee",
                RejectionStage::MarginalScreen,
                "flash_fee_not_covered_by_marginal_prices",
            ),
            (
                "optimizer: marginal spread rejects the route before sizing",
                RejectionStage::MarginalScreen,
                "marginal_spread",
            ),
            (
                "risk rejection: pool inactive or incompatible: pool X: no bin array with liquidity within take range 32",
                RejectionStage::Quote,
                "insufficient_bin_array_coverage",
            ),
            (
                "protocol: clmm: no initialized tick array in range",
                RejectionStage::Quote,
                "no_initialized_tick_in_range",
            ),
            (
                "whirlpool quote provenance drifted; re-quote required",
                RejectionStage::SnapshotState,
                "quote_snapshot_drift",
            ),
            (
                "snapshot: snapshot stale: age 18 slots",
                RejectionStage::SnapshotState,
                "stale_or_incoherent_state",
            ),
            (
                "Kamino WSOL valuation failed for loan mint X and the route WSOL bridge could not produce a conservative rate",
                RejectionStage::Economics,
                "kamino_price_unavailable",
            ),
            (
                "no_evaluated_loan_size_has_positive_profit_after_modeled_costs",
                RejectionStage::Economics,
                "no_positive_size_after_modeled_costs",
            ),
            (
                "optimizer: no feasible multi-hop loan amount in [2, 1000]",
                RejectionStage::Sizing,
                "no_feasible_loan_amount",
            ),
            (
                "net profit -5034 below threshold 10000",
                RejectionStage::Economics,
                "below_minimum_net_profit_floor",
            ),
            (
                "unprofitable_after_network_fees: net -5021",
                RejectionStage::Economics,
                "unprofitable_after_network_fees",
            ),
            (
                "v1_size_exceeded: 4100 > 4096",
                RejectionStage::Submission,
                "v1_size_exceeded",
            ),
            (
                "simulation failed: compute budget exceeded",
                RejectionStage::Simulation,
                "simulation_failed",
            ),
            (
                "stale priority fee data age 900 slots",
                RejectionStage::Economics,
                "stale_priority_fee_data",
            ),
            (
                "missing pool state for pool X",
                RejectionStage::SnapshotState,
                "missing_pool_state",
            ),
            (
                "stale pool state age 12 slots",
                RejectionStage::SnapshotState,
                "stale_pool_state",
            ),
            (
                "missing bin array 5 for pool X",
                RejectionStage::Quote,
                "missing_bin_array",
            ),
            (
                "tick array not found for pool Y",
                RejectionStage::Quote,
                "missing_tick_array",
            ),
            (
                "reserve not found: ABC",
                RejectionStage::SnapshotState,
                "missing_reserve_data",
            ),
            (
                "vault not found for token account",
                RejectionStage::SnapshotState,
                "missing_vault_data",
            ),
            (
                "invalid sqrt price 0",
                RejectionStage::Quote,
                "invalid_price",
            ),
            (
                "unsupported token extension: confidential transfer",
                RejectionStage::Quote,
                "unsupported_token_extension",
            ),
            ("something entirely unexpected", RejectionStage::Quote, "unclassified"),
        ];
        for (raw, stage, code) in cases {
            let c = classify_rejection_text(raw);
            assert_eq!(c.stage, *stage, "stage for {raw:?}");
            assert_eq!(c.code, *code, "code for {raw:?}");
            assert_eq!(c.detail, *raw, "detail preserved for {raw:?}");
        }
    }

    #[test]
    fn risk_rejection_typed_mapping_is_total() {
        let stale = RiskRejection::StaleState {
            age_slots: 9,
            max_slots: 4,
        };
        assert_eq!(stale.stage(), RejectionStage::SnapshotState);
        assert_eq!(stale.canonical_code(), "stale_state");
        let below = RiskRejection::NetProfitBelowThreshold {
            net: -5,
            threshold: 10_000,
        };
        let classified = below.classify();
        assert_eq!(classified.stage, RejectionStage::Economics);
        assert_eq!(classified.code, "below_minimum_net_profit_floor");
        assert!(classified.detail.contains("below threshold"));
        let kill = RiskRejection::KillSwitch("operator".into());
        assert_eq!(kill.stage(), RejectionStage::Risk);
        assert_eq!(kill.canonical_code(), "kill_switch_engaged");
    }

    #[test]
    fn rejection_messages_are_explicit() {
        let e = RiskRejection::NetProfitBelowThreshold {
            net: -5,
            threshold: 1,
        };
        assert!(e.to_string().contains("below threshold"));
    }

    #[test]
    fn snapshot_rejection_converts() {
        let e: ArbError = SnapshotRejection::Empty.into();
        assert!(matches!(e, ArbError::Snapshot(SnapshotRejection::Empty)));
    }
}
