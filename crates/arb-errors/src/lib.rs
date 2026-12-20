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

    #[error(
        "no feasible loan amount from segment breakpoints: evaluated {evaluated}, infeasible {infeasible}"
    )]
    NoFeasibleSegmentBreakpoints { evaluated: usize, infeasible: usize },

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

#[cfg(test)]
mod tests {
    use super::*;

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
