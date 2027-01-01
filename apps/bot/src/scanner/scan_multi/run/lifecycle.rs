//! Auditable per-candidate lifecycle for exact-quote evaluation.
//!
//! Every discovered candidate route occupies exactly one phase at any time.
//! Phases are either pending (`Discovered`, `Validated`, `Queued`,
//! `Deferred`) or terminal for the current revision (`ExactQuoted`,
//! `Rejected`, `Stale`, `QueueExpired`, `ProviderFailed`, `DecodeFailed`).
//! A route may leave a terminal phase only by being re-queued after a fresh
//! dependency update, which is an explicit transition — never a silent drop.
//! Occupancy invariants are checked by [`CandidateLifecycle::invariant_holds`]
//! and surfaced in the scanner heartbeat/final report so coverage loss is
//! visible instead of inferred.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum CandidatePhase {
    /// Route exists in the candidate set but no gate has passed yet.
    Discovered,
    /// Pre-quote gates passed (dead-pool and filter precheck); ready to queue.
    Validated,
    /// Accepted by the quote scheduler, awaiting dispatch to a worker.
    Queued,
    /// Immutable snapshot captured from the live WS store or coherent read.
    SnapshotCaptured,
    /// Immutable snapshot passed integrity/freshness/coherence certification.
    SnapshotCertified,
    /// Exact quote completed and accepted for the current revision.
    ExactQuoted,
    /// Accepted evaluation reached a non-quote rejection status.
    Rejected,
    /// Result or queued task was superseded by newer route state.
    Stale,
    /// Queued task exceeded its TTL before dispatch.
    QueueExpired,
    /// Quote failed inside a provider/adapter (rejected evaluation).
    ProviderFailed,
    /// Quote failed while decoding account state.
    DecodeFailed,
    /// Skipped by a gate with an explicit retry time (still pending).
    Deferred,
}

impl CandidatePhase {
    pub(super) fn is_terminal(self) -> bool {
        matches!(
            self,
            CandidatePhase::ExactQuoted
                | CandidatePhase::Rejected
                | CandidatePhase::Stale
                | CandidatePhase::QueueExpired
                | CandidatePhase::ProviderFailed
                | CandidatePhase::DecodeFailed
        )
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            CandidatePhase::Discovered => "discovered",
            CandidatePhase::Validated => "validated",
            CandidatePhase::Queued => "queued",
            CandidatePhase::SnapshotCaptured => "snapshot_captured",
            CandidatePhase::SnapshotCertified => "snapshot_certified",
            CandidatePhase::ExactQuoted => "exact_quoted",
            CandidatePhase::Rejected => "rejected",
            CandidatePhase::Stale => "stale",
            CandidatePhase::QueueExpired => "queue_expired",
            CandidatePhase::ProviderFailed => "provider_failed",
            CandidatePhase::DecodeFailed => "decode_failed",
            CandidatePhase::Deferred => "deferred",
        }
    }
}

const ALL_PHASES: [CandidatePhase; 12] = [
    CandidatePhase::Discovered,
    CandidatePhase::Validated,
    CandidatePhase::Queued,
    CandidatePhase::SnapshotCaptured,
    CandidatePhase::SnapshotCertified,
    CandidatePhase::ExactQuoted,
    CandidatePhase::Rejected,
    CandidatePhase::Stale,
    CandidatePhase::QueueExpired,
    CandidatePhase::ProviderFailed,
    CandidatePhase::DecodeFailed,
    CandidatePhase::Deferred,
];

