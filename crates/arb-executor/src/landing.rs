//! Measured landing probability for submitted transactions and bundles.
//!
//! The landing probability that feeds EV ranking must be measured, not
//! assumed: `p_land(g) = landed(g) / sent(g)`, smoothed with an EWMA so a
//! handful of recent outcomes does not dominate. Observations are bucketed by
//! the fee paid (priority fee + tip) because landing probability is a function
//! of the auction bid.
//!
//! Schema v2 replaces the single flat `FEE_BUCKET_LAMPORTS = 10_000` bucket
//! with explicit, versioned [`BucketScheme`] strategies (Fixed, Logarithmic,
//! Hybrid, and Adaptive quantile boundaries) so tightly clustered low-fee bids
//! around observed Jito percentiles (p50 = 1,000, p75 = 1,444, EMA ≈ 1,632
//! lamports) are not collapsed into one bucket with 10x-higher bids while tail
//! spikes (p95 = 141,736+ lamports) stay bounded within [`MAX_FEE_BUCKETS`].
//!
//! All bucketing and probability arithmetic is pure integer math (no `f32`/`f64`,
//! no `unwrap()` in production paths, overflow-safe through `u64::MAX`).
//! This module is pure and transport-free. The binary implements
//! [`LandingStatusSource`] over `getSignatureStatuses` / `getBundleStatuses`.

use arb_errors::ArbResult;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;

/// Fixed-point denominator for probabilities.
pub const PROBABILITY_SCALE: u128 = 1_000_000;

/// Legacy v1 width of one fixed fee bucket, in lamports.
/// Retained for backwards compatibility with `LANDING_FEE_BUCKET_LAMPORTS`
/// and explicit v1 Fixed-bucket configurations.
pub const FEE_BUCKET_LAMPORTS: u64 = 10_000;

/// Legacy tracker schema version (flat fixed-width buckets only).
pub const LEGACY_LANDING_TRACKER_SCHEMA_VERSION: u32 = 1;

/// Current tracker schema version (versioned [`BucketScheme`] + migration guards).
pub const LANDING_TRACKER_SCHEMA_VERSION: u32 = 2;

/// Hard cap on retained fee buckets. Fee buckets are keyed by an unbounded
/// input (the bid), so the map must be pruned or a long-running bot would
/// leak memory as fee levels drift.
pub const MAX_FEE_BUCKETS: usize = 256;

/// Maximum sub-buckets per octave (power-of-two doubling) in logarithmic zones.
pub const MAX_LOG_SUB_BUCKETS: u8 = 16;

/// Default fine-zone upper bound (exclusive) for [`BucketScheme::default_hybrid`].
/// Covers the observed quiet/competitive Jito regime (p50=1,000, p75=1,444,
/// EMA≈1,632, anti-spam PF + tip≈2,481) with 250-lamport resolution.
pub const DEFAULT_HYBRID_FINE_MAX_LAMPORTS: u64 = 5_000;
/// Default fine-zone bucket width (lamports) for [`BucketScheme::default_hybrid`].
pub const DEFAULT_HYBRID_FINE_WIDTH_LAMPORTS: u64 = 250;
/// Default mid-zone upper bound (exclusive) for [`BucketScheme::default_hybrid`].
pub const DEFAULT_HYBRID_MID_MAX_LAMPORTS: u64 = 25_000;
/// Default mid-zone bucket width (lamports) for [`BucketScheme::default_hybrid`].
pub const DEFAULT_HYBRID_MID_WIDTH_LAMPORTS: u64 = 2_500;
/// Default sub-buckets per doubling above `mid_max_lamports` (covers p95=141,736+).
pub const DEFAULT_HYBRID_LOG_SUB_BUCKETS: u8 = 4;

/// Default base width for [`BucketScheme::default_logarithmic`].
pub const DEFAULT_LOG_BASE_LAMPORTS: u64 = 500;
/// Default sub-buckets per doubling for [`BucketScheme::default_logarithmic`].
pub const DEFAULT_LOG_SUB_BUCKETS: u8 = 4;

/// Observed state of one submitted transaction or bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LandingStatus {
    /// Transaction is finalized (not merely processed/confirmed).
    Landed,
    /// Included but failed, or the bundle reported a transaction error.
    Failed,
    /// Known to the cluster but not yet confirmed.
    Pending,
    /// Not found (yet) by the status source.
    NotFound,
}

