//! Lock-free observability: one `AtomicU64` counter per [`RejectReason`]
//! plus pass counters. Recording is a single relaxed fetch-add; safe to
//! call from the hot path (no allocation, no locking).

use crate::types::RejectReason;
use std::sync::atomic::{AtomicU64, Ordering};

/// Counters for gate evaluations.
#[derive(Debug, Default)]
pub struct FilterMetrics {
    /// Static-gate passes.
    pub static_pass: AtomicU64,
    /// Hot-gate passes.
    pub hot_pass: AtomicU64,
    /// Bridge freshness-precheck passes.
    pub precheck_pass: AtomicU64,
    /// Spot evaluations performed (diagnostic denominator).
    pub spot_evaluations: AtomicU64,
    sample_counter: AtomicU64,
    rejected: [AtomicU64; RejectReason::ALL.len()],
}

impl FilterMetrics {
    /// Create zeroed metrics.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one rejection.
    pub fn record_reject(&self, reason: RejectReason) {
        self.rejected[reason.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// Record a static-gate pass.
    pub fn record_static_pass(&self) {
        self.static_pass.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a bridge precheck pass.
    pub fn record_precheck_pass(&self) {
        self.precheck_pass.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a hot-gate pass.
    pub fn record_hot_pass(&self) {
        self.hot_pass.fetch_add(1, Ordering::Relaxed);
    }

    /// Sampled-log gate: `true` roughly once per 1024 calls (atomic counter).
    pub fn should_sample_log(&self) -> bool {
        self.sample_counter
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(1024)
    }

    /// Current count for one reason.
    pub fn count(&self, reason: RejectReason) -> u64 {
        self.rejected[reason.index()].load(Ordering::Relaxed)
    }

    /// Total rejections across all reasons.
    pub fn total_rejected(&self) -> u64 {
        self.rejected
            .iter()
            .map(|c| c.load(Ordering::Relaxed))
            .fold(0u64, |a, b| a.saturating_add(b))
    }

    /// Snapshot of all counters as `(reason, count)` in `ALL` order.
    pub fn snapshot(&self) -> [(RejectReason, u64); RejectReason::ALL.len()] {
        let mut out = [(RejectReason::PoolNotActive, 0u64); RejectReason::ALL.len()];
        for (i, reason) in RejectReason::ALL.iter().enumerate() {
            out[i] = (*reason, self.count(*reason));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_increment_per_reason() {
        let m = FilterMetrics::new();
        m.record_reject(RejectReason::WsStale);
        m.record_reject(RejectReason::WsStale);
        m.record_reject(RejectReason::TxV1BytesExceeded);
        m.record_static_pass();
        assert_eq!(m.count(RejectReason::WsStale), 2);
        assert_eq!(m.count(RejectReason::TxV1BytesExceeded), 1);
        assert_eq!(m.total_rejected(), 3);
        assert_eq!(m.static_pass.load(Ordering::Relaxed), 1);
        assert_eq!(RejectReason::ALL.len(), 27);
        for r in RejectReason::ALL {
            assert_eq!(
                RejectReason::ALL[r.index()],
                r,
                "index must round-trip for {r:?}"
            );
        }
    }
}
