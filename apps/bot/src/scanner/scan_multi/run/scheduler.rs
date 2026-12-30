//! Bounded priority scheduler between dirty-route selection and the quote
//! worker pool.
//!
//! Responsibilities the plain FIFO crossbeam queue could not provide:
//! - **Priority dispatch**: lower tier first; within a tier, higher
//!   executable-liquidity rank first; FIFO inside a tier/rank bucket. Tiers
//!   age (a waiting task's effective tier improves over time) so low tiers
//!   cannot starve under sustained WS-triggered load.
//! - **Fairness across DEX platforms**: dispatch picks across per-family
//!   queues by (effective tier, family in-flight, family served), and each
//!   family has a concurrency cap so one venue cannot monopolize workers.
//! - **Route-level deduplication / latest-state coalescing**: at most one
//!   pending task per route; a newer enqueue replaces the pending payload
//!   and the stale heap entry is discarded lazily at dispatch.
//! - **Stale-task expiration & cancellation**: tasks whose TTL elapsed or
//!   whose route revision moved on are rejected at dispatch — before any
//!   RPC quote cost is spent — and reported to the caller for re-dirtying.
//! - **Adaptive concurrency**: an AIMD in-flight window grows under fast
//!   completions and shrinks when execution latency degrades (provider
//!   distress), bounded by [worker count, queue capacity].
//! - **Separate wait accounting**: scheduler-wait (enqueue→dispatch),
//!   channel queue-wait (dispatch→worker start, measured in the worker) and
//!   execution time are sampled and reported independently.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::time::{Duration, Instant};

use super::super::*;
use super::quote_workers::QuoteTask;

/// Priority tiers (lower dispatches first). Callers map route state to a
/// tier; the scheduler only orders by it.
pub(super) const TIER_NEAR_PROFIT_REFRESH: u8 = 0;
pub(super) const TIER_WS_TRIGGERED: u8 = 1;
pub(super) const TIER_ROUTE_REFRESH: u8 = 2;
pub(super) const TIER_FIRST_QUOTE: u8 = 3;

/// Seconds of waiting that improve a task's effective tier by one level.
const AGING_INTERVAL_SECS: u64 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct DexFamily {
    pub(super) first: &'static str,
    pub(super) second: &'static str,
}

impl DexFamily {
    pub(super) fn of(candidate: &Candidate) -> Self {
        let first = candidate
            .route_dexes
            .first()
            .copied()
            .unwrap_or(candidate.pool_a_dex);
        let second = candidate
            .route_dexes
            .last()
            .copied()
            .unwrap_or(candidate.pool_b_dex);
        Self { first, second }
    }
}