/// Reference to a submission: a direct-RPC signature or a Jito bundle id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmissionRef<'a> {
    /// Direct-RPC submission identified by its transaction signature.
    Signature(&'a str),
    /// Jito bundle submission identified by its bundle id.
    Bundle(&'a str),
}

/// Transport interface for landing status.
pub trait LandingStatusSource: Send + Sync {
    /// Returns the observed [`LandingStatus`] for `submission`.
    fn status(&self, submission: SubmissionRef<'_>) -> ArbResult<LandingStatus>;
}

/// Fee-bucketing strategy controlling how raw bid lamports map to bucket keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BucketScheme {
    /// Uniform linear width (`key = fee / width_lamports`). Legacy v1 default.
    /// Uniform bucket width in lamports; the bucket key is `fee / width_lamports`.
    Fixed {
        /// Uniform bucket width in lamports; the bucket key is `fee / width_lamports`.
        width_lamports: u64,
    },
    /// Constant-relative-width logarithmic buckets with `sub_buckets_per_doubling`
    /// linear subdivisions inside each power-of-two octave above `base_lamports`.
    Logarithmic {
        /// Fee in lamports at and above which logarithmic (power-of-two octave) bucketing starts.
        base_lamports: u64,
        /// Number of linear sub-buckets inside each doubling above `base_lamports`.
        sub_buckets_per_doubling: u8,
    },
    /// High-resolution linear grid in the low-fee zone, medium linear grid in
    /// the mid-fee zone, and bounded logarithmic tail above `mid_max_lamports`.
    Hybrid {
        /// Exclusive upper bound of the fine, low-fee linear zone, in lamports.
        fine_max_lamports: u64,
        /// Bucket width in lamports inside the fine zone.
        fine_width_lamports: u64,
        /// Exclusive upper bound of the mid-fee linear zone, in lamports.
        mid_max_lamports: u64,
        /// Bucket width in lamports inside the mid zone.
        mid_width_lamports: u64,
        /// Number of linear sub-buckets per doubling in the logarithmic tail above `mid_max_lamports`.
        log_sub_buckets_per_doubling: u8,
    },
    /// Sorted inclusive lower-bound cut-points derived from empirical fee samples.
    /// Key `0` covers `[0, b[0] - 1]`; key `i` covers `[b[i-1], b[i] - 1]`;
    /// key `len` covers `[b[len-1], u64::MAX]`.
    /// Sorted inclusive lower-bound fee cut-points in lamports; see the variant documentation for the key ranges they define.
    Adaptive {
        /// Sorted inclusive lower-bound fee cut-points in lamports; see the variant documentation for the key ranges they define.
        boundaries: Vec<u64>,
    },
}

impl Default for BucketScheme {
    fn default() -> Self {
        Self::default_hybrid()
    }
}

impl BucketScheme {
    /// Legacy v1 fixed-width scheme (`10_000` lamports per bucket).
    pub fn legacy_fixed() -> Self {
        Self::Fixed {
            width_lamports: FEE_BUCKET_LAMPORTS,
        }
    }

    /// Fixed-width scheme with a validated minimum width of 1 lamport.
    pub fn fixed(width_lamports: u64) -> Self {
        Self::Fixed {
            width_lamports: width_lamports.max(1),
        }
    }

    /// Default logarithmic scheme tuned for Solana fee magnitudes.
    pub fn default_logarithmic() -> Self {
        Self::Logarithmic {
            base_lamports: DEFAULT_LOG_BASE_LAMPORTS,
            sub_buckets_per_doubling: DEFAULT_LOG_SUB_BUCKETS,
        }
    }

    /// Default hybrid scheme: 250-lamport fine grid (`0..5k`), 2,500-lamport
    /// mid grid (`5k..25k`), then 4 sub-buckets per doubling (`25k..u64::MAX`).
    pub fn default_hybrid() -> Self {
        Self::Hybrid {
            fine_max_lamports: DEFAULT_HYBRID_FINE_MAX_LAMPORTS,
            fine_width_lamports: DEFAULT_HYBRID_FINE_WIDTH_LAMPORTS,
            mid_max_lamports: DEFAULT_HYBRID_MID_MAX_LAMPORTS,
            mid_width_lamports: DEFAULT_HYBRID_MID_WIDTH_LAMPORTS,
            log_sub_buckets_per_doubling: DEFAULT_HYBRID_LOG_SUB_BUCKETS,
        }
    }

    /// Builds an [`BucketScheme::Adaptive`] scheme using empirical integer
    /// quantile cut-points from raw observed fee samples.
    ///
    /// Falls back to [`BucketScheme::default_hybrid`] when `samples` is empty
    /// or `max_buckets <= 1`.
    pub fn adaptive_from_samples(samples: &[u64], max_buckets: usize) -> Self {
        let target_buckets = max_buckets.clamp(1, MAX_FEE_BUCKETS);
        if samples.is_empty() || target_buckets <= 1 {
            return Self::default_hybrid();
        }
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        let mut boundaries = Vec::with_capacity(target_buckets - 1);
        for i in 1..target_buckets {
            // Pure integer quantile index in `0..n`.
            let idx =
                (u128::from(i as u64) * u128::from(n as u64)) / u128::from(target_buckets as u64);
            let idx = usize::try_from(idx).unwrap_or(n - 1).min(n - 1);
            let value = sorted[idx];
            if value > 0 && boundaries.last().copied() != Some(value) {
                boundaries.push(value);
            }
        }
        Self::Adaptive { boundaries }.normalized()
    }

    /// Returns a validated, overflow-safe copy of this scheme.
    pub fn normalized(&self) -> Self {
        match self {
            Self::Fixed { width_lamports } => Self::Fixed {
                width_lamports: (*width_lamports).max(1),
            },
            Self::Logarithmic {
                base_lamports,
                sub_buckets_per_doubling,
            } => Self::Logarithmic {
                base_lamports: (*base_lamports).max(1),
                sub_buckets_per_doubling: (*sub_buckets_per_doubling).clamp(1, MAX_LOG_SUB_BUCKETS),
            },
            Self::Hybrid {
                fine_max_lamports,
                fine_width_lamports,
                mid_max_lamports,
                mid_width_lamports,
                log_sub_buckets_per_doubling,
            } => {
                let fine_w = (*fine_width_lamports).max(1);
                let mid_w = (*mid_width_lamports).max(1);
                let fine_max = *fine_max_lamports;
                let mid_max = (*mid_max_lamports).max(fine_max);
                Self::Hybrid {
                    fine_max_lamports: fine_max,
                    fine_width_lamports: fine_w,
                    mid_max_lamports: mid_max,
                    mid_width_lamports: mid_w,
                    log_sub_buckets_per_doubling: (*log_sub_buckets_per_doubling)
                        .clamp(1, MAX_LOG_SUB_BUCKETS),
                }
            }
            Self::Adaptive { boundaries } => {
                let mut clean: Vec<u64> = boundaries.iter().copied().filter(|&v| v > 0).collect();
                clean.sort_unstable();
                clean.dedup();
                if clean.len() >= MAX_FEE_BUCKETS {
                    clean.truncate(MAX_FEE_BUCKETS - 1);
                }
                Self::Adaptive { boundaries: clean }
            }
        }
    }

    /// Short canonical scheme identifier used in metrics and snapshot checks.
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Fixed { .. } => "fixed",
            Self::Logarithmic { .. } => "logarithmic",
            Self::Hybrid { .. } => "hybrid",
            Self::Adaptive { .. } => "adaptive",
        }
    }

    /// Maps a fee bid in lamports to its deterministic integer bucket key.
    ///
    /// Runs in O(1) for Fixed, Logarithmic, and Hybrid schemes and O(log k)
    /// for Adaptive. Overflow-safe across the entire `0..=u64::MAX` range.
    pub fn bucket_key(&self, fee_lamports: u64) -> u64 {
        match self {
            Self::Fixed { width_lamports } => fee_lamports / (*width_lamports).max(1),
            Self::Logarithmic {
                base_lamports,
                sub_buckets_per_doubling,
            } => log_bucket_key(
                fee_lamports,
                (*base_lamports).max(1),
                (*sub_buckets_per_doubling).clamp(1, MAX_LOG_SUB_BUCKETS),
            ),
            Self::Hybrid {
                fine_max_lamports,
                fine_width_lamports,
                mid_max_lamports,
                mid_width_lamports,
                log_sub_buckets_per_doubling,
            } => {
                let fine_w = (*fine_width_lamports).max(1);
                let mid_w = (*mid_width_lamports).max(1);
                let fine_max = *fine_max_lamports;
                let mid_max = (*mid_max_lamports).max(fine_max);
                let fine_count = div_ceil_u64(fine_max, fine_w);
                if fee_lamports < fine_max {
                    return fee_lamports / fine_w;
                }
                let mid_span = mid_max.saturating_sub(fine_max);
                let mid_count = div_ceil_u64(mid_span, mid_w);
                if fee_lamports < mid_max {
                    return fine_count.saturating_add((fee_lamports - fine_max) / mid_w);
                }
                let offset = fine_count.saturating_add(mid_count);
                let tail_base = mid_max.max(1);
                let sub = (*log_sub_buckets_per_doubling).clamp(1, MAX_LOG_SUB_BUCKETS);
                let tail_key =
                    log_bucket_key_from_base(fee_lamports.saturating_sub(mid_max), tail_base, sub);
                offset.saturating_add(tail_key)
            }
            Self::Adaptive { boundaries } => {
                u64::try_from(boundaries.partition_point(|&b| b <= fee_lamports))
                    .unwrap_or(u64::MAX)
            }
        }
    }

    /// Returns the inclusive `(min_fee_lamports, max_fee_lamports)` covered by `key`.
    pub fn bucket_range(&self, key: u64) -> (u64, u64) {
        match self {
            Self::Fixed { width_lamports } => {
                let w = (*width_lamports).max(1);
                let start = key.saturating_mul(w);
                let end = start.saturating_add(w - 1);
                (start, end)
            }
            Self::Logarithmic {
                base_lamports,
                sub_buckets_per_doubling,
            } => {
                let base = (*base_lamports).max(1);
                let sub = (*sub_buckets_per_doubling).clamp(1, MAX_LOG_SUB_BUCKETS);
                log_bucket_range(key, base, sub)
            }
            Self::Hybrid {
                fine_max_lamports,
                fine_width_lamports,
                mid_max_lamports,
                mid_width_lamports,
                log_sub_buckets_per_doubling,
            } => {
                let fine_w = (*fine_width_lamports).max(1);
                let mid_w = (*mid_width_lamports).max(1);
                let fine_max = *fine_max_lamports;
                let mid_max = (*mid_max_lamports).max(fine_max);
                let fine_count = div_ceil_u64(fine_max, fine_w);
                if key < fine_count {
                    let start = key.saturating_mul(fine_w);
                    let end = start
                        .saturating_add(fine_w - 1)
                        .min(fine_max.saturating_sub(1));
                    return (start, end);
                }
                let mid_span = mid_max.saturating_sub(fine_max);
                let mid_count = div_ceil_u64(mid_span, mid_w);
                let mid_offset = key - fine_count;
                if mid_offset < mid_count {
                    let start = fine_max.saturating_add(mid_offset.saturating_mul(mid_w));
                    let end = start
                        .saturating_add(mid_w - 1)
                        .min(mid_max.saturating_sub(1));
                    return (start, end);
                }
                let tail_key = key - fine_count.saturating_add(mid_count);
                let tail_base = mid_max.max(1);
                let sub = (*log_sub_buckets_per_doubling).clamp(1, MAX_LOG_SUB_BUCKETS);
                let (rel_lo, rel_hi) = log_bucket_range_from_base(tail_key, tail_base, sub);
                (
                    mid_max.saturating_add(rel_lo),
                    mid_max.saturating_add(rel_hi),
                )
            }
            Self::Adaptive { boundaries } => {
                let len = boundaries.len();
                if len == 0 {
                    return (0, u64::MAX);
                }
                let idx = usize::try_from(key).unwrap_or(len);
                if idx == 0 {
                    (0, boundaries[0].saturating_sub(1))
                } else if idx < len {
                    (boundaries[idx - 1], boundaries[idx].saturating_sub(1))
                } else {
                    (boundaries[len - 1], u64::MAX)
                }
            }
        }
    }
}

