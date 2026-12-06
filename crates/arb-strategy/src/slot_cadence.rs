//! Slot-cadence tracking for dynamic staleness limits.
//!
//! A fixed `max_staleness_slots` treats every slot as one nominal ~400 ms
//! step. Real clusters deviate: a degraded or testnet cluster stretches slot
//! cadence several-fold, so the same slot age means much older wall-clock
//! data, and a strict slot-count rejection then spams false staleness
//! rejections during slowdowns. This estimator measures the observed cadence
//! from successive `ClockContext` samples (integer EWMA, no floating point in
//! decisions) and scales the configured staleness floor by up to
//! [`MAX_CADENCE_SCALE`], never below it. On a healthy ~400 ms cluster the
//! effective limit equals the configured one.

use arb_types::ClockContext;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// Nominal Solana slot time: 400 ms.
pub const NOMINAL_US_PER_SLOT: u64 = 400_000;

/// Observed-cadence clamp: below 100 ms the sample is clock noise, above
/// 10 s the cluster is effectively halted and the cap governs.
const MIN_OBSERVED_US_PER_SLOT: u64 = 100_000;
const MAX_OBSERVED_US_PER_SLOT: u64 = 10_000_000;

/// EWMA weight of each new sample: alpha = 1/8.
const EWMA_NUM: u64 = 1;
const EWMA_DEN: u64 = 8;

/// Maximum multiplicative loosening of the configured staleness floor.
const MAX_CADENCE_SCALE: u64 = 4;

/// Lock-free estimator of the observed slot cadence (microseconds per slot).
#[derive(Debug, Default)]
pub struct SlotCadenceEstimator {
    cadence_us: AtomicU64,
    last_slot: AtomicU64,
    last_ts: AtomicI64,
}

impl SlotCadenceEstimator {
    /// Feed one clock observation. The first observation is only remembered;
    /// every later one refines the EWMA from the elapsed slots and seconds.
    pub fn observe(&self, clock: &ClockContext) {
        let prev_slot = self.last_slot.load(Ordering::SeqCst);
        let prev_ts = self.last_ts.load(Ordering::SeqCst);
        self.last_slot.store(clock.slot.0, Ordering::SeqCst);
        self.last_ts.store(clock.unix_timestamp, Ordering::SeqCst);
        if prev_slot == 0 || prev_ts == 0 {
            return;
        }
        let delta_slots = clock.slot.0.saturating_sub(prev_slot);
        let delta_ts = clock.unix_timestamp.saturating_sub(prev_ts);
        if delta_slots == 0 || delta_ts <= 0 {
            return;
        }
        let sample_us = match u64::try_from(delta_ts) {
            Ok(delta_ts) => delta_ts
                .checked_mul(1_000_000)
                .and_then(|v| v.checked_div(delta_slots))
                .unwrap_or(MAX_OBSERVED_US_PER_SLOT),
            Err(_) => MAX_OBSERVED_US_PER_SLOT,
        };
        let sample_us = sample_us.clamp(MIN_OBSERVED_US_PER_SLOT, MAX_OBSERVED_US_PER_SLOT);
        let current = self.cadence_us.load(Ordering::SeqCst);
        let next = if current == 0 {
            sample_us
        } else {
            (current * (EWMA_DEN - EWMA_NUM) + sample_us * EWMA_NUM) / EWMA_DEN
        };
        self.cadence_us.store(next, Ordering::SeqCst);
    }

    /// Observed cadence in microseconds per slot; the nominal 400 ms until
    /// enough samples have accumulated.
    pub fn cadence_us(&self) -> u64 {
        let cadence = self.cadence_us.load(Ordering::SeqCst);
        if cadence == 0 {
            NOMINAL_US_PER_SLOT
        } else {
            cadence
        }
    }

    /// Dynamic staleness allowance: the configured floor scaled by the ratio
    /// of observed to nominal cadence, rounded to nearest, clamped to
    /// `[base, base * MAX_CADENCE_SCALE]`. Slow clusters get proportionally
    /// more slots; healthy clusters get exactly the configured limit.
    pub fn effective_max_staleness_slots(&self, base: u64) -> u64 {
        let cadence = self.cadence_us();
        let rounded_ratio = (cadence + NOMINAL_US_PER_SLOT / 2) / NOMINAL_US_PER_SLOT;
        let scale = rounded_ratio.clamp(1, MAX_CADENCE_SCALE);
        base.saturating_mul(scale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::Slot;

    fn clock(slot: u64, ts: i64) -> ClockContext {
        ClockContext {
            slot: Slot(slot),
            epoch: 0,
            unix_timestamp: ts,
        }
    }

    #[test]
    fn unknown_cadence_returns_configured_floor() {
        let est = SlotCadenceEstimator::default();
        assert_eq!(est.effective_max_staleness_slots(2), 2);
        assert_eq!(est.cadence_us(), NOMINAL_US_PER_SLOT);
    }

    #[test]
    fn healthy_cadence_keeps_configured_floor() {
        let est = SlotCadenceEstimator::default();
        est.observe(&clock(100, 1_000));
        est.observe(&clock(102, 1_001));
        assert_eq!(est.cadence_us(), 500_000);
        assert_eq!(est.effective_max_staleness_slots(2), 2);
    }

    #[test]
    fn slow_cluster_loosens_up_to_the_cap() {
        let est = SlotCadenceEstimator::default();
        est.observe(&clock(100, 1_000));
        est.observe(&clock(101, 1_003));
        assert_eq!(est.cadence_us(), 3_000_000);
        assert_eq!(est.effective_max_staleness_slots(2), 8);
    }

    #[test]
    fn fast_cluster_never_tightens_below_the_floor() {
        let est = SlotCadenceEstimator::default();
        est.observe(&clock(1_000, 10_000));
        est.observe(&clock(1_010, 10_001));
        assert_eq!(est.cadence_us(), MIN_OBSERVED_US_PER_SLOT);
        assert_eq!(est.effective_max_staleness_slots(2), 2);
    }

    #[test]
    fn first_sample_is_seeded_then_ewma_smooths() {
        let est = SlotCadenceEstimator::default();
        est.observe(&clock(100, 1_000));
        est.observe(&clock(101, 1_003));
        assert_eq!(est.cadence_us(), 3_000_000);
        est.observe(&clock(102, 1_004));
        assert_eq!(est.cadence_us(), (3_000_000 * 7 + 1_000_000) / 8);
    }

    #[test]
    fn zero_slot_or_time_deltas_are_ignored() {
        let est = SlotCadenceEstimator::default();
        est.observe(&clock(100, 1_000));
        est.observe(&clock(100, 1_003));
        est.observe(&clock(101, 1_003));
        assert_eq!(est.cadence_us(), NOMINAL_US_PER_SLOT);
    }
}
