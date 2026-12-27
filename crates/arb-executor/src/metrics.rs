//! Process metrics with a Prometheus text exposition.
//!
//! Counters and gauges are plain atomics. Fixed-bucket latency histograms use
//! nanoseconds internally and export cumulative Prometheus buckets. Labels are
//! deliberately omitted here: pool IDs, signatures and candidate IDs belong in
//! structured logs/traces, never in high-cardinality metric labels.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

/// Upper bounds in nanoseconds: 10us through 5s.
const LATENCY_BUCKETS_NS: [u64; 18] = [
    10_000,
    25_000,
    50_000,
    100_000,
    250_000,
    500_000,
    1_000_000,
    2_500_000,
    5_000_000,
    10_000_000,
    25_000_000,
    50_000_000,
    100_000_000,
    250_000_000,
    500_000_000,
    1_000_000_000,
    2_500_000_000,
    5_000_000_000,
];

/// Fixed-bucket histogram suitable for low-overhead hot-path instrumentation.
#[derive(Debug)]
pub struct LatencyHistogram {
    buckets: [AtomicU64; LATENCY_BUCKETS_NS.len() + 1],
    count: AtomicU64,
    sum_ns: AtomicU64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            count: AtomicU64::new(0),
            sum_ns: AtomicU64::new(0),
        }
    }
}

impl LatencyHistogram {
    /// Records one duration observation in this histogram.
    pub fn observe(&self, duration: Duration) {
        let nanos = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        let index = LATENCY_BUCKETS_NS
            .iter()
            .position(|upper| nanos <= *upper)
            .unwrap_or(LATENCY_BUCKETS_NS.len());
        self.buckets[index].fetch_add(1, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_ns.fetch_add(nanos, Ordering::Relaxed);
    }

    fn render(&self, out: &mut String, name: &str, help: &str) {
        out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} histogram\n"));
        let mut cumulative = 0u64;
        for (index, upper) in LATENCY_BUCKETS_NS.iter().enumerate() {
            cumulative = cumulative.saturating_add(self.buckets[index].load(Ordering::Relaxed));
            out.push_str(&format!(
                "{name}_bucket{{le=\"{}\"}} {cumulative}\n",
                format_seconds(*upper)
            ));
        }
        cumulative = cumulative
            .saturating_add(self.buckets[LATENCY_BUCKETS_NS.len()].load(Ordering::Relaxed));
        out.push_str(&format!("{name}_bucket{{le=\"+Inf\"}} {cumulative}\n"));
        out.push_str(&format!(
            "{name}_sum {}\n{name}_count {}\n",
            format_seconds(self.sum_ns.load(Ordering::Relaxed)),
            self.count.load(Ordering::Relaxed)
        ));
    }
}

fn format_seconds(nanos: u64) -> String {
    format!("{}.{:09}", nanos / 1_000_000_000, nanos % 1_000_000_000)
}