fn div_ceil_u64(numerator: u64, denominator: u64) -> u64 {
    let den = denominator.max(1);
    numerator / den + u64::from(!numerator.is_multiple_of(den))
}

/// Logarithmic key with key `0` covering `[0, base - 1]`, and subsequent
/// octaves covering `[base * 2^o, base * 2^(o+1) - 1]` subdivided into `sub`
/// linear sub-buckets.
fn log_bucket_key(fee_lamports: u64, base: u64, sub: u8) -> u64 {
    if fee_lamports < base {
        return 0;
    }
    let scaled = fee_lamports / base;
    let octave = 63 - scaled.leading_zeros();
    let octave_start = 1u64 << octave;
    let rem = scaled - octave_start;
    let sub_u128 = u128::from(sub);
    let sub_idx = (u128::from(rem) * sub_u128) / u128::from(octave_start);
    1u64.saturating_add(u64::from(octave).saturating_mul(u64::from(sub)))
        .saturating_add(u64::try_from(sub_idx).unwrap_or(0))
}

fn log_bucket_range(key: u64, base: u64, sub: u8) -> (u64, u64) {
    if key == 0 {
        return (0, base.saturating_sub(1));
    }
    let k = key - 1;
    let sub_u64 = u64::from(sub);
    let octave = k / sub_u64;
    let sub_idx = k % sub_u64;
    if octave >= 64 {
        return (u64::MAX, u64::MAX);
    }
    let lo_scaled = octave_sub_start_u128(octave, sub_idx, sub);
    let next_k = k.saturating_add(1);
    let next_octave = next_k / sub_u64;
    let next_sub_idx = next_k % sub_u64;
    let hi_scaled_excl = if next_octave >= 64 {
        u128::from(u64::MAX).saturating_add(1)
    } else {
        octave_sub_start_u128(next_octave, next_sub_idx, sub)
    };
    let start = u64::try_from(lo_scaled.saturating_mul(u128::from(base))).unwrap_or(u64::MAX);
    let end_excl = u128::from(base).saturating_mul(hi_scaled_excl);
    let end = if end_excl == 0 {
        start
    } else {
        u64::try_from(end_excl - 1).unwrap_or(u64::MAX)
    };
    (start, end.max(start))
}