/// Liquidity rank bucket: 0 for unknown rank, else bit-length of the
/// bottleneck rank. Buckets keep ordering coarse and stable for u128 ranks.
pub(super) fn rank_bucket(rank: u128) -> u32 {
    if rank == 0 {
        0
    } else {
        128 - rank.leading_zeros()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EnqueueOutcome {
    Queued,
    /// An older pending task for the same route was replaced.
    Coalesced,
    /// Bounded capacity reached; caller keeps the route pending/deferred.
    Full,
}

pub(super) enum PopOutcome {
    Empty,
    Dispatched(Box<SchedulerDispatch>),
    /// TTL elapsed before dispatch; caller transitions + re-dirties.
    Expired {
        route_index: usize,
    },
    /// Route revision moved on (or route already in-flight at dispatch).
    Obsolete {
        route_index: usize,
    },
}

pub(super) struct SchedulerDispatch {
    pub(super) task: QuoteTask,
    pub(super) family: DexFamily,
    tier: u8,
    rank_bucket: u32,
    enqueued_at: Instant,
    latest_update_slot: u64,
    seq: u64,
}

impl SchedulerDispatch {
    #[cfg(test)]
    pub(super) fn latest_update_slot(&self) -> u64 {
        self.latest_update_slot
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct HeapEntry {
    tier: u8,
    rank_bucket: u32,
    seq: u64,
    generation: u64,
    route_index: usize,
}

// Natural order = dispatch preference order (tier asc, rank desc, seq asc).
// The heap stores Reverse<HeapEntry> so pop yields the most preferred entry.
impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.tier
            .cmp(&other.tier)
            .then_with(|| other.rank_bucket.cmp(&self.rank_bucket))
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

struct PendingTask {
    task: QuoteTask,
    tier: u8,
    rank_bucket: u32,
    seq: u64,
    generation: u64,
    enqueued_at: Instant,
    latest_update_slot: u64,
}

#[derive(Default)]
struct FamilyState {
    heap: BinaryHeap<Reverse<HeapEntry>>,
    in_flight: usize,
    served: u64,
    first_seen_order: usize,
    /// Genuine exact-quote execution samples (microseconds) for this family.
    execution_samples_us: Vec<u64>,
    /// Fast-reject completions (worker never reached an RPC snapshot fetch,
    /// e.g. WS-uncertain) sampled separately so they cannot bimodalize the
    /// genuine percentiles or drive AIMD.
    fast_reject_samples_us: Vec<u64>,
    fast_reject_total: u64,
}

const SAMPLE_CAP: usize = 4_096;

/// Cross-family dispatch score: (effective tier, family in-flight, family
/// served, family first-seen order), all ascending.
type DispatchScore = (u8, usize, u64, usize);

fn push_sample(samples: &mut Vec<u64>, value: u64) {
    if samples.len() >= SAMPLE_CAP {
        samples.drain(..SAMPLE_CAP / 2);
    }
    samples.push(value);
}

pub(super) struct QuoteScheduler {
    capacity: usize,
    ttl: Duration,
    per_family_cap: usize,
    min_window: usize,
    max_window: usize,
    window: usize,
    /// Consecutive fast completions toward the next AIMD increase.
    fast_streak: usize,
    pending: HashMap<usize, PendingTask>,
    generations: HashMap<usize, u64>,
    families: HashMap<DexFamily, FamilyState>,
    next_seq: u64,
    next_family_order: usize,
    in_flight_total: usize,
    // Diagnostics (cumulative, surfaced in heartbeat/final report).
    coalesced_total: u64,
    full_total: u64,
    expired_total: u64,
    obsolete_total: u64,
    stale_heap_entries_discarded: u64,
    dispatched_total: u64,
    // Latency samples (microseconds), drained-half ring at SAMPLE_CAP.
    scheduler_wait_samples_us: Vec<u64>,
    /// Genuine exact-quote executions only (fast-rejects excluded).
    execution_samples_us: Vec<u64>,
    /// Fast-reject executions (no RPC snapshot fetch was attempted).
    fast_reject_samples_us: Vec<u64>,
    fast_reject_total: u64,
}

impl QuoteScheduler {
    pub(super) fn new(
        capacity: usize,
        ttl: Duration,
        per_family_cap: usize,
        worker_count: usize,
    ) -> Self {
        let capacity = capacity.clamp(8, 4_096);
        let min_window = worker_count.clamp(1, 64);
        let max_window = capacity.max(min_window);
        Self {
            capacity,
            ttl,
            per_family_cap: per_family_cap.clamp(1, 64),
            min_window,
            max_window,
            window: min_window.saturating_mul(2).clamp(min_window, max_window),
            fast_streak: 0,
            pending: HashMap::new(),
            generations: HashMap::new(),
            families: HashMap::new(),
            next_seq: 0,
            next_family_order: 0,
            in_flight_total: 0,
            coalesced_total: 0,
            full_total: 0,
            expired_total: 0,
            obsolete_total: 0,
            stale_heap_entries_discarded: 0,
            dispatched_total: 0,
            scheduler_wait_samples_us: Vec::new(),
            execution_samples_us: Vec::new(),
            fast_reject_samples_us: Vec::new(),
            fast_reject_total: 0,
        }
    }

    fn family_mut(&mut self, family: DexFamily) -> &mut FamilyState {
        if !self.families.contains_key(&family) {
            let order = self.next_family_order;
            self.next_family_order = self.next_family_order.saturating_add(1);
            self.families.insert(
                family,
                FamilyState {
                    heap: BinaryHeap::new(),
                    in_flight: 0,
                    served: 0,
                    first_seen_order: order,
                    execution_samples_us: Vec::new(),
                    fast_reject_samples_us: Vec::new(),
                    fast_reject_total: 0,
                },
            );
        }
        self.families
            .get_mut(&family)
            .expect("family state inserted above")
    }

    pub(super) fn enqueue(
        &mut self,
        task: QuoteTask,
        tier: u8,
        rank_bucket: u32,
        latest_update_slot: u64,
        now: Instant,
    ) -> EnqueueOutcome {
        let route_index = task.route_index;
        let coalescing = self.pending.contains_key(&route_index);
        if !coalescing && self.pending.len() >= self.capacity {
            self.full_total = self.full_total.saturating_add(1);
            return EnqueueOutcome::Full;
        }
        let family = DexFamily::of(&task.candidate);
        let generation = {
            let gen = self.generations.entry(route_index).or_insert(0);
            *gen = gen.saturating_add(1);
            *gen
        };
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let family_state = self.family_mut(family);
        family_state.heap.push(Reverse(HeapEntry {
            tier,
            rank_bucket,
            seq,
            generation,
            route_index,
        }));
        self.pending.insert(
            route_index,
            PendingTask {
                task,
                tier,
                rank_bucket,
                seq,
                generation,
                enqueued_at: now,
                latest_update_slot,
            },
        );
        if coalescing {
            self.coalesced_total = self.coalesced_total.saturating_add(1);
            EnqueueOutcome::Coalesced
        } else {
            EnqueueOutcome::Queued
        }
    }

    /// Remove a pending task without dispatch (e.g. route vanished on
    /// rescan). Returns true when a pending payload existed.
    #[cfg(test)]
    pub(super) fn cancel(&mut self, route_index: usize) -> bool {
        self.pending.remove(&route_index).is_some()
    }

    pub(super) fn pending_count(&self) -> usize {
        self.pending.len()
    }

    #[cfg(test)]
    pub(super) fn contains(&self, route_index: usize) -> bool {
        self.pending.contains_key(&route_index)
    }

    #[cfg(test)]
    pub(super) fn in_flight(&self) -> usize {
        self.in_flight_total
    }

    #[cfg(test)]
    pub(super) fn window(&self) -> usize {
        self.window
    }

    pub(super) fn can_dispatch(&self) -> bool {
        self.in_flight_total < self.window
    }

    fn effective_tier(&self, tier: u8, enqueued_at: Instant, now: Instant) -> u8 {
        let waited_secs = now.saturating_duration_since(enqueued_at).as_secs();
        let aging_steps = u8::try_from(waited_secs / AGING_INTERVAL_SECS).unwrap_or(u8::MAX);
        tier.saturating_sub(aging_steps)
    }

    /// Peek the family's current valid top entry, discarding heap entries
    /// whose generation no longer matches the pending payload (coalesced).
    fn valid_top(&mut self, family: DexFamily) -> Option<HeapEntry> {
        loop {
            let top = self
                .families
                .get(&family)
                .and_then(|state| state.heap.peek().map(|Reverse(entry)| *entry))?;
            match self.pending.get(&top.route_index) {
                Some(pending) if pending.generation == top.generation => return Some(top),
                _ => {
                    self.stale_heap_entries_discarded =
                        self.stale_heap_entries_discarded.saturating_add(1);
                    if let Some(state) = self.families.get_mut(&family) {
                        state.heap.pop();
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn pop_next(
        &mut self,
        now: Instant,
        revisions: &[u64],
        in_flight_routes: &HashSet<usize>,
    ) -> PopOutcome {
        // Choose the family whose top entry wins across families:
        // (effective tier asc, family in-flight asc, family served asc,
        // first-seen order asc). Families at their concurrency cap or with
        // no valid pending entry are skipped this round.
        let mut best: Option<(DexFamily, HeapEntry, DispatchScore)> = None;
        let families: Vec<DexFamily> = self.families.keys().copied().collect();
        for family in families {
            let (family_in_flight, family_served, family_order) = match self.families.get(&family) {
                Some(state) if state.in_flight < self.per_family_cap => {
                    (state.in_flight, state.served, state.first_seen_order)
                }
                _ => continue,
            };
            let Some(top) = self.valid_top(family) else {
                continue;
            };
            let score = {
                let Some(pending) = self.pending.get(&top.route_index) else {
                    continue;
                };
                (
                    self.effective_tier(pending.tier, pending.enqueued_at, now),
                    family_in_flight,
                    family_served,
                    family_order,
                )
            };
            if best.as_ref().is_none_or(|(_, _, current)| score < *current) {
                best = Some((family, top, score));
            }
        }
        let Some((family, top, _)) = best else {
            return PopOutcome::Empty;
        };
        // Pop the winning heap entry and take its payload.
        if let Some(state) = self.families.get_mut(&family) {
            state.heap.pop();
        }
        let Some(pending) = self.pending.remove(&top.route_index) else {
            return PopOutcome::Obsolete {
                route_index: top.route_index,
            };
        };
        let route_index = top.route_index;
        if now.saturating_duration_since(pending.enqueued_at) > self.ttl {
            self.expired_total = self.expired_total.saturating_add(1);
            return PopOutcome::Expired { route_index };
        }
        let revision_current = revisions.get(route_index).copied() == Some(pending.task.revision);
        if !revision_current || in_flight_routes.contains(&route_index) {
            self.obsolete_total = self.obsolete_total.saturating_add(1);
            return PopOutcome::Obsolete { route_index };
        }
        let scheduler_wait_us = u64::try_from(
            now.saturating_duration_since(pending.enqueued_at)
                .as_micros(),
        )
        .unwrap_or(u64::MAX);
        push_sample(&mut self.scheduler_wait_samples_us, scheduler_wait_us);
        let mut task = pending.task;
        task.scheduler_wait_us = scheduler_wait_us;
        if let Some(state) = self.families.get_mut(&family) {
            state.in_flight = state.in_flight.saturating_add(1);
            state.served = state.served.saturating_add(1);
        }
        self.in_flight_total = self.in_flight_total.saturating_add(1);
        self.dispatched_total = self.dispatched_total.saturating_add(1);
        PopOutcome::Dispatched(Box::new(SchedulerDispatch {
            task,
            family,
            tier: pending.tier,
            rank_bucket: pending.rank_bucket,
            enqueued_at: pending.enqueued_at,
            latest_update_slot: pending.latest_update_slot,
            seq: pending.seq,
        }))
    }

    /// Return a dispatch whose worker submission failed with Full,
    /// preserving its original enqueue time, tier and sequence.
    pub(super) fn requeue(&mut self, dispatch: SchedulerDispatch) {
        let route_index = dispatch.task.route_index;
        if let Some(state) = self.families.get_mut(&dispatch.family) {
            state.in_flight = state.in_flight.saturating_sub(1);
        }
        self.in_flight_total = self.in_flight_total.saturating_sub(1);
        let generation = {
            let gen = self.generations.entry(route_index).or_insert(0);
            *gen = gen.saturating_add(1);
            *gen
        };
        let family = dispatch.family;
        if let Some(state) = self.families.get_mut(&family) {
            state.heap.push(Reverse(HeapEntry {
                tier: dispatch.tier,
                rank_bucket: dispatch.rank_bucket,
                seq: dispatch.seq,
                generation,
                route_index,
            }));
        }
        self.pending.insert(
            route_index,
            PendingTask {
                task: dispatch.task,
                tier: dispatch.tier,
                rank_bucket: dispatch.rank_bucket,
                seq: dispatch.seq,
                generation,
                enqueued_at: dispatch.enqueued_at,
                latest_update_slot: dispatch.latest_update_slot,
            },
        );
    }

    /// Record a finished worker execution: frees the family's concurrency
    /// slot, samples execution latency, and adapts the in-flight window
    /// (AIMD against the rolling p50 execution baseline).
    #[cfg(test)]
    pub(super) fn record_completion(
        &mut self,
        family: DexFamily,
        execution_us: u64,
        queue_wait_us: u64,
    ) {
        self.record_completion_classified(family, execution_us, queue_wait_us, false);
    }

    /// Record a finished worker execution, split by outcome class.
    /// Fast-rejects (the worker never reached an RPC snapshot fetch, e.g.
    /// the store was WS-uncertain) are sampled separately and excluded
    /// from the AIMD baseline/window adaptation: their microsecond
    /// durations previously inflated the fast-completion streak and
    /// bimodalized execution percentiles, while genuinely slow RPC
    /// snapshot fetches are provider latency, not worker congestion.
    /// The AIMD window remains floored at the worker count
    /// (`min_window`), so dispatch can never fall below real capacity.
    pub(super) fn record_completion_classified(
        &mut self,
        family: DexFamily,
        execution_us: u64,
        _queue_wait_us: u64,
        fast_reject: bool,
    ) {
        if fast_reject {
            push_sample(&mut self.fast_reject_samples_us, execution_us);
            self.fast_reject_total = self.fast_reject_total.saturating_add(1);
            if let Some(state) = self.families.get_mut(&family) {
                state.in_flight = state.in_flight.saturating_sub(1);
                push_sample(&mut state.fast_reject_samples_us, execution_us);
                state.fast_reject_total = state.fast_reject_total.saturating_add(1);
            }
            self.in_flight_total = self.in_flight_total.saturating_sub(1);
            return;
        }
        push_sample(&mut self.execution_samples_us, execution_us);
        if let Some(state) = self.families.get_mut(&family) {
            state.in_flight = state.in_flight.saturating_sub(1);
            push_sample(&mut state.execution_samples_us, execution_us);
        }
        self.in_flight_total = self.in_flight_total.saturating_sub(1);
        let Some(baseline) = latency_percentile_us(&self.execution_samples_us, 50) else {
            return;
        };
        if self.execution_samples_us.len() < 8 || baseline == 0 {
            return;
        }
        let degraded_threshold = baseline.saturating_mul(4);
        if execution_us > degraded_threshold && self.window > self.min_window {
            self.window -= 1;
            self.fast_streak = 0;
        } else {
            self.fast_streak = self.fast_streak.saturating_add(1);
            if self.fast_streak >= self.window && self.window < self.max_window {
                self.window += 1;
                self.fast_streak = 0;
            }
        }
    }

    /// A dispatched task never reached a worker (disconnect): free its slot
    /// without latency adaptation.
    pub(super) fn note_dispatch_abandoned(&mut self, family: DexFamily) {
        if let Some(state) = self.families.get_mut(&family) {
            state.in_flight = state.in_flight.saturating_sub(1);
        }
        self.in_flight_total = self.in_flight_total.saturating_sub(1);
    }

    pub(super) fn scheduler_wait_percentile_us(&self, percentile: usize) -> Option<u64> {
        latency_percentile_us(&self.scheduler_wait_samples_us, percentile)
    }

    pub(super) fn execution_percentile_us(&self, percentile: usize) -> Option<u64> {
        latency_percentile_us(&self.execution_samples_us, percentile)
    }

    pub(super) fn fast_reject_percentile_us(&self, percentile: usize) -> Option<u64> {
        latency_percentile_us(&self.fast_reject_samples_us, percentile)
    }

    pub(super) fn summary(&self) -> Value {
        let per_family: serde_json::Map<String, Value> = self
            .families
            .iter()
            .map(|(family, state)| {
                (
                    format!("{}->{}", family.first, family.second),
                    serde_json::json!({
                        "served": state.served,
                        "in_flight": state.in_flight,
                        "execution_p50_us": latency_percentile_us(&state.execution_samples_us, 50),
                        "execution_p95_us": latency_percentile_us(&state.execution_samples_us, 95),
                        "execution_p99_us": latency_percentile_us(&state.execution_samples_us, 99),
                        "fast_reject_total": state.fast_reject_total,
                        "fast_reject_p50_us": latency_percentile_us(&state.fast_reject_samples_us, 50),
                        "fast_reject_p95_us": latency_percentile_us(&state.fast_reject_samples_us, 95),
                    }),
                )
            })
            .collect();
        serde_json::json!({
            "pending": self.pending.len(),
            "in_flight": self.in_flight_total,
            "window": self.window,
            "min_window": self.min_window,
            "max_window": self.max_window,
            "capacity": self.capacity,
            "ttl_ms": self.ttl.as_millis(),
            "per_family_cap": self.per_family_cap,
            "dispatched_total": self.dispatched_total,
            "coalesced_total": self.coalesced_total,
            "full_total": self.full_total,
            "expired_total": self.expired_total,
            "obsolete_total": self.obsolete_total,
            "scheduler_wait_p50_us": self.scheduler_wait_percentile_us(50),
            "scheduler_wait_p95_us": self.scheduler_wait_percentile_us(95),
            "scheduler_wait_p99_us": self.scheduler_wait_percentile_us(99),
            "execution_p50_us": self.execution_percentile_us(50),
            "execution_p95_us": self.execution_percentile_us(95),
            "execution_p99_us": self.execution_percentile_us(99),
            "fast_reject_total": self.fast_reject_total,
            "fast_reject_p50_us": self.fast_reject_percentile_us(50),
            "fast_reject_p95_us": self.fast_reject_percentile_us(95),
            "fast_reject_p99_us": self.fast_reject_percentile_us(99),
            "per_family": per_family,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::quote_workers::QuoteTask;
    use super::*;

    fn candidate(first_dex: &'static str, second_dex: &'static str, rank: u128) -> Candidate {
        Candidate {
            flash_reserve: Pubkey::new_unique(),
            wsol_reserve: None,
            loan_mint: Pubkey::new_unique(),
            mid_mint: Pubkey::new_unique(),
            pool_a: Pubkey::new_unique(),
            pool_a_dex: first_dex,
            pool_a_rank: rank,
            pool_b: Pubkey::new_unique(),
            pool_b_dex: second_dex,
            pool_b_rank: rank,
            route_hops: Vec::new(),
            route_dexes: vec![first_dex, second_dex],
            route_ranks: vec![rank, rank],
        }
    }

    fn task(route_index: usize, revision: u64, cand: Candidate) -> QuoteTask {
        QuoteTask {
            route_index,
            revision,
            candidate: cand,
            submitted_at: Instant::now(),
            scheduler_wait_us: 0,
        }
    }

    #[test]
    fn priority_then_rank_then_fifo_within_family() {
        let mut scheduler = QuoteScheduler::new(128, Duration::from_secs(60), 16, 2);
        let now = Instant::now();
        scheduler.enqueue(
            task(0, 0, candidate("Meteora-DLMM", "Raydium-CPMM", 10)),
            TIER_FIRST_QUOTE,
            rank_bucket(10),
            0,
            now,
        );
        scheduler.enqueue(
            task(1, 0, candidate("Meteora-DLMM", "Raydium-CPMM", 10_000)),
            TIER_FIRST_QUOTE,
            rank_bucket(10_000),
            0,
            now,
        );
        scheduler.enqueue(
            task(2, 0, candidate("Meteora-DLMM", "Raydium-CPMM", 10)),
            TIER_WS_TRIGGERED,
            rank_bucket(10),
            0,
            now,
        );
        let revisions = vec![0u64; 3];
        let in_flight = HashSet::new();
        let mut order = Vec::new();
        while let PopOutcome::Dispatched(dispatch) = scheduler.pop_next(now, &revisions, &in_flight)
        {
            order.push(dispatch.task.route_index);
        }
        // WS tier first, then higher rank, then FIFO.
        assert_eq!(order, vec![2, 1, 0]);
    }

    #[test]
    fn coalescing_replaces_pending_payload_latest_state_wins() {
        let mut scheduler = QuoteScheduler::new(128, Duration::from_secs(60), 16, 2);
        let now = Instant::now();
        scheduler.enqueue(
            task(0, 1, candidate("Meteora-DLMM", "Raydium-CPMM", 10)),
            TIER_WS_TRIGGERED,
            4,
            100,
            now,
        );
        let outcome = scheduler.enqueue(
            task(0, 2, candidate("Meteora-DLMM", "Raydium-CPMM", 10)),
            TIER_WS_TRIGGERED,
            4,
            120,
            now,
        );
        assert_eq!(outcome, EnqueueOutcome::Coalesced);
        assert_eq!(scheduler.pending_count(), 1);
        let revisions = vec![2u64];
        match scheduler.pop_next(now, &revisions, &HashSet::new()) {
            PopOutcome::Dispatched(dispatch) => {
                assert_eq!(dispatch.task.revision, 2);
                assert_eq!(dispatch.latest_update_slot(), 120);
            }
            other => panic!(
                "expected dispatch, got {}",
                matches!(other, PopOutcome::Empty)
            ),
        }
    }

    #[test]
    fn expired_and_obsolete_tasks_never_dispatch() {
        let mut scheduler = QuoteScheduler::new(128, Duration::from_millis(50), 16, 2);
        let start = Instant::now();
        scheduler.enqueue(
            task(0, 0, candidate("Meteora-DLMM", "Raydium-CPMM", 10)),
            TIER_FIRST_QUOTE,
            4,
            0,
            start,
        );
        scheduler.enqueue(
            task(1, 0, candidate("Meteora-DLMM", "Raydium-CPMM", 10)),
            TIER_FIRST_QUOTE,
            4,
            0,
            start,
        );
        let revisions = vec![0u64, 9u64]; // route 1 revision moved on
        let later = start + Duration::from_millis(200);
        // Both are past TTL now; expiry is checked first.
        match scheduler.pop_next(later, &revisions, &HashSet::new()) {
            PopOutcome::Expired { route_index } => assert_eq!(route_index, 0),
            _ => panic!("expected expired route 0"),
        }
        match scheduler.pop_next(later, &revisions, &HashSet::new()) {
            PopOutcome::Expired { route_index } => assert_eq!(route_index, 1),
            _ => panic!("expected expired route 1"),
        }
        // Fresh task, stale revision -> Obsolete.
        let mut fresh = QuoteScheduler::new(128, Duration::from_secs(60), 16, 2);
        fresh.enqueue(
            task(0, 0, candidate("Meteora-DLMM", "Raydium-CPMM", 10)),
            TIER_FIRST_QUOTE,
            4,
            0,
            start,
        );
        match fresh.pop_next(start, &[3u64], &HashSet::new()) {
            PopOutcome::Obsolete { route_index } => assert_eq!(route_index, 0),
            _ => panic!("expected obsolete route 0"),
        }
        assert_eq!(fresh.pending_count(), 0);
    }

    #[test]
    fn fairness_alternates_families_and_cap_blocks_monopoly() {
        let mut scheduler = QuoteScheduler::new(128, Duration::from_secs(60), 1, 4);
        let now = Instant::now();
        for route in 0..2 {
            scheduler.enqueue(
                task(route, 0, candidate("Meteora-DLMM", "Raydium-CPMM", 10)),
                TIER_FIRST_QUOTE,
                4,
                0,
                now,
            );
        }
        for route in 2..4 {
            scheduler.enqueue(
                task(route, 0, candidate("Raydium-CLMM", "DAMM-V2", 10)),
                TIER_FIRST_QUOTE,
                4,
                0,
                now,
            );
        }
        let revisions = vec![0u64; 4];
        let in_flight = HashSet::new();
        let first = scheduler.pop_next(now, &revisions, &in_flight);
        let first_route = match first {
            PopOutcome::Dispatched(d) => d.task.route_index,
            _ => panic!("expected first dispatch"),
        };
        let second = scheduler.pop_next(now, &revisions, &in_flight);
        let second_route = match second {
            PopOutcome::Dispatched(d) => d.task.route_index,
            _ => panic!("expected second dispatch from the other family"),
        };
        // Per-family cap 1: both families now have one in flight, so the
        // scheduler must stop even though tasks remain pending.
        assert!(matches!(
            scheduler.pop_next(now, &revisions, &in_flight),
            PopOutcome::Empty
        ));
        assert_ne!(
            first_route < 2,
            second_route < 2,
            "families must alternate under cap 1"
        );
        assert_eq!(scheduler.pending_count(), 2);
    }

    #[test]
    fn full_capacity_rejects_new_routes_but_coalescing_still_works() {
        let mut scheduler = QuoteScheduler::new(8, Duration::from_secs(60), 16, 2);
        let now = Instant::now();
        for route in 0..8 {
            let outcome = scheduler.enqueue(
                task(route, 0, candidate("Meteora-DLMM", "Raydium-CPMM", 10)),
                TIER_FIRST_QUOTE,
                4,
                0,
                now,
            );
            assert_eq!(outcome, EnqueueOutcome::Queued);
        }
        let outcome = scheduler.enqueue(
            task(99, 0, candidate("Meteora-DLMM", "Raydium-CPMM", 10)),
            TIER_FIRST_QUOTE,
            4,
            0,
            now,
        );
        assert_eq!(outcome, EnqueueOutcome::Full);
        let outcome = scheduler.enqueue(
            task(0, 1, candidate("Meteora-DLMM", "Raydium-CPMM", 10)),
            TIER_FIRST_QUOTE,
            4,
            0,
            now,
        );
        assert_eq!(outcome, EnqueueOutcome::Coalesced);
        assert_eq!(scheduler.pending_count(), 8);
    }

    #[test]
    fn adaptive_window_grows_on_fast_and_shrinks_on_degraded_execution() {
        let mut scheduler = QuoteScheduler::new(128, Duration::from_secs(60), 16, 2);
        let family = DexFamily {
            first: "Meteora-DLMM",
            second: "Raydium-CPMM",
        };
        let initial = scheduler.window();
        // Seed a stable baseline, then keep completing fast jobs: the
        // window must grow (additive increase).
        for _ in 0..40 {
            scheduler.in_flight_total = scheduler.in_flight_total.saturating_add(1);
            scheduler.record_completion(family, 100, 10);
        }
        let grown = scheduler.window();
        assert!(
            grown > initial,
            "window {grown} should exceed initial {initial}"
        );
        // Degraded executions far above the p50 baseline shrink the window.
        for _ in 0..10 {
            scheduler.record_completion(family, 100_000, 10);
        }
        assert!(
            scheduler.window() < grown,
            "degraded completions must shrink the window"
        );
        assert!(scheduler.window() >= scheduler.min_window);
    }

    #[test]
    fn cancel_removes_pending_task_without_dispatch() {
        let mut scheduler = QuoteScheduler::new(128, Duration::from_secs(60), 16, 2);
        let now = Instant::now();
        scheduler.enqueue(
            task(0, 0, candidate("Meteora-DLMM", "Raydium-CPMM", 10)),
            TIER_FIRST_QUOTE,
            4,
            0,
            now,
        );
        scheduler.enqueue(
            task(1, 0, candidate("Meteora-DLMM", "Raydium-CPMM", 10)),
            TIER_FIRST_QUOTE,
            4,
            0,
            now,
        );
        assert!(scheduler.contains(0));
        assert!(scheduler.cancel(0));
        assert!(!scheduler.contains(0));
        assert!(!scheduler.cancel(0), "second cancel is a no-op");
        let revisions = vec![0u64; 2];
        match scheduler.pop_next(now, &revisions, &HashSet::new()) {
            PopOutcome::Dispatched(dispatch) => {
                assert_eq!(dispatch.task.route_index, 1);
                assert_eq!(scheduler.in_flight(), 1);
            }
            _ => panic!("expected the surviving task to dispatch"),
        }
        // Cancelled heap entry is discarded lazily; nothing else dispatches.
        assert!(matches!(
            scheduler.pop_next(now, &revisions, &HashSet::new()),
            PopOutcome::Empty
        ));
    }

    #[test]
    fn fast_rejects_are_split_from_genuine_samples_and_skip_aimd() {
        let mut scheduler = QuoteScheduler::new(128, Duration::from_secs(60), 16, 2);
        let family = DexFamily {
            first: "Meteora-DLMM",
            second: "Raydium-CLMM",
        };
        let initial_window = scheduler.window();
        // Family state is created at enqueue time (as in production).
        scheduler.enqueue(
            task(0, 0, candidate("Meteora-DLMM", "Raydium-CLMM", 10)),
            TIER_FIRST_QUOTE,
            4,
            0,
            Instant::now(),
        );
        // Seed a genuine baseline.
        for _ in 0..16 {
            scheduler.in_flight_total = scheduler.in_flight_total.saturating_add(1);
            scheduler.record_completion_classified(family, 800_000, 10, false);
        }
        // A burst of microsecond fast-rejects must not enter the genuine
        // percentiles nor grow the AIMD window via the fast streak.
        let window_after_genuine = scheduler.window();
        for _ in 0..64 {
            scheduler.in_flight_total = scheduler.in_flight_total.saturating_add(1);
            scheduler.record_completion_classified(family, 44, 10, true);
        }
        assert_eq!(scheduler.fast_reject_total, 64);
        assert_eq!(
            scheduler.execution_percentile_us(50),
            Some(800_000),
            "genuine p50 must exclude fast-rejects"
        );
        assert_eq!(scheduler.fast_reject_percentile_us(50), Some(44));
        assert_eq!(
            scheduler.window(),
            window_after_genuine,
            "fast-rejects must not adapt the AIMD window"
        );
        assert!(
            scheduler.window() >= initial_window,
            "window floor is worker capacity"
        );
        // Per-family emission carries both populations separately.
        let summary = scheduler.summary();
        let fam = summary
            .get("per_family")
            .and_then(|v| v.get("Meteora-DLMM->Raydium-CLMM"))
            .expect("family present in summary");
        assert_eq!(fam.get("fast_reject_total"), Some(&serde_json::json!(64)));
        assert_eq!(
            fam.get("execution_p50_us"),
            Some(&serde_json::json!(800_000))
        );
    }

    #[test]
    fn scheduler_benchmark_scales_100_to_5000_routes() {
        // Synthetic scheduler-only benchmark (no RPC/quotes): verifies the
        // queue drains every admitted route at benchmark scales and that
        // accounting stays exact. Numbers are printed for the report and
        // must not be read as live quote throughput.
        let families = [
            ("Meteora-DLMM", "Raydium-CPMM"),
            ("Raydium-CLMM", "DAMM-V2"),
            ("Meteora-DLMM", "Raydium-CLMM"),
            ("DAMM-V2", "Raydium-CPMM"),
        ];
        for scale in [100usize, 500, 1_000, 5_000] {
            let mut scheduler = QuoteScheduler::new(4_096, Duration::from_secs(600), 64, 8);
            let start = Instant::now();
            let revisions = vec![0u64; scale];
            let in_flight = HashSet::new();
            let mut dispatched = 0usize;
            // Enqueue/drain in chunks so pending never exceeds the bounded
            // capacity (the production queue is likewise bounded).
            let mut route = 0usize;
            while route < scale {
                let chunk_end = (route + 1_000).min(scale);
                for chunk_route in route..chunk_end {
                    let (a, b) = families[chunk_route % families.len()];
                    let outcome = scheduler.enqueue(
                        task(chunk_route, 0, candidate(a, b, 1_000)),
                        TIER_FIRST_QUOTE,
                        rank_bucket(1_000),
                        0,
                        start,
                    );
                    assert_ne!(
                        outcome,
                        EnqueueOutcome::Full,
                        "scale {scale} route {chunk_route}"
                    );
                }
                while let PopOutcome::Dispatched(dispatch) =
                    scheduler.pop_next(start, &revisions, &in_flight)
                {
                    dispatched += 1;
                    // Immediately complete to free family slots deterministically.
                    scheduler.record_completion(dispatch.family, 1_000, 100);
                    let _ = dispatch;
                }
                route = chunk_end;
            }
            let enqueue_elapsed = start.elapsed();
            assert_eq!(dispatched, scale, "scale {scale} must drain exactly");
            assert_eq!(scheduler.pending_count(), 0);
            eprintln!(
                "scheduler benchmark scale={scale} enqueue_us={} dispatch_plus_complete_us={} window_end={}",
                enqueue_elapsed.as_micros(),
                start.elapsed().as_micros(),
                scheduler.window()
            );
        }
    }
}
