//! Landed-observation V1 priority-fee estimator.
//!
//! On Transaction V1 the priority fee is an absolute lamport total in
//! the message configuration — there is no per-CU price to derive it
//! from. This estimator therefore learns from *landed* V1 transactions:
//! each observation carries the actual `transactionConfig.priorityFee`
//! paid, the compute units that transaction requested, the slot it
//! landed in, and a fingerprint of its writable account set.
//!
//! Estimation selects the configured percentile (p90 by default,
//! preserving the prior market-signal policy) over the *raw* observed
//! lamport totals and clamps to explicit [min, max] bounds. The compute
//! unit limit is deliberately not an input: on V1 the fee is already an
//! absolute total, so it is never re-derived by multiplying a per-CU
//! price by a CU limit (that formula belongs to Legacy/V0). The raw
//! market estimate is reported separately from the fee actually applied.
//! With too few observations it falls back to a flat configurable
//! lamport amount.

use arb_errors::ArbResult;
use solana_pubkey::Pubkey;
use std::collections::VecDeque;
use std::sync::Mutex;

/// One landed V1 transaction's actual priority-fee observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V1PriorityObservation {
    /// Actual `transactionConfig.priorityFee` paid by the landed V1 transaction, in lamports.
    pub priority_fee_lamports: u64,
    /// Compute units requested by the landed V1 transaction.
    pub compute_units: u32,
    /// Slot in which the V1 transaction landed.
    pub slot: u64,
    /// Fingerprint of the transaction's writable account set.
    pub writable_fingerprint: u64,
}

/// Estimator policy (all values policy-configurable, none hard-coded
/// business limits beyond the documented defaults).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V1PriorityConfig {
    /// Percentile (bps) over raw landed V1 totals. Default p90.
    pub percentile_bps: u16,
    /// Minimum observations (per fingerprint, else global pool) to trust.
    pub min_samples: usize,
    /// Flat lamport fallback when observations are insufficient.
    pub fallback_lamports: u64,
    /// Lower bound for every estimate.
    pub min_lamports: u64,
    /// Upper bound for every estimate (the risk priority-fee cap).
    pub max_lamports: u64,
    /// Ring-buffer capacity for retained observations.
    pub max_observations: usize,
    /// Maximum age (slots) of the newest observation before the estimate is
    /// treated as stale and the fallback is applied. `0` disables the check.
    pub max_age_slots: u64,
}

impl Default for V1PriorityConfig {
    fn default() -> Self {
        Self {
            percentile_bps: 9_000,
            min_samples: 20,
            fallback_lamports: 25_000,
            min_lamports: 0,
            max_lamports: u64::MAX,
            max_observations: 512,
            max_age_slots: 0,
        }
    }
}

/// Result of one estimation, with provenance for logging/metrics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V1PriorityEstimate {
    /// Raw percentile of landed V1 priority-fee totals, before policy
    /// clamps. This is the market estimate only; it is never the fee
    /// applied to the transaction by itself.
    pub market_estimate_lamports: Option<u64>,
    /// Fee actually applied after bounds, staleness and fallback policy.
    pub applied_fee_lamports: u64,
    /// `"observed_v1"` when based on landed observations, `"stale"` when the
    /// newest observation is too old, else `"fallback"`.
    pub source: &'static str,
    /// Observations in the pool actually used.
    pub sample_count: usize,
    /// Observations matching the writable fingerprint exactly.
    pub matched_samples: usize,
    /// Slots between the newest observation and the supplied head slot.
    pub data_age_slots: Option<u64>,
}