/// Tail variant anchored at `rel = 0` covering `[0, base - 1]` as key `0`,
/// `[base, 2*base - 1]` subdivided as octave 0, etc.
fn log_bucket_key_from_base(rel_lamports: u64, base: u64, sub: u8) -> u64 {
    log_bucket_key(rel_lamports, base, sub)
}

fn log_bucket_range_from_base(key: u64, base: u64, sub: u8) -> (u64, u64) {
    log_bucket_range(key, base, sub)
}

/// Smallest integer `s >= 2^octave` such that `floor((s - 2^octave) * sub / 2^octave) >= sub_idx`.
fn octave_sub_start_u128(octave: u64, sub_idx: u64, sub: u8) -> u128 {
    let octave_start = 1u128 << octave;
    let sub_u128 = u128::from(sub.max(1));
    let offset = (u128::from(sub_idx) * octave_start).div_ceil(sub_u128);
    octave_start.saturating_add(offset)
}

/// Aggregate state for one bucket (global or fee-scoped).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BucketSnapshot {
    /// EWMA probability in `0..=PROBABILITY_SCALE`.
    pub ewma: u128,
    /// Total observations recorded in this bucket.
    pub samples: u64,
    /// Observations in this bucket that landed.
    pub landed: u64,
}

impl BucketSnapshot {
    fn record(&mut self, landed: bool, alpha_bps: u16) {
        let observation = if landed { PROBABILITY_SCALE } else { 0 };
        if self.samples == 0 {
            self.ewma = observation;
        } else {
            let alpha = u128::from(alpha_bps.min(10_000));
            let complement = 10_000 - alpha;
            self.ewma = (alpha * observation + complement * self.ewma) / 10_000;
        }
        self.samples = self.samples.saturating_add(1);
        if landed {
            self.landed = self.landed.saturating_add(1);
        }
    }
}

/// Versioned snapshot of tracker state for persistence, monitoring, and safe migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandingTrackerSnapshot {
    /// Schema version of the exported snapshot.
    pub schema_version: u32,
    /// Fee-bucket scheme in effect for the exported state.
    pub scheme: BucketScheme,
    /// EWMA smoothing weight, in basis points, recorded in the exported state.
    pub alpha_bps: u16,
    /// Minimum samples required before a bucket estimate is exposed, recorded in the exported state.
    pub min_samples: u32,
    /// Global (all-fees) bucket aggregate in the exported state.
    pub global: BucketSnapshot,
    /// Per-fee-bucket aggregates keyed by bucket key in the exported state.
    pub buckets: BTreeMap<u64, BucketSnapshot>,
    /// Original schema version if this state was migrated from an older tracker.
    pub migrated_from_version: Option<u32>,
    /// Historical observations retained only in `global` during a scheme change
    /// (because old bucket keys are incomparable to new bucket keys).
    pub migrated_global_only_samples: u64,
}

/// Explicit rejection when attempting to load incompatible historical state
/// without an intentional migration step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandingMigrationError {
    /// The snapshot's schema version does not match the version this build can load.
    IncompatibleSchemaVersion {
        /// Schema version expected by this build.
        expected: u32,
        /// Schema version found in the snapshot being loaded.
        actual: u32,
    },
    /// The snapshot's bucket scheme does not match the scheme this build expects.
    IncompatibleScheme {
        /// Bucket-scheme kind expected by this build.
        expected_kind: &'static str,
        /// Bucket-scheme kind found in the snapshot being loaded.
        actual_kind: &'static str,
    },
}

impl fmt::Display for LandingMigrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IncompatibleSchemaVersion { expected, actual } => write!(
                f,
                "landing tracker schema version mismatch: expected v{expected}, got v{actual}; run explicit migration before loading"
            ),
            Self::IncompatibleScheme {
                expected_kind,
                actual_kind,
            } => write!(
                f,
                "landing tracker bucket scheme mismatch: expected {expected_kind}, got {actual_kind}; run explicit migration before loading"
            ),
        }
    }
}

impl std::error::Error for LandingMigrationError {}

