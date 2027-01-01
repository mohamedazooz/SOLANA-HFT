#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Typed errors and rejection reasons for the whole workspace.
//!
//! Policy (docs/07): every rejection is explicit and typed; nothing is silently
//! retried, defaulted, or swallowed.

use arb_types::SnapshotRejection;
use thiserror::Error;

/// Workspace-wide result alias: every fallible operation returns [`ArbError`]
/// on failure, so callers match one typed error instead of per-crate error types.
pub type ArbResult<T> = Result<T, ArbError>;

/// The single typed error type returned across the whole workspace.
///
/// Each variant wraps a domain submodule error (via `#[from]`, so `?`
/// converts automatically) or, for `Protocol`/`Routing`/`Optimizer`/
/// `Executor`, a free-form message built at the call site where no typed
/// submodule exists yet. Policy (module docs): rejections are explicit —
/// callers must not silently retry, default, or swallow these.
#[derive(Debug, Error)]
pub enum ArbError {
    /// Checked-arithmetic failure from fixed-point/math code (see [`MathError`]);
    /// converted automatically from `MathError` via `?`.
    #[error("math: {0}")]
    Math(#[from] MathError),

    /// Configuration validation failure (see [`ConfigError`]), e.g. an
    /// `InvalidValue` produced while parsing environment/config values.
    #[error("config: {0}")]
    Config(#[from] ConfigError),

    /// Account/state decoding failure (see [`DecodeError`]): short buffer,
    /// wrong owner/discriminator, unsupported layout version, or malformed
    /// field, raised by protocol adapters while decoding on-chain accounts.
    #[error("decode: {0}")]
    Decode(#[from] DecodeError),

    /// Snapshot coherence/freshness rejection from `arb-types`
    /// ([`SnapshotRejection`], e.g. `Empty`); adapters and the risk gate
    /// surface it unchanged rather than quoting against incoherent state.
    #[error("snapshot: {0}")]
    Snapshot(#[from] SnapshotRejection),

    /// Shared-state store failure (see [`StateError`]): missing snapshot,
    /// detected fork, uncertain state after a provider gap, or incoherence.
    #[error("state: {0}")]
    State(#[from] StateError),

    /// Ingestion-channel failure (see [`IngestionError`]): closed channel,
    /// malformed update, or backpressure drop in the data feed.
    #[error("ingestion: {0}")]
    Ingestion(#[from] IngestionError),

    /// RPC/data-provider failure (see [`ProviderError`]): transport error,
    /// unhealthy/exhausted provider, or typed HTTP 429 rate limiting.
    #[error("provider: {0}")]
    Provider(#[from] ProviderError),

    /// Protocol-level rejection with a free-form message, constructed by
    /// adapters/strategy code (e.g. `"amount_in is zero"`, curve/fee
    /// overflow) where no typed submodule variant covers the cause.
    #[error("protocol: {0}")]
    Protocol(String),

    /// Route-graph rejection with a free-form message: unknown pool/mint in
    /// the route, missing direction, or a route that does not connect.
    #[error("routing: {0}")]
    Routing(String),

    /// Borrow-size optimizer failure with a free-form message: no feasible
    /// loan amount, tip exceeding modeled costs, or sizing bounds empty.
    #[error("optimizer: {0}")]
    Optimizer(String),

    /// Flash-loan (Kamino reserve) failure (see [`FlashLoanError`]):
    /// disabled reserve, insufficient liquidity, or reserve decode failure.
    #[error("flash loan: {0}")]
    FlashLoan(#[from] FlashLoanError),

    /// Transaction composition failure (see [`TransactionError`]): account
    /// or size limits, compute budget, or message compilation failure.
    #[error("transaction: {0}")]
    Transaction(#[from] TransactionError),

    /// Pre-submission simulation failure (see [`SimulationError`]): the
    /// simulated transaction failed, exceeded compute units, or simulation
    /// was unavailable/untrusted.
    #[error("simulation: {0}")]
    Simulation(#[from] SimulationError),

    /// Deterministic risk-gate rejection (see [`RiskRejection`]): kill
    /// switch, caps, allowlists, staleness, or profit-threshold failures.
    #[error("risk rejection: {0}")]
    Risk(#[from] RiskRejection),

    /// Executor/journal failure with a free-form message: submission-intent
    /// journal problems or invalid transaction budget, raised via
    /// `.map_err(ArbError::Executor)` in pending/executor code.
    #[error("executor: {0}")]
    Executor(String),

    /// Underlying `std::io::Error` (file/journal I/O), converted via `?`.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),

    /// Underlying `serde_json::Error` (RPC/config JSON parsing), converted via `?`.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}

/// Checked integer/fixed-point arithmetic failures.
///
/// Produced by `arb-math` and strategy code using `checked_*` operations
/// and `try_from` conversions; any occurrence must reject the operation
/// rather than wrap, saturate, or fall back to a default value.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum MathError {
    /// A checked addition overflowed its target integer type.
    #[error("checked add overflow")]
    AddOverflow,
    /// A checked subtraction underflowed (result would be negative for an
    /// unsigned type).
    #[error("checked sub underflow")]
    SubUnderflow,
    /// Checked negation overflowed (e.g. negating the signed minimum).
    #[error("checked neg overflow")]
    NegOverflow,
    /// A checked multiplication overflowed its target integer type.
    #[error("checked mul overflow")]
    MulOverflow,
    /// Division (or fixed-point division/scaling) attempted with a zero
    /// denominator/divisor.
    #[error("division by zero")]
    DivByZero,
    /// A wider integer value (e.g. `u128`/`i128` cost or amount) does not
    /// fit in `u64` when converted for a `u64`-denominated field.
    #[error("value does not fit in u64")]
    NotU64,
    /// Borrowed amount is too small to cover its own fee: the computed fee
    /// is greater than or equal to the amount being borrowed/charged.
    #[error("borrow amount is too small to cover fees")]
    BorrowTooSmall,
    /// A fixed-point operand is outside the valid domain for the operation
    /// (e.g. an out-of-range Q64.64 input rejected before repricing).
    #[error("invalid fixed point operand")]
    InvalidFixedOperand,
}

/// Configuration parsing/validation failures (primarily `arb-config` and
/// bot bootstrap/universe code). A `ConfigError` means the process must
/// fail closed at startup rather than run with a guessed configuration.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    /// A required configuration field is absent; the payload names the
    /// missing field (static config/env key name).
    #[error("missing required field: {0}")]
    MissingField(&'static str),
    /// A configuration field was present but its value failed to parse or
    /// violated a range/enum constraint.
    #[error("invalid value for {field}: {reason}")]
    InvalidValue {
        /// Static name of the offending configuration field (env key or
        /// config property, e.g. `"max_priority_fee_lamports"`).
        field: &'static str,
        /// Human-readable reason the value was rejected (parse error or
        /// violated constraint), suitable for operator diagnostics.
        reason: String,
    },
    /// Live submission was requested in an application mode that forbids
    /// it; the payload is the mode name (`&'static str`) in which live
    /// submit was attempted.
    #[error("live submission is not permitted in app mode {0:?}")]
    LiveSubmitForbidden(&'static str),
    /// Live mode was selected but a required runtime dependency is missing
    /// (no RPC HTTP URL and/or no signer backend configured).
    #[error("live mode requires an rpc http url and a signer backend")]
    LiveModeIncomplete,
    /// Mainnet-beta was requested without the required safety combination
    /// (explicit live-submit opt-in, signer isolation, and risk caps).
    #[error("mainnet-beta requires live-submit opt-in, signer isolation, and risk caps")]
    MainnetSafetyViolated,
    /// Strict config parsing rejected an environment variable that matches
    /// no known key; the payload is the unknown variable's name.
    #[error("strict config rejected unknown environment variable: {0}")]
    StrictUnknownEnv(String),
}

/// On-chain account decoding failures raised by protocol adapters while
/// validating account owner, discriminator, layout version, and field
/// values before any quote is produced. Any `DecodeError` rejects the
/// account/pool — decoding never guesses at missing bytes.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DecodeError {
    /// The account buffer is shorter than the layout being decoded.
    #[error("account too short: need {need}, got {got}")]
    TooShort {
        /// Minimum byte length the layout requires.
        need: usize,
        /// Actual byte length of the supplied account data.
        got: usize,
    },
    /// The first 8 account bytes do not match the expected Anchor-style
    /// discriminator for the account type.
    #[error("unexpected discriminator: expected {expected:02x?} got {actual:02x?}")]
    Discriminator {
        /// Expected 8-byte discriminator for this account type.
        expected: [u8; 8],
        /// Discriminator bytes actually read from the account (may be
        /// shorter than 8 bytes for truncated/extended layouts).
        actual: Vec<u8>,
    },
    /// The account is owned by a different program than the one this
    /// adapter decodes for (owner program is validated before decoding).
    #[error("unexpected account owner: expected {expected}, got {actual}")]
    Owner {
        /// Expected owner program id, as a base58 string.
        expected: String,
        /// Owner program id actually found on the account, as a base58 string.
        actual: String,
    },
    /// The account carries a layout/version byte this adapter does not
    /// support; the payload is the unsupported version value.
    #[error("unsupported layout version: {0}")]
    UnsupportedVersion(u8),
    /// A named field failed validation after the length/owner/discriminator
    /// checks passed (e.g. out-of-range fee, rate, or enum byte).
    #[error("malformed field {field}: {reason}")]
    Malformed {
        /// Static name of the field that failed validation.
        field: &'static str,
        /// Why the field value was rejected (range/consistency detail).
        reason: String,
    },
}

/// Shared snapshot/state-store failures (`arb-state` and bot bookkeeping):
/// the in-memory view of on-chain accounts cannot be trusted for quoting
/// or execution until the condition is resolved/rebuilt.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum StateError {
    /// No snapshot exists for the requested key; the payload identifies it
    /// (typically a mint or account pubkey stringified by the caller).
    #[error("no snapshot for {0}")]
    MissingSnapshot(String),
    /// A snapshot update arrived for a slot lower than the slot already
    /// stored for the same key, indicating a fork/reorg or replayed data.
    #[error("fork detected: {key} moved from slot {from} to lower slot {to}")]
    ForkDetected {
        /// Snapshot key (account identifier) whose slot moved backwards.
        key: String,
        /// Slot previously stored for `key`.
        from: u64,
        /// Lower slot carried by the conflicting incoming update.
        to: u64,
    },
    /// State was marked uncertain after a provider gap/disconnect; callers
    /// must rebuild snapshots before quoting or submitting.
    #[error("state marked uncertain after provider gap; rebuild required")]
    Uncertain,
    /// Snapshots violate a coherence invariant; the payload describes the
    /// violated condition (e.g. slot spread across related accounts).
    #[error("coherence violation: {0}")]
    Incoherent(String),
}

/// Account-update ingestion failures (`arb-ingestion` feeds and composite
/// feeds): the live update stream could not deliver a trustworthy update.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum IngestionError {
    /// The subscription/update channel was closed (sender dropped or feed
    /// terminated) before an update could be delivered.
    #[error("subscription channel closed")]
    ChannelClosed,
    /// An update arrived but could not be parsed/validated; the payload
    /// identifies the update/account it concerned.
    #[error("malformed update for {0}")]
    MalformedUpdate(String),
    /// The bounded ingestion queue is full and the update was dropped by
    /// the backpressure policy rather than blocking the producer.
    #[error("backpressure bound exceeded; update dropped by policy")]
    Backpressure,
}

/// RPC/data-provider failures (`arb-provider`, bot RPC transports):
/// transport errors, provider health exhaustion, and typed rate limiting.
/// Callers retry/fail over by variant — notably [`ProviderError::RateLimited`]
/// — never by matching on display text.
#[derive(Debug, Error)]
pub enum ProviderError {
    /// Free-form transport failure detail (method name plus the underlying
    /// RPC/HTTP error text, URL-redacted by the provider layer), e.g.
    /// `"getAccountInfo: <msg>"` built at the call site.
    #[error("rpc transport: {0}")]
    Transport(String),
    /// The named provider (endpoint identifier, URL-redacted) was marked
    /// unhealthy after repeated consecutive failures and excluded from
    /// failover selection.
    #[error("provider {0} unhealthy after repeated failures")]
    Unhealthy(String),
    /// No provider is currently healthy/available to serve the request
    /// (empty endpoint set or all endpoints unhealthy/exhausted).
    #[error("no healthy provider available")]
    NoProvider,
    /// HTTP 429 from a provider. The display text keeps the "429" marker so
    /// legacy log scans still match; new code must match this variant
    /// instead of string matching. See ADR 0007.
    #[error("rpc rate limited (429); retry_after_ms={retry_after_ms:?}")]
    RateLimited {
        /// Provider-advised delay before retrying, in milliseconds, when
        /// the provider supplied one (e.g. `Retry-After`); `None` when the
        /// 429 carried no retry hint. Callers gate retries on this value.
        retry_after_ms: Option<u64>,
    },
}

impl ProviderError {
    /// True when this is the typed HTTP 429 variant
    /// ([`ProviderError::RateLimited`]); prefer over string matching (ADR 0007).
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

/// Kamino KLend flash-loan reserve failures (`arb-kamino-klend`): reserve
/// decoding, availability, and fee/liquidity semantics of borrowing.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FlashLoanError {
    /// Flash borrowing is disabled on the reserve (e.g. the reserve's
    /// flash-loan fee sentinel is at its disabled value); the payload
    /// identifies the reserve.
    #[error("flash loans disabled on reserve {0}")]
    Disabled(String),
    /// The reserve's available liquidity cannot fund the requested borrow.
    #[error("insufficient reserve liquidity: need {need}, have {have}")]
    InsufficientLiquidity {
        /// Borrow amount requested, in raw loan-mint units.
        need: u64,
        /// Liquidity actually available on the reserve, in raw units.
        have: u64,
    },
    /// The required repayment (principal plus origination fee) exceeds the
    /// output the route can produce, so the atomic loan cannot close.
    #[error("repayment {repay} exceeds available output {available}")]
    RepaymentImpossible {
        /// Total repayment owed, in raw loan-mint units.
        repay: u64,
        /// Output available to repay from, in raw loan-mint units.
        available: u64,
    },
    /// Transaction composition referenced a flash-borrow instruction index
    /// before the instruction list was frozen; the payload is that index.
    #[error("borrow instruction index {0} not frozen before composition")]
    IndexNotFrozen(u8),
    /// The Kamino reserve account failed to decode/validate; the payload
    /// carries the reserve decode rejection detail.
    #[error("reserve decode rejected: {0}")]
    Decode(String),
}

/// Unsigned-transaction composition failures (`arb-tx`, executor sealing):
/// the built v1 message violates size/account/compute constraints or
/// cannot be compiled. These reject before signing/submission.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum TransactionError {
    /// The transaction references more accounts than a v1 message can
    /// address (compiled account-key limit).
    #[error("instruction list exceeds {max} accounts (addressable)")]
    TooManyAccounts {
        /// Maximum addressable accounts for the message version in use.
        max: usize,
    },
    /// The serialized message exceeds the maximum packet/message size.
    #[error("serialized message too large: {size} > {max}")]
    TooLarge {
        /// Serialized byte size of the composed message.
        size: usize,
        /// Maximum permitted serialized size in bytes.
        max: usize,
    },
    /// The requested compute-unit limit exceeds the configured cap.
    #[error("compute unit limit {cu} exceeds cap {max}")]
    ComputeBudget {
        /// Compute-unit limit requested for the transaction.
        cu: u32,
        /// Maximum permitted compute-unit limit.
        max: u32,
    },
    /// The recent blockhash is expired or invalid for landing the
    /// transaction within its validity window.
    #[error("blockhash expired or invalid")]
    Blockhash,
    /// The flash-borrow instruction index does not point inside the frozen
    /// instruction list being composed.
    #[error("flash borrow index {index} invalid for frozen instruction list of length {len}")]
    InvalidBorrowIndex {
        /// Borrow instruction index supplied by the composer.
        index: u8,
        /// Length of the frozen instruction list the index was checked against.
        len: usize,
    },
    /// Message compilation failed; the payload carries the compiler's
    /// rejection detail (e.g. missing account metadatas or key mismatch).
    #[error("instruction compilation failed: {0}")]
    Compile(String),
}

/// Pre-submission simulation failures (executor/bot transports): the
/// `simulateTransaction` result failed, exceeded compute limits, or could
/// not be obtained/trusted, so the transaction must not be submitted.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SimulationError {
    /// Simulation executed but the transaction failed on-chain; the
    /// payload carries the simulator's error detail (program error/logs).
    #[error("transaction simulation failed: {0}")]
    Failed(String),
    /// Simulated compute-unit consumption exceeds the permitted cap.
    #[error("simulation reports {units} compute units, exceeding cap {max}")]
    ComputeUnits {
        /// Compute units reported by simulation.
        units: u64,
        /// Maximum compute units permitted for this transaction.
        max: u64,
    },
    /// The simulation succeeded but its logs failed inspection (e.g. inner
    /// instructions or balances inconsistent with the admitted plan); the
    /// payload describes the rejected log evidence.
    #[error("simulation log inspection rejected: {0}")]
    LogRejected(String),
    /// Simulation is not available in the current mode/configuration, so
    /// there is no simulation evidence to admit the transaction on.
    #[error("simulation unavailable in this mode")]
    Unavailable,
}

/// Typed deterministic risk-gate rejections (`arb-strategy` risk gate,
/// executor admission, adapter leave-one-out checks).
///
/// Every variant maps to exactly one [`RejectionStage`] and stable
/// canonical code via [`RiskRejection::stage`] /
/// [`RiskRejection::canonical_code`] (total over all variants). Constructed
/// by the risk gate with the observed value and the violated cap so the
/// rejection is auditable without re-running the check.
#[derive(Debug, Error, PartialEq, Eq, Clone)]
pub enum RiskRejection {
    /// The kill switch is engaged (automatic or manual operator stop); the
    /// payload is the recorded engagement reason.
    #[error("kill switch engaged: {0}")]
    KillSwitch(String),
    /// Net profit is below the configured minimum threshold (also used with
    /// threshold `0` when gross profit/repayment coverage is negative).
    #[error("net profit {net} below threshold {threshold}")]
    NetProfitBelowThreshold {
        /// Net profit computed for the candidate, in raw loan-mint units
        /// (signed; negative means the route loses money after costs).
        net: i128,
        /// Minimum net profit required for admission, in the same units.
        threshold: i128,
    },
    /// Loan/input notional exceeds the configured notional cap.
    #[error("input {input} exceeds notional cap {cap}")]
    NotionalCap {
        /// Input (loan) amount presented for admission, in raw units.
        input: u64,
        /// Configured maximum permitted input amount, in raw units.
        cap: u64,
    },
    /// Snapshot/account state is older than the configured staleness limit.
    #[error("state stale: age {age_slots} slots > {max_slots}")]
    StaleState {
        /// Age of the stale state (head slot minus snapshot slot), in slots.
        age_slots: u64,
        /// Maximum age permitted by configuration, in slots.
        max_slots: u64,
    },
    /// Snapshot slots are spread wider than the coherence limit permits.
    #[error("snapshot incoherent: spread {spread_slots} slots > {max_slots}")]
    IncoherentState {
        /// Observed slot spread across the snapshot's accounts, in slots.
        spread_slots: u64,
        /// Maximum slot spread permitted by configuration, in slots.
        max_slots: u64,
    },
    /// An account required to quote/compose was absent from the snapshot;
    /// the payload identifies the missing account (pubkey/purpose).
    #[error("required account {0} missing from snapshot")]
    MissingAccount(String),
    /// A fee/cost input required for exact economics is unknown or
    /// ambiguous (also used when a Jito tip exceeds its cap); the payload
    /// describes the unknown input. Fail-closed: unknown fees never
    /// default to zero.
    #[error("fee input unknown or ambiguous: {0}")]
    UnknownFeeInput(String),
    /// The composed transaction violates execution constraints (e.g. final
    /// message differs from the admitted message, TOCTOU guard); the
    /// payload describes the violated constraint.
    #[error("transaction constraints fail: {0}")]
    TransactionConstraints(String),
    /// The blockhash/landing window is unsafe (expiry risk); the payload
    /// describes the landing-window condition.
    #[error("blockhash/landing window unsafe: {0}")]
    LandingWindow(String),
    /// A mint involved in the plan is not on the configured mint allowlist;
    /// the payload is the offending mint (base58 string).
    #[error("mint {0} not allowlisted")]
    MintNotAllowed(String),
    /// A pool involved in the plan is not on the configured pool allowlist;
    /// the payload is the offending pool (base58 string).
    #[error("pool {0} not allowlisted")]
    PoolNotAllowed(String),
    /// A swap would traverse more bin arrays than the configured bound.
    #[error("bin array bound exceeded: need {need}, max {max}")]
    BinArrayBound {
        /// Bin arrays the quote/traversal requires for one swap leg.
        need: usize,
        /// Configured maximum bin arrays permitted per swap.
        max: usize,
    },
    /// Observed price impact exceeds the configured per-hop cap.
    #[error("price impact {observed_bps} bps exceeds cap {limit_bps} bps")]
    PriceImpactLimit {
        /// Worst observed leg price impact, in basis points.
        observed_bps: u32,
        /// Configured maximum permitted price impact, in basis points.
        limit_bps: u32,
    },
    /// Price impact could not be measured for some legs (missing/`None`
    /// measurement or truncated quote list); missing is never treated as 0.
    #[error("price impact unavailable for {unknown_legs} route legs")]
    PriceImpactUnavailable {
        /// Number of route legs whose price impact is unknown.
        unknown_legs: usize,
    },
    /// Requested priority fee exceeds the configured lamport cap.
    #[error("priority fee {requested} exceeds cap {cap}")]
    PriorityFeeCap {
        /// Priority fee requested by the plan's fee ledger, in lamports.
        requested: u64,
        /// Configured maximum permitted priority fee, in lamports.
        cap: u64,
    },
    /// Realized losses reached the configured daily loss limit.
    #[error("daily loss limit reached: loss {loss} lamports >= limit {limit}")]
    DailyLossLimit {
        /// Realized loss accumulated in the current UTC-day window, in lamports.
        loss: u64,
        /// Configured daily loss limit, in lamports.
        limit: u64,
    },
    /// Realized losses reached the configured trailing-hour loss limit.
    #[error("hourly loss limit reached: loss {loss} lamports >= limit {limit}")]
    HourlyLossLimit {
        /// Net realized loss in the trailing-hour window, in lamports.
        loss: u64,
        /// Configured hourly loss limit, in lamports.
        limit: u64,
    },
    /// The rolling trade-rate limit was reached.
    #[error("trade rate limit reached: {count} trades in {window_ms} ms >= limit {limit}")]
    TradeRateLimit {
        /// Trades recorded inside the current rolling window when rejected.
        count: u32,
        /// Rolling window length over which `count` was measured, in ms.
        window_ms: u64,
        /// Configured maximum trades permitted per window.
        limit: u32,
    },
    /// Post-submission reconciliation diverged from expected state/balances;
    /// the payload describes the divergence.
    #[error("reconciliation divergence: {0}")]
    Reconciliation(String),
    /// Signer/provider integrity is uncertain (state cannot be trusted to
    /// have landed as intended); the payload describes the uncertainty.
    #[error("signer/provider integrity uncertain: {0}")]
    Integrity(String),
    /// Quote parity with the pinned program/SDK version is unproven for
    /// this pool/program, so the quote must not be trusted for execution.
    #[error("quote parity unproven for pinned program version")]
    ParityUnproven,
    /// The pool is inactive or incompatible with quoting (duplicate pool in
    /// a loop, fewer than 2 hops, missing bin arrays/ticks, curve rejection);
    /// the payload carries the adapter/gate's specific reason.
    #[error("pool inactive or incompatible: {0}")]
    PoolState(String),
    /// The oracle quote used for valuation is older than permitted.
    #[error("oracle quote stale: age {age_ms} ms > {max_age_ms} ms")]
    OracleStale {
        /// Age of the oracle quote at evaluation time, in milliseconds.
        age_ms: u64,
        /// Maximum permitted oracle-quote age, in milliseconds.
        max_age_ms: u64,
    },
    /// The oracle confidence interval is wider than permitted for valuation.
    #[error("oracle confidence too wide: {confidence_bps} bps > {max_confidence_bps} bps")]
    OracleConfidence {
        /// Observed oracle confidence width, in basis points.
        confidence_bps: u64,
        /// Maximum permitted oracle confidence width, in basis points.
        max_confidence_bps: u64,
    },
    /// Projected per-pool exposure would exceed the configured pool cap.
    #[error("pool {pool} exposure {exposure_raw} exceeds cap {cap}")]
    PoolExposureLimit {
        /// Pool whose exposure cap would be exceeded (base58 string).
        pool: String,
        /// Projected exposure (current plus candidate amount), in raw units.
        exposure_raw: u64,
        /// Configured maximum permitted exposure for the pool, in raw units.
        cap: u64,
    },
    /// Signer policy rejected the transaction before dispatch; the payload
    /// carries the signer policy's rejection reason.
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
    /// Stable snake_case name of this stage (`"discovery"`, `"quote"`, …),
    /// matching the report/log vocabulary used by the scanner funnel.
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
    /// Canonical pipeline stage this rejection is attributed to.
    pub stage: RejectionStage,
    /// Stable snake_case rejection code (report vocabulary), e.g.
    /// `"stale_state"` or `"unclassified"`.
    pub code: &'static str,
    /// Original diagnostic text, preserved verbatim (never reworded) from
    /// the typed rejection or free-form source string.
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

    /// Build the fallback classification for text no rule matched: stage
    /// `Quote`, code `"unclassified"`, with `detail` preserved verbatim.
    /// Scanner code uses [`ClassifiedRejection::is_unclassified`] to keep
    /// historical fallback handling for these.
    pub fn unclassified(detail: &str) -> Self {
        Self::new(RejectionStage::Quote, "unclassified", detail)
    }

    /// True when this classification is the `unclassified` fallback (no
    /// canonical rule matched the original rejection text).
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
    if has("unsupported token-2022 extension")
        || has("unsupported token extension")
        || has("mintunsafe")
        || has("unknowntokenextension")
    {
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
    // Phase 6: a required account absent from the coherent snapshot is a
    // snapshot-state failure with its own corrective action (refetch
    // the coherent view), not an unclassified quote rejection.
    if has("missing from coherent snapshot") {
        return ClassifiedRejection::new(
            RejectionStage::SnapshotState,
            "snapshot_missing_account",
            raw,
        );
    }
    if has("coherence violation") || has("pool_snapshot_changed") {
        return ClassifiedRejection::new(
            RejectionStage::SnapshotState,
            "snapshot_coherence_violation",
            raw,
        );
    }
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
    // Ignore appended priority-fee provenance (`priority_fee_source=...stale-cache...`)
    // when checking snapshot/slot staleness so sizing or quote rejections never
    // get misclassified as stale snapshots.
    let primary_lower = lower.split("priority_fee_source=").next().unwrap_or(&lower);
    if primary_lower.contains("stale")
        || primary_lower.contains("incoherent")
        || primary_lower.contains("slot skew")
        || primary_lower.contains("same-slot")
        || primary_lower.contains("min_context_slot")
        || primary_lower.contains("live account state is uncertain")
    {
        return ClassifiedRejection::new(
            RejectionStage::SnapshotState,
            "stale_or_incoherent_state",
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
                "required quote account missing from coherent snapshot: ABC123",
                RejectionStage::SnapshotState,
                "snapshot_missing_account",
            ),
            (
                "Kamino reserve missing from coherent snapshot",
                RejectionStage::SnapshotState,
                "snapshot_missing_account",
            ),
            (
                "state: coherence violation: pool_snapshot_changed",
                RejectionStage::SnapshotState,
                "snapshot_coherence_violation",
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

    #[test]
    fn price_impact_or_sizing_with_stale_priority_fee_metadata_is_not_misclassified_as_stale_snapshot(
    ) {
        let jup_sol_reason = "optimizer: no feasible multi-hop loan amount in [1000000, 3000000000]: evaluated 36, infeasible 36, impact_rejected 36, impact_unknown 0; first failure: amount 1000000: price impact limit exceeded at loan 1000000: impacts_bps=[some(79), some(2)] limit_bps=50; bounded exact multi-hop sizing failed closed; priority_fee_source=v1-sample-converted-rpc-route-writable-stale-cache-background-refresh costs_incomplete_reasons=[\"priority_fee_market_sample_missing_or_stale\"]";
        let classified = classify_rejection_text(jup_sol_reason);
        assert_eq!(classified.stage, RejectionStage::Sizing);
        assert_eq!(classified.code, "price_impact_limit_exceeded");

        let quote_err_reason = "optimizer: no feasible multi-hop loan amount in [1000000, 3000000000]: evaluated 0, infeasible 1, impact_rejected 0, impact_unknown 0; first failure: amount 1000000: protocol: dlmm quote_exact_in overflow; priority_fee_source=v1-sample-converted-rpc-route-writable-stale-cache-background-refresh";
        let classified_quote = classify_rejection_text(quote_err_reason);
        assert_eq!(classified_quote.stage, RejectionStage::Sizing);
        assert_eq!(classified_quote.code, "no_feasible_loan_amount");
    }
}