/// Classify an accepted evaluation into its terminal lifecycle phase.
/// `quote_rejected` evaluations split into provider failures vs decode
/// failures; every other accepted status is a completed exact quote unless
/// it is an explicit rejection status.
pub(super) fn lifecycle_phase_for_evaluation(evaluation: &Value) -> CandidatePhase {
    let status = evaluation
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if status == "quote_rejected" {
        let code = evaluation
            .get("rejection_code")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let reason = evaluation
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let decode_markers = ["decode", "discriminator", "account layout", "deserial"];
        if decode_markers
            .iter()
            .any(|marker| code.contains(marker) || reason.to_ascii_lowercase().contains(marker))
        {
            return CandidatePhase::DecodeFailed;
        }
        return CandidatePhase::ProviderFailed;
    }
    if status.contains("reject") || status.contains("exhausted") {
        return CandidatePhase::Rejected;
    }
    CandidatePhase::ExactQuoted
}

#[derive(Debug, Default)]
pub(super) struct CandidateLifecycle {
    current: HashMap<usize, CandidatePhase>,
    /// Cumulative transitions into each phase (diagnostics, not occupancy).
    transitions: HashMap<CandidatePhase, u64>,
    discovered_total: u64,
}

impl CandidateLifecycle {
    pub(super) fn new() -> Self {
        Self::default()
    }

    fn transition(&mut self, route_index: usize, phase: CandidatePhase) {
        let previous = self.current.get(&route_index).copied();
        if previous == Some(phase) {
            return;
        }
        if previous.is_none() && phase == CandidatePhase::Discovered {
            self.discovered_total = self.discovered_total.saturating_add(1);
        }
        self.current.insert(route_index, phase);
        let counter = self.transitions.entry(phase).or_insert(0);
        *counter = counter.saturating_add(1);
    }

    pub(super) fn note_discovered(&mut self, route_index: usize) {
        self.transition(route_index, CandidatePhase::Discovered);
    }

    pub(super) fn note_validated(&mut self, route_index: usize) {
        self.transition(route_index, CandidatePhase::Validated);
    }

    pub(super) fn note_queued(&mut self, route_index: usize) {
        self.transition(route_index, CandidatePhase::Queued);
    }

    pub(super) fn note_snapshot_captured(&mut self, route_index: usize) {
        self.transition(route_index, CandidatePhase::SnapshotCaptured);
    }

    pub(super) fn note_snapshot_certified(&mut self, route_index: usize) {
        self.transition(route_index, CandidatePhase::SnapshotCertified);
    }

    pub(super) fn note_deferred(&mut self, route_index: usize) {
        self.transition(route_index, CandidatePhase::Deferred);
    }

    pub(super) fn note_phase(&mut self, route_index: usize, phase: CandidatePhase) {
        self.transition(route_index, phase);
    }

    #[cfg(test)]
    pub(super) fn phase_of(&self, route_index: usize) -> Option<CandidatePhase> {
        self.current.get(&route_index).copied()
    }

    /// Current occupancy per phase. Pending + terminal occupancy always sums
    /// to the number of tracked routes; a mismatch means a bug, not a metric.
    pub(super) fn occupancy(&self) -> HashMap<CandidatePhase, usize> {
        let mut occupancy = HashMap::new();
        for phase in self.current.values() {
            *occupancy.entry(*phase).or_insert(0usize) += 1;
        }
        occupancy
    }

    pub(super) fn invariant_holds(&self) -> bool {
        let occupancy = self.occupancy();
        let accounted: usize = occupancy.values().copied().sum();
        accounted == self.current.len() && self.current.len() as u64 <= self.discovered_total
    }

    #[cfg(test)]
    pub(super) fn tracked_routes(&self) -> usize {
        self.current.len()
    }