/// Per-bucket diagnostic row for monitoring distribution, sparsity, and hit rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BucketDiagnostic {
    /// Bucket key this diagnostic row describes.
    pub key: u64,
    /// Inclusive lower bound of this bucket's fee range, in lamports.
    pub range_start_lamports: u64,
    /// Inclusive upper bound of this bucket's fee range, in lamports.
    pub range_end_lamports: u64,
    /// Total observations recorded in this bucket.
    pub samples: u64,
    /// Observations in this bucket that landed.
    pub landed: u64,
    /// EWMA landing-probability numerator for this bucket (over `ewma_den`).
    pub ewma_num: u128,
    /// EWMA landing-probability denominator for this bucket.
    pub ewma_den: u128,
    /// Whether this bucket has at least the minimum samples required to expose an estimate.
    pub warm: bool,
}

#[derive(Debug)]
struct TrackerState {
    schema_version: u32,
    scheme: BucketScheme,
    alpha_bps: u16,
    min_samples: u32,
    global: BucketSnapshot,
    by_fee: BTreeMap<u64, BucketSnapshot>,
    migrated_from_version: Option<u32>,
    migrated_global_only_samples: u64,
}

/// Snapshot of the tracker for logs/metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LandingTrackerStats {
    /// Schema version of the tracker whose statistics were taken.
    pub schema_version: u32,
    /// Number of fee buckets currently active.
    pub active_buckets: usize,
    /// Total observations in the global bucket.
    pub samples: u64,
    /// Landed observations in the global bucket.
    pub landed: u64,
    /// Global EWMA landing-probability numerator (over `ewma_den`).
    pub ewma_num: u128,
    /// Global EWMA landing-probability denominator.
    pub ewma_den: u128,
    /// Historical observations retained only in the global bucket after a scheme migration.
    pub migrated_global_only_samples: u64,
}

/// Result of a probability lookup with explicit provenance (bucket vs global fallback).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbabilityEstimate {
    /// Landing-probability numerator (over `denominator`).
    pub numerator: u128,
    /// Landing-probability denominator.
    pub denominator: u128,
    /// Fee bucket key the estimate was looked up by.
    pub bucket_key: u64,
    /// Observations recorded in that fee bucket, whether or not it supplied the estimate.
    pub bucket_samples: u64,
    /// `true` when the specific fee bucket met `min_samples`; `false` when
    /// the global fallback supplied the estimate.
    pub from_fee_bucket: bool,
}

/// Fee-bucketed EWMA landing tracker. A measured probability is only exposed
/// once the relevant bucket (or the global bucket) has `min_samples`
/// observations; otherwise callers must fall back to a conservative prior.
#[derive(Debug)]
pub struct LandingTracker {
    state: Mutex<TrackerState>,
}

impl LandingTracker {
    /// Creates a v2 tracker using the default [`BucketScheme::default_hybrid`] scheme.
    pub fn new(alpha_bps: u16, min_samples: u32) -> Self {
        Self::with_scheme(alpha_bps, min_samples, BucketScheme::default_hybrid())
    }

    /// Creates a legacy-compatible v1 tracker using fixed-width buckets.
    pub fn with_fee_bucket_lamports(
        alpha_bps: u16,
        min_samples: u32,
        fee_bucket_lamports: u64,
    ) -> Self {
        Self {
            state: Mutex::new(TrackerState {
                schema_version: LEGACY_LANDING_TRACKER_SCHEMA_VERSION,
                scheme: BucketScheme::fixed(fee_bucket_lamports),
                alpha_bps: alpha_bps.min(10_000),
                min_samples: min_samples.max(1),
                global: BucketSnapshot::default(),
                by_fee: BTreeMap::new(),
                migrated_from_version: None,
                migrated_global_only_samples: 0,
            }),
        }
    }

