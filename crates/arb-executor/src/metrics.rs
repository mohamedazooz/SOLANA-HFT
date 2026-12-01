//! Process metrics with a Prometheus text exposition.
//!
//! Counters and gauges are plain atomics: updating them is wait-free and safe
//! from the engine thread. The HTTP endpoint lives in the binary crate, which
//! owns I/O (AGENTS.md #4).

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// Counters and gauges exported by the bot.
#[derive(Debug, Default)]
pub struct Metrics {
    pub cycles: AtomicU64,
    pub opportunities: AtomicU64,
    pub plans_rejected: AtomicU64,
    pub simulations_ok: AtomicU64,
    pub simulations_failed: AtomicU64,
    pub risk_rejections: AtomicU64,
    pub submissions: AtomicU64,
    pub bundles: AtomicU64,
    pub landed: AtomicU64,
    pub failed: AtomicU64,
    pub state_uncertain: AtomicU64,
    pub reconcile_mismatches: AtomicU64,
    pub priority_fee_lamports: AtomicU64,
    pub net_profit_raw: AtomicI64,
}

impl Metrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn inc(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add(counter: &AtomicU64, delta: u64) {
        counter.fetch_add(delta, Ordering::Relaxed);
    }

    pub fn set(gauge: &AtomicU64, value: u64) {
        gauge.store(value, Ordering::Relaxed);
    }

    pub fn set_i64(gauge: &AtomicI64, value: i64) {
        gauge.store(value, Ordering::Relaxed);
    }

    /// Prometheus text exposition (version 0.0.4).
    pub fn render_prometheus(&self) -> String {
        let mut out = String::with_capacity(2048);
        let counters: [(&str, &AtomicU64, &str); 12] = [
            ("hft_cycles_total", &self.cycles, "Engine cycles started"),
            (
                "hft_opportunities_total",
                &self.opportunities,
                "Profitable plans found",
            ),
            (
                "hft_plans_rejected_total",
                &self.plans_rejected,
                "Plans rejected by risk or execution",
            ),
            (
                "hft_simulations_ok_total",
                &self.simulations_ok,
                "Successful simulations",
            ),
            (
                "hft_simulations_failed_total",
                &self.simulations_failed,
                "Failed simulations",
            ),
            (
                "hft_risk_rejections_total",
                &self.risk_rejections,
                "Typed risk rejections",
            ),
            (
                "hft_submissions_total",
                &self.submissions,
                "Direct RPC submissions",
            ),
            ("hft_bundles_total", &self.bundles, "Jito bundle dispatches"),
            ("hft_landed_total", &self.landed, "Confirmed landings"),
            (
                "hft_failed_total",
                &self.failed,
                "Failed or expired submissions",
            ),
            (
                "hft_state_uncertain_total",
                &self.state_uncertain,
                "State uncertainty events",
            ),
            (
                "hft_reconcile_mismatches_total",
                &self.reconcile_mismatches,
                "Finalized reconciliation divergences",
            ),
        ];
        for (name, value, help) in counters {
            out.push_str(&format!(
                "# HELP {name} {help}\n# TYPE {name} counter\n{name} {}\n",
                value.load(Ordering::Relaxed)
            ));
        }

        out.push_str(&format!(
            "# HELP hft_priority_fee_lamports Last total priority fee paid\n\
             # TYPE hft_priority_fee_lamports gauge\n\
             hft_priority_fee_lamports {}\n",
            self.priority_fee_lamports.load(Ordering::Relaxed)
        ));
        out.push_str(&format!(
            "# HELP hft_net_profit_raw Last evaluated net profit in loan-mint raw units\n\
             # TYPE hft_net_profit_raw gauge\n\
             hft_net_profit_raw {}\n",
            self.net_profit_raw.load(Ordering::Relaxed)
        ));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_render_prometheus_names_and_values() {
        let metrics = Metrics::new();
        Metrics::inc(&metrics.cycles);
        Metrics::inc(&metrics.cycles);
        Metrics::inc(&metrics.landed);
        Metrics::set(&metrics.priority_fee_lamports, 12_345);
        Metrics::set_i64(&metrics.net_profit_raw, -7);

        let text = metrics.render_prometheus();
        assert!(text.contains("hft_cycles_total 2"));
        assert!(text.contains("hft_landed_total 1"));
        assert!(text.contains("hft_priority_fee_lamports 12345"));
        assert!(text.contains("hft_net_profit_raw -7"));
        assert!(text.contains("# TYPE hft_cycles_total counter"));
    }
}