    pub(super) fn summary(&self) -> Value {
        let occupancy = self.occupancy();
        let mut fields = serde_json::Map::new();
        let mut pending = 0usize;
        let mut terminal = 0usize;
        for phase in ALL_PHASES {
            let count = occupancy.get(&phase).copied().unwrap_or(0);
            fields.insert(phase.as_str().to_string(), serde_json::json!(count));
            if phase.is_terminal() {
                terminal = terminal.saturating_add(count);
            } else {
                pending = pending.saturating_add(count);
            }
        }
        let mut cumulative = serde_json::Map::new();
        for phase in ALL_PHASES {
            cumulative.insert(
                phase.as_str().to_string(),
                serde_json::json!(self.transitions.get(&phase).copied().unwrap_or(0)),
            );
        }
        serde_json::json!({
            "occupancy": Value::Object(fields),
            "transitions_cumulative": Value::Object(cumulative),
            "pending": pending,
            "terminal": terminal,
            "tracked_routes": self.current.len(),
            "discovered_total": self.discovered_total,
            "invariant_holds": self.invariant_holds(),
        })
    }
}

/// In-memory pool retention universes (dynamic retention): pools that were
/// valid but dropped by vault/hygiene/selection stages stay auditable as
/// dormant with exact reasons instead of vanishing, and pools seen in
/// positive-net routes are remembered for prioritization/reporting.
/// Dormant pools re-enter through the existing rescan/rebuild path; a WS
/// state change on a monitored pool re-dirties its routes as before.
#[derive(Debug, Default)]
pub(super) struct PoolRetention {
    dormant: HashMap<Pubkey, (&'static str, &'static str)>,
    previously_profitable: HashSet<Pubkey>,
}

impl PoolRetention {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn seed_dormant(
        &mut self,
        entries: impl IntoIterator<Item = (Pubkey, &'static str, &'static str)>,
    ) {
        for (key, dex, reason) in entries {
            self.dormant.insert(key, (dex, reason));
        }
    }

    pub(super) fn note_dormant(&mut self, key: Pubkey, dex: &'static str, reason: &'static str) {
        self.dormant.insert(key, (dex, reason));
    }

    pub(super) fn note_previously_profitable_pools(
        &mut self,
        pools: impl IntoIterator<Item = Pubkey>,
    ) {
        self.previously_profitable.extend(pools);
    }

    #[cfg(test)]
    pub(super) fn dormant_count(&self) -> usize {
        self.dormant.len()
    }

    #[cfg(test)]
    pub(super) fn previously_profitable_count(&self) -> usize {
        self.previously_profitable.len()
    }

