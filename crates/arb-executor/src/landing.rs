//! Measured landing probability for submitted transactions and bundles.
//!
//! The landing probability that feeds EV ranking must be measured, not
//! assumed: `p_land(g) = landed(g) / sent(g)`, smoothed with an EWMA so a
//! handful of recent outcomes does not dominate. Observations are bucketed by
//! the fee paid (priority fee + tip) because landing probability is a function
//! of the auction bid.
//!
//! This module is pure and transport-free. The binary implements
//! [`LandingStatusSource`] over `getSignatureStatuses` / `getBundleStatuses`.

use arb_errors::ArbResult;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// Fixed-point denominator for probabilities.
pub const PROBABILITY_SCALE: u128 = 1_000_000;

/// Width of one fee bucket, in lamports.
pub const FEE_BUCKET_LAMPORTS: u64 = 10_000;

/// Hard cap on retained fee buckets. Fee buckets are keyed by an unbounded
/// input (the bid), so the map must be pruned or a long-running bot would
/// leak memory as fee levels drift.
pub const MAX_FEE_BUCKETS: usize = 256;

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
    Signature(&'a str),
    Bundle(&'a str),
}

/// Transport interface for landing status.
pub trait LandingStatusSource: Send + Sync {
    fn status(&self, submission: SubmissionRef<'_>) -> ArbResult<LandingStatus>;
}

#[derive(Debug, Clone, Copy, Default)]
struct Bucket {
    /// EWMA probability in `0..=PROBABILITY_SCALE`.
    ewma: u128,
    samples: u64,
    landed: u64,
}

impl Bucket {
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

#[derive(Debug)]
struct TrackerState {
    alpha_bps: u16,
    min_samples: u32,
    fee_bucket_lamports: u64,
    global: Bucket,
    by_fee: BTreeMap<u64, Bucket>,
}

/// Snapshot of the tracker for logs/metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LandingTrackerStats {
    pub samples: u64,
    pub landed: u64,
    pub ewma_num: u128,
    pub ewma_den: u128,
}

/// Fee-bucketed EWMA landing tracker. A measured probability is only exposed
/// once the relevant bucket (or the global bucket) has `min_samples`
/// observations; otherwise callers must fall back to a conservative prior.
#[derive(Debug)]
pub struct LandingTracker {
    state: Mutex<TrackerState>,
}

impl LandingTracker {
    pub fn new(alpha_bps: u16, min_samples: u32) -> Self {
        Self::with_fee_bucket_lamports(alpha_bps, min_samples, FEE_BUCKET_LAMPORTS)
    }

    pub fn with_fee_bucket_lamports(
        alpha_bps: u16,
        min_samples: u32,
        fee_bucket_lamports: u64,
    ) -> Self {
        Self {
            state: Mutex::new(TrackerState {
                alpha_bps: alpha_bps.min(10_000),
                min_samples: min_samples.max(1),
                fee_bucket_lamports: fee_bucket_lamports.max(1),
                global: Bucket::default(),
                by_fee: BTreeMap::new(),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TrackerState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Records one outcome. `fee_lamports` is the bid that influenced landing
    /// (priority fee + tip), not the total transaction cost.
    pub fn record(&self, fee_lamports: u64, landed: bool) {
        let mut state = self.lock();
        let alpha_bps = state.alpha_bps;
        let bucket_width = state.fee_bucket_lamports;
        state.global.record(landed, alpha_bps);
        let key = fee_lamports / bucket_width;
        let bucket = state.by_fee.entry(key).or_default();
        bucket.record(landed, alpha_bps);
        Self::prune_buckets(&mut state.by_fee);
    }

    /// Keeps the bucket map bounded by evicting the least-observed bucket.
    /// The global bucket always remains, so eviction never loses the ability
    /// to answer a probability query.
    fn prune_buckets(by_fee: &mut BTreeMap<u64, Bucket>) {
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
        let state = self.lock();
        let key = fee_lamports / state.fee_bucket_lamports;
        let bucket = state
            .by_fee
            .get(&key)
            .filter(|b| b.samples >= u64::from(state.min_samples))
            .or_else(|| {
                (state.global.samples >= u64::from(state.min_samples)).then_some(&state.global)
            })?;
        Some((bucket.ewma, PROBABILITY_SCALE))
    }

    /// Global measured probability, if warm enough.
    pub fn global_probability(&self) -> Option<(u128, u128)> {
        let state = self.lock();
        (state.global.samples >= u64::from(state.min_samples))
            .then_some((state.global.ewma, PROBABILITY_SCALE))
    }

    pub fn stats(&self) -> LandingTrackerStats {
        let state = self.lock();
        LandingTrackerStats {
            samples: state.global.samples,
            landed: state.global.landed,
            ewma_num: state.global.ewma,
            ewma_den: PROBABILITY_SCALE,
        }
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
        let tracker = LandingTracker::new(5_000, 1);
        tracker.record(10_000, true);
        tracker.record(20_000, false);
        // 10k bucket = 1.0, 20k bucket = 0.0.
        assert_eq!(
            tracker.probability(10_000),
            Some((PROBABILITY_SCALE, PROBABILITY_SCALE))
        );
        assert_eq!(tracker.probability(20_000), Some((0, PROBABILITY_SCALE)));
        // Unknown bucket uses the global EWMA (0.5 with alpha 50%).
        assert_eq!(
            tracker.probability(99_000),
            Some((500_000, PROBABILITY_SCALE))
        );
    }

    #[test]
    fn fee_buckets_are_pruned_to_the_cap() {
        let tracker = LandingTracker::new(5_000, 1);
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
                samples: 2,
                landed: 1,
                ewma_num: 0,
                ewma_den: PROBABILITY_SCALE,
            }
        );
    }
}