/// Counters and gauges exported by the bot.
#[derive(Debug, Default)]
pub struct Metrics {
    /// Engine cycles started.
    pub cycles: AtomicU64,
    /// Profitable plans found.
    pub opportunities: AtomicU64,
    /// Plans rejected by risk or execution.
    pub plans_rejected: AtomicU64,
    /// Successful simulations.
    pub simulations_ok: AtomicU64,
    /// Failed simulations.
    pub simulations_failed: AtomicU64,
    /// Typed risk-gate rejections.
    pub risk_rejections: AtomicU64,
    /// Direct RPC submissions.
    pub submissions: AtomicU64,
    /// Jito bundle dispatches.
    pub bundles: AtomicU64,
    /// Confirmed landings.
    pub landed: AtomicU64,
    /// Failed or expired submissions.
    pub failed: AtomicU64,
    /// State-uncertainty events.
    pub state_uncertain: AtomicU64,
    /// Finalized reconciliation divergences.
    pub reconcile_mismatches: AtomicU64,
    /// DEX program-log notifications received.
    pub program_log_events: AtomicU64,
    /// Snapshot incoherent HTTP refreshes.
    pub incoherent_refreshes_total: AtomicU64,
    /// Internal HTTP rebuilds triggered by backpressure or uncertainty.
    pub backpressure_rebuilds_total: AtomicU64,
    /// RPC or feed provider failover events.
    pub provider_failovers_total: AtomicU64,
    /// Reconciled expected-vs-actual deviation observations.
    pub deviation_count: AtomicU64,
    /// Most recent total priority fee paid, in lamports.
    pub priority_fee_lamports: AtomicU64,
    /// Observed slot-cadence EWMA, in microseconds.
    pub slot_cadence_us: AtomicU64,
    /// Most recently evaluated net profit, in loan-mint raw units.
    pub net_profit_raw: AtomicI64,
    /// Most recent reconciled actual-minus-expected net deviation, in lamports.
    pub deviation_last_lamports: AtomicI64,
    /// Cumulative reconciled actual-minus-expected net deviation, in lamports.
    pub deviation_cumulative_lamports: AtomicI64,
    /// Most recent reconciled fee-component actual-minus-predicted deviation, in lamports.
    pub deviation_fee_lamports: AtomicI64,
    /// Cumulative reconciled fee-component actual-minus-predicted deviation, in lamports.
    pub deviation_fee_cumulative_lamports: AtomicI64,
    /// Most recent reconciled tip-component actual-minus-predicted deviation, in lamports.
    pub deviation_tip_lamports: AtomicI64,
    /// Cumulative reconciled tip-component actual-minus-predicted deviation, in lamports.
    pub deviation_tip_cumulative_lamports: AtomicI64,
    /// Most recent reconciled rent-component actual-minus-predicted deviation, in lamports.
    pub deviation_rent_lamports: AtomicI64,
    /// Cumulative reconciled rent-component actual-minus-predicted deviation, in lamports.
    pub deviation_rent_cumulative_lamports: AtomicI64,

    /// Clock and bootstrap RPC duration histogram.
    pub rpc_bootstrap_latency: LatencyHistogram,
    /// Blockhash and block-height fetch duration histogram.
    pub blockhash_latency: LatencyHistogram,
    /// Per-loop account-discovery duration histogram.
    pub discovery_latency: LatencyHistogram,
    /// Newly discovered account-fetch duration histogram.
    pub account_fetch_latency: LatencyHistogram,
    /// Transaction account-derivation duration histogram.
    pub account_derivation_latency: LatencyHistogram,
    /// Quote, sizing, risk, transaction-preparation, and execution duration histogram.
    pub evaluation_execution_latency: LatencyHistogram,
    /// Finalized reconciliation duration histogram.
    pub reconciliation_latency: LatencyHistogram,
    /// Ingestion normalization and store-application duration histogram.
    pub ingest_normalize_latency: LatencyHistogram,
    /// WebSocket batch receive-to-process latency histogram.
    pub ws_receive_latency: LatencyHistogram,
    /// Account-update normalization duration histogram.
    pub account_decode_latency: LatencyHistogram,
    /// Account-store apply duration histogram.
    pub state_update_latency: LatencyHistogram,
    /// Snapshot-bundle publish duration histogram.
    pub snapshot_publish_latency: LatencyHistogram,
    /// Exact-quote evaluation duration histogram.
    pub quote_latency: LatencyHistogram,
    /// Net-profit calculation duration histogram.
    pub profit_calculation_latency: LatencyHistogram,
    /// Risk-gate admission duration histogram.
    pub risk_check_latency: LatencyHistogram,
    /// Quote and sizing evaluation duration histogram.
    pub quote_size_latency: LatencyHistogram,
    /// Transaction composition and simulation duration histogram.
    pub compose_simulate_latency: LatencyHistogram,
    /// Signing and dispatch duration histogram.
    pub sign_send_latency: LatencyHistogram,
}

impl Metrics {
    /// Creates a metrics set with every counter, gauge, and histogram at zero.
    pub fn new() -> Self {
        Self::default()
    }