    pub(super) fn summary(
        &self,
        active_pool_count: usize,
        recently_updated_pool_count: usize,
        awaiting_validation_pool_count: usize,
    ) -> Value {
        let mut by_reason: HashMap<&'static str, usize> = HashMap::new();
        let mut by_dex: HashMap<&'static str, usize> = HashMap::new();
        for (dex, reason) in self.dormant.values() {
            *by_reason.entry(reason).or_default() += 1;
            *by_dex.entry(dex).or_default() += 1;
        }
        serde_json::json!({
            "active_pools": active_pool_count,
            "dormant_pools": self.dormant.len(),
            "dormant_by_reason": by_reason,
            "dormant_by_dex": by_dex,
            "recently_updated_pools": recently_updated_pool_count,
            "previously_profitable_pools": self.previously_profitable.len(),
            "awaiting_validation_pools": awaiting_validation_pool_count,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_route_occupies_exactly_one_phase() {
        let mut lifecycle = CandidateLifecycle::new();
        for route in 0..5 {
            lifecycle.note_discovered(route);
        }
        lifecycle.note_validated(0);
        lifecycle.note_queued(0);
        lifecycle.note_snapshot_captured(0);
        lifecycle.note_snapshot_certified(0);
        lifecycle.note_phase(0, CandidatePhase::ExactQuoted);
        lifecycle.note_deferred(1);
        lifecycle.note_validated(2);
        lifecycle.note_queued(2);
        lifecycle.note_phase(2, CandidatePhase::QueueExpired);
        assert!(lifecycle.invariant_holds());
        assert_eq!(lifecycle.tracked_routes(), 5);
        let summary = lifecycle.summary();
        assert_eq!(summary["pending"], 3);
        assert_eq!(summary["terminal"], 2);
        assert_eq!(summary["occupancy"]["exact_quoted"], 1);
        assert_eq!(summary["occupancy"]["queue_expired"], 1);
        assert_eq!(summary["occupancy"]["deferred"], 1);
    }

    #[test]
    fn invariant_rejects_a_route_transition_before_discovery() {
        let mut lifecycle = CandidateLifecycle::new();
        lifecycle.note_queued(99);

        assert!(!lifecycle.invariant_holds());
        assert_eq!(lifecycle.summary()["invariant_holds"], false);
    }

    #[test]
    fn repeated_same_phase_notes_do_not_inflate_transitions() {
        let mut lifecycle = CandidateLifecycle::new();
        lifecycle.note_discovered(0);
        lifecycle.note_queued(0);
        lifecycle.note_queued(0);
        lifecycle.note_queued(0);
        let summary = lifecycle.summary();
        assert_eq!(summary["transitions_cumulative"]["queued"], 1);
        assert_eq!(summary["occupancy"]["queued"], 1);
    }

    #[test]
    fn rediscovery_after_terminal_is_an_explicit_transition() {
        let mut lifecycle = CandidateLifecycle::new();
        lifecycle.note_discovered(7);
        lifecycle.note_queued(7);
        lifecycle.note_phase(7, CandidatePhase::Stale);
        lifecycle.note_queued(7);
        assert_eq!(lifecycle.phase_of(7), Some(CandidatePhase::Queued));
        let summary = lifecycle.summary();
        assert_eq!(summary["occupancy"]["stale"], 0);
        assert_eq!(summary["transitions_cumulative"]["stale"], 1);
        assert!(lifecycle.invariant_holds());
    }

    #[test]
    fn evaluation_classification_splits_decode_from_provider_failures() {
        assert_eq!(
            lifecycle_phase_for_evaluation(&serde_json::json!({
                "status": "quote_rejected", "rejection_code": "decode_failed"
            })),
            CandidatePhase::DecodeFailed
        );
        assert_eq!(
            lifecycle_phase_for_evaluation(&serde_json::json!({
                "status": "quote_rejected",
                "rejection_code": "insufficient_liquidity",
                "reason": "pool drained"
            })),
            CandidatePhase::ProviderFailed
        );
        assert_eq!(
            lifecycle_phase_for_evaluation(&serde_json::json!({
                "status": "no_positive_size_after_modeled_costs"
            })),
            CandidatePhase::ExactQuoted
        );
        assert_eq!(
            lifecycle_phase_for_evaluation(&serde_json::json!({
                "status": "quote_stale_retry_exhausted"
            })),
            CandidatePhase::Rejected
        );
    }

    #[test]
    fn pool_retention_tracks_dormant_reasons_and_profitable_pools() {
        let mut retention = PoolRetention::new();
        let (a, b, c) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        retention.seed_dormant([
            (a, "Meteora-DLMM", "vault_empty"),
            (b, "Raydium-CLMM", "hygiene_mint_rejected"),
        ]);
        retention.note_dormant(c, "DAMM-V2", "selection_cap");
        // Re-noting the same pool overwrites the reason, never double-counts.
        retention.note_dormant(a, "Meteora-DLMM", "vault_dust");
        retention.note_previously_profitable_pools([a, b]);
        assert_eq!(retention.dormant_count(), 3);
        assert_eq!(retention.previously_profitable_count(), 2);
        let summary = retention.summary(100, 7, 5);
        assert_eq!(summary["active_pools"], 100);
        assert_eq!(summary["dormant_pools"], 3);
        assert_eq!(summary["dormant_by_reason"]["vault_dust"], 1);
        assert_eq!(summary["dormant_by_reason"]["hygiene_mint_rejected"], 1);
        assert_eq!(summary["recently_updated_pools"], 7);
        assert_eq!(summary["previously_profitable_pools"], 2);
        assert_eq!(summary["awaiting_validation_pools"], 5);
    }
}

/// Phase-5 explicit harvest & execution outcome accounting.
/// Separates worker execution completions from harvest outcomes and checks
/// strict algebraic invariants (`harvested == stale_discarded + accepted`,
/// `accepted == snapshot_rejected + exact_quote_completed`,
/// `exact_quote_completed == gross_positive + gross_unprofitable`, and
/// `exact_quote_completed == fee_incomplete + net_positive + net_unprofitable`).
#[derive(Debug, Default)]
pub(super) struct HarvestLifecycleAccounting {
    pub harvested: u64,
    pub accepted: u64,
    pub snapshot_rejected: u64,
    pub exact_quote_completed: u64,
    pub gross_positive: u64,
    pub gross_unprofitable: u64,
    pub net_positive: u64,
    pub net_unprofitable: u64,
    pub fee_incomplete: u64,
    pub stale_discarded: u64,
    pub queue_expired: u64,
    pub duplicate_completion_detected: u64,
    pub invalid_transition_detected: u64,
    pub terminal_reasons: BTreeMap<String, u64>,
    pub stale_discard_reasons: BTreeMap<String, u64>,
    pub fee_incomplete_reasons: BTreeMap<String, u64>,
    active_dispatches: HashSet<(usize, u64)>,
    completed_dispatches: HashSet<(usize, u64)>,
}

impl HarvestLifecycleAccounting {
    pub(super) fn note_dispatched(&mut self, route_index: usize, revision: u64) {
        if !self.active_dispatches.insert((route_index, revision)) {
            self.invalid_transition_detected = self.invalid_transition_detected.saturating_add(1);
        }
    }

    pub(super) fn note_queue_expired(&mut self) {
        self.queue_expired = self.queue_expired.saturating_add(1);
    }

    #[allow(dead_code)]
    pub(super) fn note_harvested_stale(&mut self, route_index: usize, revision: u64) {
        self.note_harvested_stale_with_reason(route_index, revision, "revision_advanced");
    }

    pub(super) fn note_harvested_stale_with_reason(
        &mut self,
        route_index: usize,
        revision: u64,
        reason_code: &str,
    ) {
        self.harvested = self.harvested.saturating_add(1);
        self.stale_discarded = self.stale_discarded.saturating_add(1);
        if !self.active_dispatches.remove(&(route_index, revision)) {
            if self.completed_dispatches.contains(&(route_index, revision)) {
                self.duplicate_completion_detected =
                    self.duplicate_completion_detected.saturating_add(1);
            } else {
                self.invalid_transition_detected =
                    self.invalid_transition_detected.saturating_add(1);
            }
        }
        self.completed_dispatches.insert((route_index, revision));
        *self
            .terminal_reasons
            .entry("stale_discarded".to_string())
            .or_default() += 1;
        let bucket = if reason_code.is_empty() {
            "revision_advanced"
        } else {
            reason_code
        };
        *self
            .stale_discard_reasons
            .entry(bucket.to_string())
            .or_default() += 1;
    }

    pub(super) fn note_harvested_accepted(
        &mut self,
        route_index: usize,
        revision: u64,
        evaluation: &Value,
    ) {
        self.harvested = self.harvested.saturating_add(1);
        self.accepted = self.accepted.saturating_add(1);
        if !self.active_dispatches.remove(&(route_index, revision)) {
            if self.completed_dispatches.contains(&(route_index, revision)) {
                self.duplicate_completion_detected =
                    self.duplicate_completion_detected.saturating_add(1);
            } else {
                self.invalid_transition_detected =
                    self.invalid_transition_detected.saturating_add(1);
            }
        }
        self.completed_dispatches.insert((route_index, revision));

        let status = evaluation
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let gross_opt = evaluation
            .get("gross_profit_in_loan_mint_raw")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<i128>().ok());
        let net_opt = evaluation
            .get("net_profit_raw")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<i128>().ok());
        let costs_complete = evaluation
            .get("costs_complete")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if status == "quote_rejected" && gross_opt.is_none() {
            self.snapshot_rejected = self.snapshot_rejected.saturating_add(1);
            let label = evaluation
                .get("rejection_code")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("quote_rejected")
                .to_string();
            *self.terminal_reasons.entry(label).or_default() += 1;
            return;
        }

        self.exact_quote_completed = self.exact_quote_completed.saturating_add(1);
        let gross_val = gross_opt.unwrap_or(0);
        if gross_val > 0 {
            self.gross_positive = self.gross_positive.saturating_add(1);
        } else {
            self.gross_unprofitable = self.gross_unprofitable.saturating_add(1);
        }

        if !costs_complete {
            self.fee_incomplete = self.fee_incomplete.saturating_add(1);
            *self
                .terminal_reasons
                .entry("fee_incomplete".to_string())
                .or_default() += 1;
            if let Some(reasons) = evaluation
                .get("typed_costs_incomplete_reasons")
                .and_then(Value::as_array)
            {
                let mut recorded = false;
                for r in reasons.iter().filter_map(Value::as_str) {
                    if !r.is_empty() {
                        *self
                            .fee_incomplete_reasons
                            .entry(r.to_string())
                            .or_default() += 1;
                        recorded = true;
                    }
                }
                if !recorded {
                    *self
                        .fee_incomplete_reasons
                        .entry("unknown_fee_incomplete".to_string())
                        .or_default() += 1;
                }
            } else {
                *self
                    .fee_incomplete_reasons
                    .entry("unknown_fee_incomplete".to_string())
                    .or_default() += 1;
            }
        } else if net_opt.unwrap_or(0) > 0 {
            self.net_positive = self.net_positive.saturating_add(1);
            *self
                .terminal_reasons
                .entry("net_positive".to_string())
                .or_default() += 1;
        } else {
            self.net_unprofitable = self.net_unprofitable.saturating_add(1);
            *self
                .terminal_reasons
                .entry("net_unprofitable".to_string())
                .or_default() += 1;
        }
    }

    pub(super) fn invariant_holds(&self, lifecycle_valid: bool) -> bool {
        lifecycle_valid
            && self.harvested == self.stale_discarded.saturating_add(self.accepted)
            && self.accepted
                == self
                    .snapshot_rejected
                    .saturating_add(self.exact_quote_completed)
            && self.exact_quote_completed
                == self.gross_positive.saturating_add(self.gross_unprofitable)
            && self.exact_quote_completed
                == self
                    .fee_incomplete
                    .saturating_add(self.net_positive)
                    .saturating_add(self.net_unprofitable)
            && self.duplicate_completion_detected == 0
            && self.invalid_transition_detected == 0
    }

    pub(super) fn summary(
        &self,
        worker_started: u64,
        worker_completed: u64,
        cancelled: u64,
        lifecycle_valid: bool,
    ) -> Value {
        serde_json::json!({
            "worker_started": worker_started,
            "worker_completed": worker_completed,
            "harvested": self.harvested,
            "accepted": self.accepted,
            "snapshot_rejected": self.snapshot_rejected,
            "exact_quote_completed": self.exact_quote_completed,
            "gross_positive": self.gross_positive,
            "gross_unprofitable": self.gross_unprofitable,
            "net_positive": self.net_positive,
            "net_unprofitable": self.net_unprofitable,
            "fee_incomplete": self.fee_incomplete,
            "stale_discarded": self.stale_discarded,
            "cancelled": cancelled,
            "queue_expired": self.queue_expired,
            "duplicate_completion_detected": self.duplicate_completion_detected,
            "invalid_transition_detected": self.invalid_transition_detected,
            "accounting_invariant_holds": self.invariant_holds(lifecycle_valid),
            "terminal_reasons": self.terminal_reasons,
            "stale_discard_reasons": self.stale_discard_reasons,
            "fee_incomplete_reasons": self.fee_incomplete_reasons,
        })
    }
}

#[cfg(test)]
mod phase5_harvest_accounting_tests {
    use super::*;