/// FNV-1a fingerprint over the sorted writable account set.
pub fn writable_fingerprint(writable: &[Pubkey]) -> u64 {
    let mut keys: Vec<&Pubkey> = writable.iter().collect();
    keys.sort_unstable();
    keys.dedup();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for key in keys {
        for byte in key.as_ref() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

/// Thread-safe landed-observation estimator.
#[derive(Debug)]
pub struct V1PriorityEstimator {
    config: V1PriorityConfig,
    observations: Mutex<VecDeque<V1PriorityObservation>>,
}

impl V1PriorityEstimator {
    /// Creates an estimator from `config`, clamping the percentile to at most 10,000 bps and the minimum sample count to at least one.
    pub fn new(config: V1PriorityConfig) -> Self {
        Self {
            config: V1PriorityConfig {
                percentile_bps: config.percentile_bps.min(10_000),
                min_samples: config.min_samples.max(1),
                ..config
            },
            observations: Mutex::new(VecDeque::new()),
        }
    }

    /// Creates an estimator with the given percentile, fallback, minimum, minimum-sample count, and maximum cap, using defaults for the remaining policy fields.
    pub fn with_configured_caps(
        percentile_bps: u16,
        fallback_lamports: u64,
        min_lamports: u64,
        min_samples: usize,
        max_lamports: u64,
    ) -> Self {
        Self::new(V1PriorityConfig {
            percentile_bps,
            fallback_lamports,
            min_lamports,
            min_samples,
            max_lamports,
            ..V1PriorityConfig::default()
        })
    }

    /// Sets how old the newest observation may be before the estimate falls
    /// back. `0` disables staleness rejection.
    pub fn with_max_age_slots(mut self, max_age_slots: u64) -> Self {
        self.config.max_age_slots = max_age_slots;
        self
    }

    /// Record one landed V1 observation. Zero-CU observations carry no
    /// usable auction-efficiency data and are ignored.
    pub fn observe(&self, observation: V1PriorityObservation) {
        if observation.compute_units == 0 {
            return;
        }
        let mut guard = self
            .observations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.push_back(observation);
        while guard.len() > self.config.max_observations.max(1) {
            guard.pop_front();
        }
    }

    /// Returns the number of observations currently retained.
    pub fn observation_count(&self) -> usize {
        self.observations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    fn clamp_fee(&self, fee: u64) -> u64 {
        fee.clamp(
            self.config.min_lamports,
            self.config.max_lamports.max(self.config.min_lamports),
        )
    }

    /// Estimate the V1 total priority fee.
    ///
    /// The CU limit is intentionally absent from this signature: a V1 fee is
    /// an absolute lamport total and is never re-derived from a per-CU price.
    /// `head_slot == 0` disables data-age reporting and staleness rejection.
    pub fn estimate(&self, writable: &[Pubkey], head_slot: u64) -> V1PriorityEstimate {
        let fingerprint = writable_fingerprint(writable);
        let guard = self
            .observations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let matched: Vec<V1PriorityObservation> = guard
            .iter()
            .copied()
            .filter(|obs| obs.writable_fingerprint == fingerprint)
            .collect();
        let matched_samples = matched.len();
        // Global pool fallback when fingerprint-specific data is thin.
        let pool_owned: Vec<V1PriorityObservation> = if matched_samples >= self.config.min_samples {
            matched
        } else {
            guard.iter().copied().collect()
        };
        let pool: &[V1PriorityObservation] = &pool_owned;
        let data_age_slots = if head_slot == 0 {
            None
        } else {
            pool.iter()
                .map(|obs| obs.slot)
                .max()
                .map(|newest| head_slot.saturating_sub(newest))
        };
        if pool.len() < self.config.min_samples {
            return V1PriorityEstimate {
                market_estimate_lamports: None,
                applied_fee_lamports: self.clamp_fee(self.config.fallback_lamports),
                source: "fallback",
                sample_count: pool.len(),
                matched_samples,
                data_age_slots,
            };
        }
        if self.config.max_age_slots > 0 {
            if let Some(age) = data_age_slots {
                if age > self.config.max_age_slots {
                    return V1PriorityEstimate {
                        market_estimate_lamports: None,
                        applied_fee_lamports: self.clamp_fee(self.config.fallback_lamports),
                        source: "stale",
                        sample_count: pool.len(),
                        matched_samples,
                        data_age_slots,
                    };
                }
            }
        }
        let mut raw: Vec<u64> = pool.iter().map(|obs| obs.priority_fee_lamports).collect();
        raw.sort_unstable();
        let n = u128::try_from(raw.len()).unwrap_or(0);
        let rank = (u128::from(self.config.percentile_bps) * n)
            .div_ceil(10_000)
            .max(1);
        let index = usize::try_from(rank - 1).unwrap_or(0).min(raw.len() - 1);
        let market = raw[index];
        V1PriorityEstimate {
            market_estimate_lamports: Some(market),
            applied_fee_lamports: self.clamp_fee(market),
            source: "observed_v1",
            sample_count: pool.len(),
            matched_samples,
            data_age_slots,
        }
    }

    /// Convenience wrapper returning only the fee (infallible by design:
    /// insufficient data yields the configured fallback).
    pub fn estimate_fee(&self, writable: &[Pubkey]) -> ArbResult<u64> {
        Ok(self.estimate(writable, 0).applied_fee_lamports)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(priority: u64, cu: u32, slot: u64, fp: u64) -> V1PriorityObservation {
        V1PriorityObservation {
            priority_fee_lamports: priority,
            compute_units: cu,
            slot,
            writable_fingerprint: fp,
        }
    }

    #[test]
    fn fallback_when_no_observations() {
        let est = V1PriorityEstimator::new(V1PriorityConfig::default());
        let e = est.estimate(&[], 1_000);
        assert_eq!(e.source, "fallback");
        assert_eq!(e.applied_fee_lamports, 25_000);
        assert_eq!(e.market_estimate_lamports, None);
        assert_eq!(e.sample_count, 0);
    }

    #[test]
    fn observed_percentile_uses_raw_totals_not_cu_scaling() {
        let cfg = V1PriorityConfig {
            min_samples: 4,
            percentile_bps: 5_000,
            ..V1PriorityConfig::default()
        };
        let est = V1PriorityEstimator::new(cfg);
        // 4 observations at CU=100k with priorities 1k,2k,3k,4k.
        for (i, p) in [1_000u64, 2_000, 3_000, 4_000].iter().enumerate() {
            est.observe(obs(*p, 100_000, 100 + i as u64, 7));
        }
        // p50 nearest-rank over raw totals: rank=ceil(.5*4)=2 -> 2000.
        let e = est.estimate(&[], 200);
        assert_eq!(e.source, "observed_v1");
        assert_eq!(e.applied_fee_lamports, 2_000);
        assert_eq!(e.market_estimate_lamports, Some(2_000));
        assert_eq!(e.data_age_slots, Some(200 - 103));
        // V1 fee is absolute: a different CU limit never rescales it.
        let e2 = est.estimate(&[], 200);
        assert_eq!(e2.applied_fee_lamports, 2_000);
        let e0 = est.estimate(&[], 200);
        assert_eq!(e0.applied_fee_lamports, 2_000);
    }

    #[test]
    fn fingerprint_grouping_falls_back_to_global_pool() {
        let cfg = V1PriorityConfig {
            min_samples: 3,
            ..V1PriorityConfig::default()
        };
        let est = V1PriorityEstimator::new(cfg);
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let fp_a = writable_fingerprint(&[a]);
        let fp_b = writable_fingerprint(&[b]);
        assert_ne!(fp_a, fp_b);
        for i in 0..3 {
            est.observe(obs(9_000, 100_000, 10 + i, fp_a));
        }
        // Querying b's fingerprint: matched=0 < min -> global pool used,
        // but matched_samples reports the exact-match count honestly.
        let e = est.estimate(&[b], 100);
        assert_eq!(e.matched_samples, 0);
        assert_eq!(e.source, "observed_v1");
        assert_eq!(e.applied_fee_lamports, 9_000);
        est.observe(V1PriorityObservation {
            priority_fee_lamports: 5_000,
            compute_units: 0,
            slot: 99,
            writable_fingerprint: fp_b,
        });
        assert_eq!(est.observation_count(), 3, "zero-CU observations ignored");
    }

    #[test]
    fn stale_observations_fall_back() {
        let cfg = V1PriorityConfig {
            min_samples: 1,
            max_age_slots: 10,
            ..V1PriorityConfig::default()
        };
        let est = V1PriorityEstimator::new(cfg);
        est.observe(obs(9_000, 100_000, 100, 0));
        let fresh = est.estimate(&[], 105);
        assert_eq!(fresh.source, "observed_v1");
        let stale = est.estimate(&[], 1_000);
        assert_eq!(stale.source, "stale");
        assert_eq!(stale.applied_fee_lamports, 25_000);
        assert_eq!(stale.market_estimate_lamports, None);
    }

    #[test]
    fn clamps_to_configured_bounds() {
        let cfg = V1PriorityConfig {
            min_samples: 1,
            max_lamports: 5_000,
            min_lamports: 100,
            ..V1PriorityConfig::default()
        };
        let est = V1PriorityEstimator::new(cfg);
        est.observe(obs(9_999_999, 100_000, 1, 0));
        assert_eq!(est.estimate_fee(&[]).unwrap(), 5_000);
        let est2 = V1PriorityEstimator::new(V1PriorityConfig {
            min_lamports: 777,
            fallback_lamports: 10,
            ..V1PriorityConfig::default()
        });
        assert_eq!(est2.estimate_fee(&[]).unwrap(), 777);
    }
}