    /// Increments `counter` by one.
    pub fn inc(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Adds `delta` to `counter`.
    pub fn add(counter: &AtomicU64, delta: u64) {
        counter.fetch_add(delta, Ordering::Relaxed);
    }

    /// Stores `value` in the `AtomicU64` gauge.
    pub fn set(gauge: &AtomicU64, value: u64) {
        gauge.store(value, Ordering::Relaxed);
    }

    /// Stores `value` in the `AtomicI64` gauge.
    pub fn set_i64(gauge: &AtomicI64, value: i64) {
        gauge.store(value, Ordering::Relaxed);
    }

    /// Records `duration` in `histogram`.
    pub fn observe(histogram: &LatencyHistogram, duration: Duration) {
        histogram.observe(duration);
    }

    /// Prometheus text exposition (version 0.0.4).
    pub fn render_prometheus(&self) -> String {
        let mut out = String::with_capacity(8192);
        let counters: [(&str, &AtomicU64, &str); 17] = [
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
            (
                "hft_program_log_events_total",
                &self.program_log_events,
                "DEX program log notifications received",
            ),
            (
                "hft_incoherent_refreshes_total",
                &self.incoherent_refreshes_total,
                "Snapshot incoherent HTTP refreshes",
            ),
            (
                "hft_backpressure_rebuilds_total",
                &self.backpressure_rebuilds_total,
                "Internal HTTP rebuilds triggered from backpressure or uncertainty",
            ),
            (
                "hft_provider_failovers_total",
                &self.provider_failovers_total,
                "RPC or feed provider failover events",
            ),
            (
                "hft_deviation_count_total",
                &self.deviation_count,
                "Reconciled expected-vs-actual deviation observations",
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
            "# HELP hft_slot_cadence_us Observed slot cadence EWMA in microseconds\n\
             # TYPE hft_slot_cadence_us gauge\n\
             hft_slot_cadence_us {}\n",
            self.slot_cadence_us.load(Ordering::Relaxed)
        ));
        out.push_str(&format!(
            "# HELP hft_net_profit_raw Last evaluated net profit in loan-mint raw units\n\
             # TYPE hft_net_profit_raw gauge\n\
             hft_net_profit_raw {}\n",
            self.net_profit_raw.load(Ordering::Relaxed)
        ));
        out.push_str(&format!(
            "# HELP hft_deviation_last_lamports Last reconciled actual_net - expected_net in lamports\n\
             # TYPE hft_deviation_last_lamports gauge\n\
             hft_deviation_last_lamports {}\n",
            self.deviation_last_lamports.load(Ordering::Relaxed)
        ));
        out.push_str(&format!(
            "# HELP hft_deviation_cumulative_lamports Cumulative actual_net - expected_net in lamports\n\
             # TYPE hft_deviation_cumulative_lamports gauge\n\
             hft_deviation_cumulative_lamports {}\n",
            self.deviation_cumulative_lamports.load(Ordering::Relaxed)
        ));
        for (name, value, help) in [
            (
                "hft_deviation_fee_lamports",
                &self.deviation_fee_lamports,
                "Last reconciled fee component actual - predicted in lamports",
            ),
            (
                "hft_deviation_fee_cumulative_lamports",
                &self.deviation_fee_cumulative_lamports,
                "Cumulative fee component actual - predicted in lamports",
            ),
            (
                "hft_deviation_tip_lamports",
                &self.deviation_tip_lamports,
                "Last reconciled tip component actual - predicted in lamports",
            ),
            (
                "hft_deviation_tip_cumulative_lamports",
                &self.deviation_tip_cumulative_lamports,
                "Cumulative tip component actual - predicted in lamports",
            ),
            (
                "hft_deviation_rent_lamports",
                &self.deviation_rent_lamports,
                "Last reconciled rent component actual - predicted in lamports",
            ),
            (
                "hft_deviation_rent_cumulative_lamports",
                &self.deviation_rent_cumulative_lamports,
                "Cumulative rent component actual - predicted in lamports",
            ),
        ] {
            out.push_str(&format!(
                "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {}\n",
                value.load(Ordering::Relaxed)
            ));
        }

        self.rpc_bootstrap_latency.render(
            &mut out,
            "hft_rpc_bootstrap_duration_seconds",
            "Clock and bootstrap RPC duration in seconds",
        );
        self.blockhash_latency.render(
            &mut out,
            "hft_blockhash_duration_seconds",
            "Blockhash and block height fetch duration in seconds",
        );
        self.discovery_latency.render(
            &mut out,
            "hft_discovery_duration_seconds",
            "Per-loop account discovery duration in seconds",
        );
        self.account_fetch_latency.render(
            &mut out,
            "hft_account_fetch_duration_seconds",
            "Newly discovered account fetch duration in seconds",
        );
        self.account_derivation_latency.render(
            &mut out,
            "hft_account_derivation_duration_seconds",
            "Transaction account derivation duration in seconds",
        );
        self.evaluation_execution_latency.render(
            &mut out,
            "hft_evaluation_execution_duration_seconds",
            "Quote, sizing, risk, transaction preparation and execution duration in seconds",
        );
        self.reconciliation_latency.render(
            &mut out,
            "hft_reconciliation_duration_seconds",
            "Finalized reconciliation duration in seconds",
        );
        self.ingest_normalize_latency.render(
            &mut out,
            "hft_ingest_normalize_duration_seconds",
            "Ingestion normalization and store application duration in seconds",
        );
        self.ws_receive_latency.render(
            &mut out,
            "hft_ws_receive_duration_seconds",
            "WebSocket batch receive-to-process latency in seconds",
        );
        self.account_decode_latency.render(
            &mut out,
            "hft_account_decode_duration_seconds",
            "Account update normalization duration in seconds",
        );
        self.state_update_latency.render(
            &mut out,
            "hft_state_update_duration_seconds",
            "Account store apply duration in seconds",
        );
        self.snapshot_publish_latency.render(
            &mut out,
            "hft_snapshot_publish_duration_seconds",
            "Snapshot bundle publish duration in seconds",
        );
        self.quote_latency.render(
            &mut out,
            "hft_quote_duration_seconds",
            "Exact quote evaluation duration in seconds",
        );
        self.profit_calculation_latency.render(
            &mut out,
            "hft_profit_calculation_duration_seconds",
            "Net profit calculation duration in seconds",
        );
        self.risk_check_latency.render(
            &mut out,
            "hft_risk_check_duration_seconds",
            "Risk gate admission duration in seconds",
        );
        self.quote_size_latency.render(
            &mut out,
            "hft_quote_size_duration_seconds",
            "Quote and sizing evaluation duration in seconds",
        );
        self.compose_simulate_latency.render(
            &mut out,
            "hft_compose_simulate_duration_seconds",
            "Transaction composition and simulation duration in seconds",
        );
        self.sign_send_latency.render(
            &mut out,
            "hft_sign_send_duration_seconds",
            "Signing and dispatch duration in seconds",
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn counters_and_gauges_render_prometheus_names_and_values() {
        let metrics = Metrics::new();
        Metrics::inc(&metrics.cycles);
        Metrics::inc(&metrics.cycles);
        Metrics::inc(&metrics.landed);
        Metrics::set(&metrics.priority_fee_lamports, 12_345);
        Metrics::set_i64(&metrics.net_profit_raw, -7);

        Metrics::inc(&metrics.program_log_events);

        let text = metrics.render_prometheus();
        assert!(text.contains("hft_cycles_total 2"));
        assert!(text.contains("hft_program_log_events_total 1"));
        assert!(text.contains("hft_landed_total 1"));
        assert!(text.contains("hft_priority_fee_lamports 12345"));
        assert!(text.contains("hft_net_profit_raw -7"));
        assert!(text.contains("# TYPE hft_cycles_total counter"));
    }

    #[test]
    fn latency_histogram_exports_cumulative_buckets_count_and_sum() {
        let histogram = LatencyHistogram::default();
        histogram.observe(Duration::from_micros(5));
        histogram.observe(Duration::from_micros(20));
        histogram.observe(Duration::from_millis(7));

        let metrics = Metrics {
            discovery_latency: histogram,
            ..Metrics::default()
        };
        let text = metrics.render_prometheus();
        assert!(text.contains("hft_discovery_duration_seconds_bucket{le=\"0.000010000\"} 1"));
        assert!(text.contains("hft_discovery_duration_seconds_bucket{le=\"0.000025000\"} 2"));
        assert!(text.contains("hft_discovery_duration_seconds_bucket{le=\"+Inf\"} 3"));
        assert!(text.contains("hft_discovery_duration_seconds_count 3"));
        assert!(text.contains("hft_discovery_duration_seconds_sum 0.007025000"));
    }
}