    /// Creates a v2 tracker with an explicit [`BucketScheme`].
    pub fn with_scheme(alpha_bps: u16, min_samples: u32, scheme: BucketScheme) -> Self {
        Self {
            state: Mutex::new(TrackerState {
                schema_version: LANDING_TRACKER_SCHEMA_VERSION,
                scheme: scheme.normalized(),
                alpha_bps: alpha_bps.min(10_000),
                min_samples: min_samples.max(1),
                global: BucketSnapshot::default(),
                by_fee: BTreeMap::new(),
                migrated_from_version: None,
                migrated_global_only_samples: 0,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TrackerState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Returns the tracker's active schema version.
    pub fn schema_version(&self) -> u32 {
        self.lock().schema_version
    }

    /// Returns a clone of the active [`BucketScheme`].
    pub fn scheme(&self) -> BucketScheme {
        self.lock().scheme.clone()
    }

    /// Records one outcome. `fee_lamports` is the bid that influenced landing
    /// (priority fee + tip), not the total transaction cost.
    pub fn record(&self, fee_lamports: u64, landed: bool) {
        let mut state = self.lock();
        let alpha_bps = state.alpha_bps;
        state.global.record(landed, alpha_bps);
        let key = state.scheme.bucket_key(fee_lamports);
        let bucket = state.by_fee.entry(key).or_default();
        bucket.record(landed, alpha_bps);
        Self::prune_buckets(&mut state.by_fee);
    }

    /// Keeps the bucket map bounded by evicting the least-observed bucket.
    /// The global bucket always remains, so eviction never loses the ability
    /// to answer a probability query.
    fn prune_buckets(by_fee: &mut BTreeMap<u64, BucketSnapshot>) {
        while by_fee.len() > MAX_FEE_BUCKETS {
            let Some((&key, _)) = by_fee
                .iter()
                .min_by_key(|(key, bucket)| (bucket.samples, **key))
            else {
                break;
            };
            by_fee.remove(&key);
        }
    }

    /// Measured probability for a fee, or `None` until enough samples exist.
    /// Falls back to the global bucket when the fee bucket is still cold.
    pub fn probability(&self, fee_lamports: u64) -> Option<(u128, u128)> {
        let est = self.probability_with_source(fee_lamports)?;
        Some((est.numerator, est.denominator))
    }

    /// Measured probability along with bucket provenance (bucket hit vs global fallback).
    pub fn probability_with_source(&self, fee_lamports: u64) -> Option<ProbabilityEstimate> {
        let state = self.lock();
        let key = state.scheme.bucket_key(fee_lamports);
        let min_samples = u64::from(state.min_samples);
        if let Some(bucket) = state.by_fee.get(&key) {
            if bucket.samples >= min_samples {
                return Some(ProbabilityEstimate {
                    numerator: bucket.ewma,
                    denominator: PROBABILITY_SCALE,
                    bucket_key: key,
                    bucket_samples: bucket.samples,
                    from_fee_bucket: true,
                });
            }
        }
        if state.global.samples >= min_samples {
            let bucket_samples = state.by_fee.get(&key).map_or(0, |b| b.samples);
            return Some(ProbabilityEstimate {
                numerator: state.global.ewma,
                denominator: PROBABILITY_SCALE,
                bucket_key: key,
                bucket_samples,
                from_fee_bucket: false,
            });
        }
        None
    }

    /// Global measured probability, if warm enough.
    pub fn global_probability(&self) -> Option<(u128, u128)> {
        let state = self.lock();
        (state.global.samples >= u64::from(state.min_samples))
            .then_some((state.global.ewma, PROBABILITY_SCALE))
    }

    /// Summary statistics for logs and Prometheus gauges.
    pub fn stats(&self) -> LandingTrackerStats {
        let state = self.lock();
        LandingTrackerStats {
            schema_version: state.schema_version,
            active_buckets: state.by_fee.len(),
            samples: state.global.samples,
            landed: state.global.landed,
            ewma_num: state.global.ewma,
            ewma_den: PROBABILITY_SCALE,
            migrated_global_only_samples: state.migrated_global_only_samples,
        }
    }

    /// Returns per-bucket diagnostic rows sorted by bucket key.
    pub fn bucket_diagnostics(&self) -> Vec<BucketDiagnostic> {
        let state = self.lock();
        let min_samples = u64::from(state.min_samples);
        state
            .by_fee
            .iter()
            .map(|(&key, bucket)| {
                let (range_start_lamports, range_end_lamports) = state.scheme.bucket_range(key);
                BucketDiagnostic {
                    key,
                    range_start_lamports,
                    range_end_lamports,
                    samples: bucket.samples,
                    landed: bucket.landed,
                    ewma_num: bucket.ewma,
                    ewma_den: PROBABILITY_SCALE,
                    warm: bucket.samples >= min_samples,
                }
            })
            .collect()
    }

    /// Exports an immutable, versioned snapshot of the current tracker state.
    pub fn export_snapshot(&self) -> LandingTrackerSnapshot {
        let state = self.lock();
        LandingTrackerSnapshot {
            schema_version: state.schema_version,
            scheme: state.scheme.clone(),
            alpha_bps: state.alpha_bps,
            min_samples: state.min_samples,
            global: state.global,
            buckets: state.by_fee.clone(),
            migrated_from_version: state.migrated_from_version,
            migrated_global_only_samples: state.migrated_global_only_samples,
        }
    }

    /// Imports a snapshot strictly requiring matching schema version and bucket scheme.
    /// Prevents silently mixing legacy v1 bucket keys with v2 bucket keys.
    pub fn import_snapshot(
        &self,
        snapshot: &LandingTrackerSnapshot,
    ) -> Result<(), LandingMigrationError> {
        let mut state = self.lock();
        if snapshot.schema_version != state.schema_version {
            return Err(LandingMigrationError::IncompatibleSchemaVersion {
                expected: state.schema_version,
                actual: snapshot.schema_version,
            });
        }
        let normalized = snapshot.scheme.normalized();
        if normalized != state.scheme {
            return Err(LandingMigrationError::IncompatibleScheme {
                expected_kind: state.scheme.kind_name(),
                actual_kind: normalized.kind_name(),
            });
        }
        state.alpha_bps = snapshot.alpha_bps.min(10_000);
        state.min_samples = snapshot.min_samples.max(1);
        state.global = snapshot.global;
        state.by_fee = snapshot.buckets.clone();
        Self::prune_buckets(&mut state.by_fee);
        state.migrated_from_version = snapshot.migrated_from_version;
        state.migrated_global_only_samples = snapshot.migrated_global_only_samples;
        Ok(())
    }

    /// Migrates a snapshot from an older version or different [`BucketScheme`]
    /// into a v2 snapshot targeting `target_scheme`.
    ///
    /// - When the normalized schemes match exactly, per-bucket EWMA counts are
    ///   preserved verbatim.
    /// - When schemes differ, old bucket keys cannot be mapped honestly without
    ///   raw per-tx fees, so per-bucket counts start empty while the historical
    ///   `global` aggregate is preserved and tagged via
    ///   `migrated_from_version` / `migrated_global_only_samples`.
    pub fn migrate_snapshot(
        legacy: &LandingTrackerSnapshot,
        target_scheme: BucketScheme,
    ) -> LandingTrackerSnapshot {
        let target = target_scheme.normalized();
        let legacy_scheme = legacy.scheme.normalized();
        if legacy_scheme == target {
            LandingTrackerSnapshot {
                schema_version: LANDING_TRACKER_SCHEMA_VERSION,
                scheme: target,
                alpha_bps: legacy.alpha_bps.min(10_000),
                min_samples: legacy.min_samples.max(1),
                global: legacy.global,
                buckets: legacy.buckets.clone(),
                migrated_from_version: (legacy.schema_version != LANDING_TRACKER_SCHEMA_VERSION)
                    .then_some(legacy.schema_version)
                    .or(legacy.migrated_from_version),
                migrated_global_only_samples: legacy.migrated_global_only_samples,
            }
        } else {
            LandingTrackerSnapshot {
                schema_version: LANDING_TRACKER_SCHEMA_VERSION,
                scheme: target,
                alpha_bps: legacy.alpha_bps.min(10_000),
                min_samples: legacy.min_samples.max(1),
                global: legacy.global,
                buckets: BTreeMap::new(),
                migrated_from_version: Some(legacy.schema_version),
                migrated_global_only_samples: legacy.global.samples,
            }
        }
    }

    /// Rebuilds a fresh v2 tracker from raw historical `(fee_lamports, landed)`
    /// observations so zero per-bucket resolution is lost during migration.
    pub fn replay_observations(
        alpha_bps: u16,
        min_samples: u32,
        target_scheme: BucketScheme,
        observations: &[(u64, bool)],
    ) -> Self {
        let tracker = Self::with_scheme(alpha_bps, min_samples, target_scheme);
        for &(fee_lamports, landed) in observations {
            tracker.record(fee_lamports, landed);
        }
        tracker
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ewma_moves_toward_observations() {
        let tracker = LandingTracker::new(5_000, 2);
        tracker.record(10_000, true);
        assert_eq!(
            tracker.probability(10_000),
            None,
            "one sample is not enough"
        );
        tracker.record(10_000, false);
        // alpha 0.5: first = 1.0, second = 0.5.
        assert_eq!(
            tracker.probability(10_000),
            Some((500_000, PROBABILITY_SCALE))
        );
    }

    #[test]
    fn fee_bucket_falls_back_to_global() {
        let tracker = LandingTracker::with_fee_bucket_lamports(5_000, 1, FEE_BUCKET_LAMPORTS);
        tracker.record(10_000, true);
        tracker.record(20_000, false);
        // 10k bucket = 1.0, 20k bucket = 0.0.
        assert_eq!(
            tracker.probability(10_000),
            Some((PROBABILITY_SCALE, PROBABILITY_SCALE))
        );
        assert_eq!(tracker.probability(20_000), Some((0, PROBABILITY_SCALE)));
        // Unknown bucket uses the global EWMA (0.5 with alpha 50%).
        let est = tracker.probability_with_source(99_000).expect("fallback");
        assert!(!est.from_fee_bucket);
        assert_eq!(
            (est.numerator, est.denominator),
            (500_000, PROBABILITY_SCALE)
        );
    }

    #[test]
    fn fee_buckets_are_pruned_to_the_cap() {
        let tracker = LandingTracker::with_fee_bucket_lamports(5_000, 1, FEE_BUCKET_LAMPORTS);
        // One extra bucket over the cap, each with a distinct fee level.
        for i in 0..=MAX_FEE_BUCKETS {
            tracker.record(u64::try_from(i).unwrap() * FEE_BUCKET_LAMPORTS, true);
        }
        let state = tracker.lock();
        assert_eq!(state.by_fee.len(), MAX_FEE_BUCKETS);
        // The first bucket has the same sample count as the rest, so the
        // lowest key is evicted; recent buckets survive.
        assert!(!state.by_fee.contains_key(&0));
        assert!(state
            .by_fee
            .contains_key(&u64::try_from(MAX_FEE_BUCKETS).unwrap()));
        drop(state);
        // Eviction never removes the global fallback.
        assert!(tracker.global_probability().is_some());
    }

    #[test]
    fn alpha_one_hundred_percent_tracks_last_outcome() {
        let tracker = LandingTracker::new(10_000, 1);
        tracker.record(0, true);
        tracker.record(0, false);
        assert_eq!(tracker.probability(0), Some((0, PROBABILITY_SCALE)));
        assert_eq!(
            tracker.stats(),
            LandingTrackerStats {
                schema_version: LANDING_TRACKER_SCHEMA_VERSION,
                active_buckets: 1,
                samples: 2,
                landed: 1,
                ewma_num: 0,
                ewma_den: PROBABILITY_SCALE,
                migrated_global_only_samples: 0,
            }
        );
    }

    #[test]
    fn hybrid_separates_observed_jito_percentiles_while_legacy_collapses_them() {
        let legacy = BucketScheme::legacy_fixed();
        let hybrid = BucketScheme::default_hybrid();

        // Observed anchors from tip_floor: p50=1,000, p75=1,444, EMA=1,632,
        // anti-spam PF + p75 tip = 2,481, 9,500 bid, p95=141,736.
        assert_eq!(legacy.bucket_key(1_000), 0);
        assert_eq!(legacy.bucket_key(1_444), 0);
        assert_eq!(legacy.bucket_key(1_632), 0);
        assert_eq!(legacy.bucket_key(2_481), 0);
        assert_eq!(legacy.bucket_key(9_500), 0);

        let k_p50 = hybrid.bucket_key(1_000);
        let k_p75 = hybrid.bucket_key(1_444);
        let k_ema = hybrid.bucket_key(1_632);
        let k_bundle = hybrid.bucket_key(2_481);
        let k_9k5 = hybrid.bucket_key(9_500);
        let k_p95 = hybrid.bucket_key(141_736);
        assert!(
            k_p50 < k_p75 && k_p75 < k_ema && k_ema < k_bundle && k_bundle < k_9k5 && k_9k5 < k_p95
        );
    }

    #[test]
    fn all_schemes_handle_zero_boundaries_and_u64_max_without_overflow() {
        let schemes = [
            BucketScheme::legacy_fixed(),
            BucketScheme::fixed(0), // normalized to 1
            BucketScheme::default_logarithmic(),
            BucketScheme::default_hybrid(),
            BucketScheme::adaptive_from_samples(&[0, 500, 1_000, 1_444, 141_736, u64::MAX], 8),
        ];
        let probes = [
            0u64,
            1,
            249,
            250,
            499,
            500,
            999,
            1_000,
            1_444,
            4_999,
            5_000,
            24_999,
            25_000,
            141_736,
            1_000_000_000,
            u64::MAX / 2,
            u64::MAX - 1,
            u64::MAX,
        ];
        for scheme in schemes {
            let mut prev = 0u64;
            for &fee in &probes {
                let key = scheme.bucket_key(fee);
                assert!(
                    key >= prev,
                    "scheme {} non-monotonic at {fee}",
                    scheme.kind_name()
                );
                let (lo, hi) = scheme.bucket_range(key);
                assert!(
                    lo <= hi,
                    "scheme {} inverted range ({lo}, {hi}) for key {key} fee {fee}",
                    scheme.kind_name()
                );
                assert!(
                    fee >= lo && fee <= hi,
                    "scheme {} range ({lo}..={hi}) does not contain fee {fee} (key {key})",
                    scheme.kind_name()
                );
                prev = key;
            }
        }
    }

    #[test]
    fn import_rejects_mixing_legacy_and_v2_without_migration_and_migration_preserves_global() {
        let legacy_tracker =
            LandingTracker::with_fee_bucket_lamports(5_000, 2, FEE_BUCKET_LAMPORTS);
        for _ in 0..4 {
            legacy_tracker.record(1_000, false);
        }
        for _ in 0..4 {
            legacy_tracker.record(1_444, true);
        }
        let legacy_snap = legacy_tracker.export_snapshot();
        assert_eq!(
            legacy_snap.schema_version,
            LEGACY_LANDING_TRACKER_SCHEMA_VERSION
        );

        let v2_tracker = LandingTracker::new(5_000, 2);
        let err = v2_tracker
            .import_snapshot(&legacy_snap)
            .expect_err("must reject v1 snapshot into v2 tracker");
        assert!(matches!(
            err,
            LandingMigrationError::IncompatibleSchemaVersion {
                expected: 2,
                actual: 1
            }
        ));

        let same_ver_wrong_scheme = LandingTrackerSnapshot {
            schema_version: LANDING_TRACKER_SCHEMA_VERSION,
            ..legacy_snap.clone()
        };
        let err2 = v2_tracker
            .import_snapshot(&same_ver_wrong_scheme)
            .expect_err("must reject fixed snapshot into hybrid tracker");
        assert!(matches!(
            err2,
            LandingMigrationError::IncompatibleScheme {
                expected_kind: "hybrid",
                actual_kind: "fixed"
            }
        ));

        let migrated =
            LandingTracker::migrate_snapshot(&legacy_snap, BucketScheme::default_hybrid());
        assert_eq!(migrated.schema_version, LANDING_TRACKER_SCHEMA_VERSION);
        assert!(
            migrated.buckets.is_empty(),
            "old bucket keys must not pollute v2 buckets"
        );
        assert_eq!(migrated.migrated_from_version, Some(1));
        assert_eq!(migrated.migrated_global_only_samples, 8);
        assert_eq!(migrated.global.samples, 8);
        v2_tracker
            .import_snapshot(&migrated)
            .expect("migrated snapshot must import cleanly");
        assert_eq!(v2_tracker.stats().samples, 8);
        assert_eq!(v2_tracker.stats().migrated_global_only_samples, 8);
        assert!(v2_tracker.global_probability().is_some());
    }

    #[test]
    fn sparse_buckets_fall_back_without_empty_bucket_bias_and_are_deterministic() {
        let observations = [
            (1_000u64, false),
            (1_000, false),
            (1_000, false),
            (1_444, true),
            (1_444, true),
            (1_444, true),
            (141_736, true), // single cold sample
        ];
        let a = LandingTracker::replay_observations(
            2_000,
            3,
            BucketScheme::default_hybrid(),
            &observations,
        );
        let b = LandingTracker::replay_observations(
            2_000,
            3,
            BucketScheme::default_hybrid(),
            &observations,
        );
        assert_eq!(a.export_snapshot(), b.export_snapshot());

        // Cold bucket (1 sample < min_samples=3) must fall back to global, never report 100%.
        let cold = a.probability_with_source(141_736).expect("global fallback");
        assert!(!cold.from_fee_bucket);
        assert_eq!(cold.bucket_samples, 1);
        assert!(cold.numerator < PROBABILITY_SCALE);

        // Unseen bucket (0 samples) also falls back to global.
        let empty = a.probability_with_source(50_000).expect("global fallback");
        assert!(!empty.from_fee_bucket);
        assert_eq!(empty.bucket_samples, 0);
        assert_eq!(empty.numerator, cold.numerator);

        // Warm buckets stay cleanly separated.
        let p50 = a.probability_with_source(1_000).expect("warm p50");
        let p75 = a.probability_with_source(1_444).expect("warm p75");
        assert!(p50.from_fee_bucket && p75.from_fee_bucket);
        assert_eq!(p50.numerator, 0);
        assert_eq!(p75.numerator, PROBABILITY_SCALE);
    }

    #[test]
    fn bucket_diagnostics_report_ranges_and_warmth() {
        let tracker = LandingTracker::new(5_000, 2);
        tracker.record(1_000, false);
        tracker.record(1_000, false);
        tracker.record(1_444, true);
        let diags = tracker.bucket_diagnostics();
        assert_eq!(diags.len(), 2);
        assert!(diags[0].warm);
        assert_eq!(
            (diags[0].range_start_lamports, diags[0].range_end_lamports),
            (1_000, 1_249)
        );
        assert!(!diags[1].warm);
        assert_eq!(
            (diags[1].range_start_lamports, diags[1].range_end_lamports),
            (1_250, 1_499)
        );
    }
}