    #[test]
    fn separates_worker_completion_from_harvest_and_checks_invariants() {
        let mut h = HarvestLifecycleAccounting::default();
        h.note_dispatched(0, 1);
        h.note_dispatched(1, 1);
        h.note_dispatched(2, 1);
        h.note_dispatched(3, 1);

        // Route 0 -> stale discard at harvest.
        h.note_harvested_stale(0, 1);
        // Route 1 -> snapshot rejected (MintUnsafe).
        h.note_harvested_accepted(
            1,
            1,
            &serde_json::json!({"status": "quote_rejected", "rejection_code": "unsupported_token_extension"}),
        );
        // Route 2 -> exact quote completed, gross > 0, costs_complete=false -> fee_incomplete.
        h.note_harvested_accepted(
            2,
            1,
            &serde_json::json!({"status": "positive_estimate_costs_incomplete", "gross_profit_in_loan_mint_raw": "5000", "costs_complete": false}),
        );
        // Route 3 -> exact quote completed, gross <= 0, costs_complete=true -> net_unprofitable.
        h.note_harvested_accepted(
            3,
            1,
            &serde_json::json!({"status": "no_positive_size_after_modeled_costs", "gross_profit_in_loan_mint_raw": "-1200", "net_profit_raw": "-30000", "costs_complete": true}),
        );

        let sum = h.summary(5, 5, 1, true);
        assert_eq!(sum["worker_started"], 5);
        assert_eq!(sum["worker_completed"], 5);
        assert_eq!(sum["harvested"], 4);
        assert_eq!(sum["stale_discarded"], 1);
        assert_eq!(sum["snapshot_rejected"], 1);
        assert_eq!(sum["exact_quote_completed"], 2);
        assert_eq!(sum["gross_positive"], 1);
        assert_eq!(sum["gross_unprofitable"], 1);
        assert_eq!(sum["fee_incomplete"], 1);
        assert_eq!(sum["net_positive"], 0);
        assert_eq!(sum["net_unprofitable"], 1);
        assert_eq!(sum["cancelled"], 1);
        assert_eq!(sum["accounting_invariant_holds"], true);
    }

    #[test]
    fn duplicate_completion_or_invalid_transition_trips_invariant() {
        let mut h = HarvestLifecycleAccounting::default();
        h.note_dispatched(0, 1);
        h.note_harvested_stale(0, 1);
        // Second completion for (0, 1) -> duplicate detected!
        h.note_harvested_stale(0, 1);
        assert_eq!(h.duplicate_completion_detected, 1);
        assert!(!h.invariant_holds(true));

        let mut h2 = HarvestLifecycleAccounting::default();
        // Harvest without dispatch -> invalid transition detected!
        h2.note_harvested_stale(9, 1);
        assert_eq!(h2.invalid_transition_detected, 1);
        assert!(!h2.invariant_holds(true));
    }

    #[test]
    fn phase15_harvest_accounting_tracks_stale_and_fee_incomplete_reasons() {
        let mut h = HarvestLifecycleAccounting::default();
        h.note_dispatched(0, 1);
        h.note_harvested_stale_with_reason(0, 1, "snapshot_missing_account");
        h.note_dispatched(1, 1);
        h.note_harvested_accepted(
            1,
            1,
            &serde_json::json!({
                "status": "quoted",
                "gross_profit_in_loan_mint_raw": "-221",
                "costs_complete": false,
                "typed_costs_incomplete_reasons": ["priority_fee_cache_miss"]
            }),
        );
        assert!(h.invariant_holds(true));
        let sum = h.summary(2, 2, 0, true);
        assert_eq!(sum["stale_discard_reasons"]["snapshot_missing_account"], 1);
        assert_eq!(sum["fee_incomplete_reasons"]["priority_fee_cache_miss"], 1);
    }
}
