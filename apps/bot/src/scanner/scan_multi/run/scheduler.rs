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
/// Bounded per-market lead before a permanently busy market yields to less-served
/// pending markets (prevents hot pairs like SOL/USDC from starving WSOL/PUMP).
const MARKET_MONOPOLY_LEAD: u64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct MarketPairKey {
    pub(super) mint_a: Pubkey,
    pub(super) mint_b: Pubkey,
}

impl MarketPairKey {
    pub(super) fn of(candidate: &Candidate) -> Self {
        if candidate.loan_mint <= candidate.mid_mint {
            Self {
                mint_a: candidate.loan_mint,
                mint_b: candidate.mid_mint,
            }
        } else {
            Self {
                mint_a: candidate.mid_mint,
                mint_b: candidate.loan_mint,
            }
        }
    }
}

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
    pub(super) market: MarketPairKey,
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
    failure_penalty: u8,
    rank_bucket: u32,
    seq: u64,
    generation: u64,
    route_index: usize,
}

// Natural order = dispatch preference order (tier asc, failure_penalty asc, rank desc, seq asc).
// The heap stores Reverse<HeapEntry> so pop yields the most preferred entry.
impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.tier
            .cmp(&other.tier)
            .then_with(|| self.failure_penalty.cmp(&other.failure_penalty))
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
    market_heaps: HashMap<MarketPairKey, BinaryHeap<Reverse<HeapEntry>>>,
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

#[derive(Default)]
struct MarketStats {
    served: u64,
    in_flight: usize,
    exact_completed: u64,
    fast_reject_total: u64,
}

const SAMPLE_CAP: usize = 4_096;

/// Cross-family + per-market dispatch score (Phase 19 opportunity-aware):
/// `(hop_budget_penalty + monopoly_excess, effective_tier, failure_penalty, Reverse(rank_bucket), family_in_flight, market_in_flight, market_served, family_served, family_order, seq)`
/// all ascending. Preserves NearProfit > WS-triggered > Refresh > FirstQuote,
/// aging, 3-hop fair budget, and anti-monopoly caps while ensuring healthy,
/// higher-ranked opportunities jump ahead of repeatedly failing or low-rank
/// routes inside the same tier.
type DispatchScore = (u8, u8, u8, Reverse<u32>, usize, usize, u64, u64, usize, u64);

const MAX_ROUTE_FAILURE_PENALTY: u8 = 3;
/// Phase 21 P1-5: sliding-window length for the 2-hop/3-hop fair-budget
/// share. Lifetime cumulative shares converge to the historical average
/// and can never recover a starved hop class after an early imbalance;
/// the window share reflects only recent dispatches.
const DISPATCH_HOP_WINDOW_CAP: usize = 256;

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
    markets: HashMap<MarketPairKey, MarketStats>,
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
    // Phase 17 per-hop fair budget telemetry (70% 2-hop / 30% 3-hop default).
    budget_2hop_pct: u64,
    enqueued_2hop: u64,
    enqueued_3hop: u64,
    dispatched_2hop: u64,
    dispatched_3hop: u64,
    borrowed_2hop: u64,
    borrowed_3hop: u64,
    /// Recent dispatch hop classes (1 = 3-hop, 0 = 2-hop), oldest first.
    dispatch_hop_window: std::collections::VecDeque<u8>,
    // Phase 19 opportunity-aware feedback & proactive expiration tracking.
    route_failure_penalties: HashMap<usize, u8>,
    evicted_expired_total: u64,
    // Latency samples (microseconds), drained-half ring at SAMPLE_CAP.
    scheduler_wait_samples_us: Vec<u64>,
    scheduler_wait_2hop_samples_us: Vec<u64>,
    scheduler_wait_3hop_samples_us: Vec<u64>,
    scheduler_wait_by_tier_us: [Vec<u64>; 4],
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
            markets: HashMap::new(),
            next_seq: 0,
            next_family_order: 0,
            in_flight_total: 0,
            coalesced_total: 0,
            full_total: 0,
            expired_total: 0,
            obsolete_total: 0,
            stale_heap_entries_discarded: 0,
            dispatched_total: 0,
            budget_2hop_pct: std::env::var("SCAN_SCHEDULER_2HOP_BUDGET_PCT")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|v| *v >= 10 && *v <= 95)
                .unwrap_or(70),
            enqueued_2hop: 0,
            enqueued_3hop: 0,
            dispatched_2hop: 0,
            dispatched_3hop: 0,
            borrowed_2hop: 0,
            borrowed_3hop: 0,
            dispatch_hop_window: std::collections::VecDeque::new(),
            route_failure_penalties: HashMap::new(),
            evicted_expired_total: 0,
            scheduler_wait_samples_us: Vec::new(),
            scheduler_wait_2hop_samples_us: Vec::new(),
            scheduler_wait_3hop_samples_us: Vec::new(),
            scheduler_wait_by_tier_us: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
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
                    market_heaps: HashMap::new(),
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
        let existing_pending = self
            .pending
            .get(&route_index)
            .map(|p| (p.enqueued_at, p.tier));
        let coalescing = existing_pending.is_some();
        if !coalescing && self.pending.len() >= self.capacity {
            self.full_total = self.full_total.saturating_add(1);
            return EnqueueOutcome::Full;
        }
        let family = DexFamily::of(&task.candidate);
        let market = MarketPairKey::of(&task.candidate);
        let is_three_hop = task.candidate.route_hops.len() >= 3;
        if !coalescing {
            if is_three_hop {
                self.enqueued_3hop = self.enqueued_3hop.saturating_add(1);
            } else {
                self.enqueued_2hop = self.enqueued_2hop.saturating_add(1);
            }
        }
        self.markets.entry(market).or_default();
        let generation = {
            let gen = self.generations.entry(route_index).or_insert(0);
            *gen = gen.saturating_add(1);
            *gen
        };
        // Preserve the original enqueue timestamp and best priority tier when
        // coalescing so WS updates on a waiting route never reset its aging.
        let (effective_enqueued_at, effective_tier) = match existing_pending {
            Some((prev_enqueued_at, prev_tier)) => (prev_enqueued_at, prev_tier.min(tier)),
            None => (now, tier),
        };
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        // Phase 21 P1-5: a fresh enqueue means the route's inputs changed
        // (WS update / rescan). Decay any failure penalty one step per
        // fresh attempt so penalized routes recover instead of remaining
        // deprioritized until an exact quote happens to succeed.
        let failure_penalty = match self.route_failure_penalties.get(&route_index).copied() {
            Some(penalty) if penalty > 1 => {
                self.route_failure_penalties
                    .insert(route_index, penalty - 1);
                penalty - 1
            }
            Some(_) => {
                self.route_failure_penalties.remove(&route_index);
                0
            }
            None => 0,
        };
        let family_state = self.family_mut(family);
        family_state
            .market_heaps
            .entry(market)
            .or_default()
            .push(Reverse(HeapEntry {
                tier: effective_tier,
                failure_penalty,
                rank_bucket,
                seq,
                generation,
                route_index,
            }));
        self.pending.insert(
            route_index,
            PendingTask {
                task,
                tier: effective_tier,
                rank_bucket,
                seq,
                generation,
                enqueued_at: effective_enqueued_at,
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

    /// Phase 19: record a quote failure penalty for a route that hit a
    /// structural/data blocker (e.g. `snapshot_missing_account`,
    /// `insufficient_liquidity`, `no_initialized_tick_in_range`). Gently
    /// deprioritizes failing routes without banning them.
    pub(super) fn note_route_failure_penalty(&mut self, route_index: usize) {
        let entry = self.route_failure_penalties.entry(route_index).or_insert(0);
        *entry = entry.saturating_add(1).min(MAX_ROUTE_FAILURE_PENALTY);
        self.refresh_pending_heap_entry(route_index);
    }

    /// Phase 21 P1-5: push a generation-fresh heap entry carrying the live
    /// failure penalty. Without this, the heap top for a market keeps the
    /// stale snapshot penalty from enqueue time and a recovered route
    /// stays buried behind its own history (pop_next re-scores only the
    /// per-market tops it is shown).
    fn refresh_pending_heap_entry(&mut self, route_index: usize) {
        let Some(pending) = self.pending.get(&route_index) else {
            return;
        };
        let family = DexFamily::of(&pending.task.candidate);
        let market = MarketPairKey::of(&pending.task.candidate);
        let tier = pending.tier;
        let rank_bucket = pending.rank_bucket;
        let seq = pending.seq;
        let failure_penalty = self
            .route_failure_penalties
            .get(&route_index)
            .copied()
            .unwrap_or(0);
        let generation = {
            let gen = self.generations.entry(route_index).or_insert(0);
            *gen = gen.saturating_add(1);
            *gen
        };
        if let Some(pending) = self.pending.get_mut(&route_index) {
            pending.generation = generation;
        }
        if let Some(state) = self.families.get_mut(&family) {
            state
                .market_heaps
                .entry(market)
                .or_default()
                .push(Reverse(HeapEntry {
                    tier,
                    failure_penalty,
                    rank_bucket,
                    seq,
                    generation,
                    route_index,
                }));
        }
    }

    /// Phase 19: clear a route's failure penalty when a fresh WS account
    /// update arrives or an exact quote completes normally.
    pub(super) fn clear_route_failure_penalty(&mut self, route_index: usize) {
        self.route_failure_penalties.remove(&route_index);
        self.refresh_pending_heap_entry(route_index);
    }

    /// Phase 19: proactively evict all expired pending entries so dead
    /// candidates never block fresh routes or inflate queue wait percentiles.
    /// Returns the evicted route indices so callers can re-dirty or record
    /// `OpportunityExpired` events accurately.
    pub(super) fn sweep_expired(&mut self, now: Instant) -> Vec<usize> {
        let ttl = self.ttl;
        let expired: Vec<usize> = self
            .pending
            .iter()
            .filter_map(|(&route_index, pending)| {
                if now.saturating_duration_since(pending.enqueued_at) > ttl {
                    Some(route_index)
                } else {
                    None
                }
            })
            .collect();
        for &route_index in &expired {
            self.pending.remove(&route_index);
            self.expired_total = self.expired_total.saturating_add(1);
            self.evicted_expired_total = self.evicted_expired_total.saturating_add(1);
        }
        expired
    }

    fn effective_tier(&self, tier: u8, enqueued_at: Instant, now: Instant) -> u8 {
        let waited_secs = now.saturating_duration_since(enqueued_at).as_secs();
        let aging_steps = u8::try_from(waited_secs / AGING_INTERVAL_SECS).unwrap_or(u8::MAX);
        tier.saturating_sub(aging_steps)
    }

    /// Peek the current valid top entry for `(family, market)`, discarding
    /// heap entries whose generation no longer matches the pending payload.
    fn valid_top_for_market(
        &mut self,
        family: DexFamily,
        market: MarketPairKey,
    ) -> Option<HeapEntry> {
        loop {
            let top = self
                .families
                .get(&family)
                .and_then(|state| state.market_heaps.get(&market))
                .and_then(|heap| heap.peek().map(|Reverse(entry)| *entry))?;
            match self.pending.get(&top.route_index) {
                Some(pending) if pending.generation == top.generation => return Some(top),
                _ => {
                    self.stale_heap_entries_discarded =
                        self.stale_heap_entries_discarded.saturating_add(1);
                    if let Some(heap) = self
                        .families
                        .get_mut(&family)
                        .and_then(|state| state.market_heaps.get_mut(&market))
                    {
                        heap.pop();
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
        // Choose the winning `(family, market)` entry respecting:
        // 1. Per-family concurrency cap.
        // 2. Anti-monopoly fairness across markets (a permanently busy market
        //    with > MARKET_MONOPOLY_LEAD more dispatches than another pending
        //    market yields unless NearProfit tier 0).
        // 3. Effective tier (with aging) -> family/market in-flight ->
        //    market served -> family served -> rank desc -> FIFO seq.
        let families: Vec<DexFamily> = self.families.keys().copied().collect();
        let mut eligible: Vec<(DexFamily, MarketPairKey, HeapEntry)> = Vec::new();
        for family in families {
            let can_family = self
                .families
                .get(&family)
                .is_some_and(|state| state.in_flight < self.per_family_cap);
            if !can_family {
                continue;
            }
            let market_keys: Vec<MarketPairKey> = self
                .families
                .get(&family)
                .map(|state| state.market_heaps.keys().copied().collect())
                .unwrap_or_default();
            for market in market_keys {
                if let Some(top) = self.valid_top_for_market(family, market) {
                    eligible.push((family, market, top));
                }
            }
        }
        let min_pending_market_served = eligible
            .iter()
            .map(|(_, market, _)| self.markets.get(market).map_or(0, |m| m.served))
            .min()
            .unwrap_or(0);

        // Phase 18: enforce the reserved 3-hop fair budget (default 30% when
        // pending eligible 3-hop work exists). A starved hop class gets priority
        // over normal-tier 2-hop work without ever bypassing TIER_NEAR_PROFIT_REFRESH,
        // per-family concurrency caps, TTL, or exact revision checks.
        let reserve_3hop_pct = 100u64.saturating_sub(self.budget_2hop_pct);
        // Phase 21 P1-5: judge the hop share over the recent sliding
        // window once it has enough samples; lifetime cumulative share
        // (the fallback before that) can never un-starve a hop class.
        let three_hop_under_budget = if self.dispatch_hop_window.len() >= 32 {
            let three_count = self
                .dispatch_hop_window
                .iter()
                .filter(|hop| **hop == 1)
                .count() as u64;
            (three_count.saturating_mul(100) / self.dispatch_hop_window.len().max(1) as u64)
                < reserve_3hop_pct
        } else {
            self.dispatched_total > 0
                && (self.dispatched_3hop.saturating_mul(100) / self.dispatched_total.max(1))
                    < reserve_3hop_pct
        };
        let has_eligible_3hop = eligible.iter().any(|(_, _, top)| {
            self.pending
                .get(&top.route_index)
                .is_some_and(|p| p.task.candidate.route_hops.len() >= 3)
        });
        let prefer_3hop = three_hop_under_budget && has_eligible_3hop;

        let mut best: Option<(DexFamily, MarketPairKey, HeapEntry, DispatchScore)> = None;
        for (family, market, top) in eligible {
            let Some(state) = self.families.get(&family) else {
                continue;
            };
            let Some(pending) = self.pending.get(&top.route_index) else {
                continue;
            };
            let market_stats = self.markets.get(&market);
            let market_served = market_stats.map_or(0, |m| m.served);
            let market_in_flight = market_stats.map_or(0, |m| m.in_flight);
            let effective_tier = self.effective_tier(pending.tier, pending.enqueued_at, now);
            let is_three_hop = pending.task.candidate.route_hops.len() >= 3;
            let hop_budget_penalty =
                u8::from(prefer_3hop && !is_three_hop && effective_tier > TIER_NEAR_PROFIT_REFRESH);
            let monopoly_excess = u8::from(
                effective_tier > TIER_NEAR_PROFIT_REFRESH
                    && market_served
                        >= min_pending_market_served.saturating_add(MARKET_MONOPOLY_LEAD),
            );
            let failure_penalty = self
                .route_failure_penalties
                .get(&top.route_index)
                .copied()
                .unwrap_or(0);
            let score: DispatchScore = (
                hop_budget_penalty.saturating_add(monopoly_excess),
                effective_tier,
                failure_penalty,
                Reverse(top.rank_bucket),
                state.in_flight,
                market_in_flight,
                market_served,
                state.served,
                state.first_seen_order,
                top.seq,
            );
            if best
                .as_ref()
                .is_none_or(|(_, _, _, current)| score < *current)
            {
                best = Some((family, market, top, score));
            }
        }
        let Some((family, market, top, _)) = best else {
            return PopOutcome::Empty;
        };
        // Pop the winning heap entry and take its payload.
        if let Some(heap) = self
            .families
            .get_mut(&family)
            .and_then(|state| state.market_heaps.get_mut(&market))
        {
            heap.pop();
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
        let is_three_hop = pending.task.candidate.route_hops.len() >= 3;
        if is_three_hop {
            push_sample(&mut self.scheduler_wait_3hop_samples_us, scheduler_wait_us);
        } else {
            push_sample(&mut self.scheduler_wait_2hop_samples_us, scheduler_wait_us);
        }
        if let Some(tier_samples) = self
            .scheduler_wait_by_tier_us
            .get_mut(usize::from(pending.tier))
        {
            push_sample(tier_samples, scheduler_wait_us);
        }
        let mut task = pending.task;
        task.scheduler_wait_us = scheduler_wait_us;
        if let Some(state) = self.families.get_mut(&family) {
            state.in_flight = state.in_flight.saturating_add(1);
            state.served = state.served.saturating_add(1);
        }
        let market_entry = self.markets.entry(market).or_default();
        market_entry.in_flight = market_entry.in_flight.saturating_add(1);
        market_entry.served = market_entry.served.saturating_add(1);
        self.in_flight_total = self.in_flight_total.saturating_add(1);
        self.dispatched_total = self.dispatched_total.saturating_add(1);
        self.dispatch_hop_window.push_back(u8::from(is_three_hop));
        if self.dispatch_hop_window.len() > DISPATCH_HOP_WINDOW_CAP {
            self.dispatch_hop_window.pop_front();
        }
        if is_three_hop {
            self.dispatched_3hop = self.dispatched_3hop.saturating_add(1);
            let total = self.dispatched_total.max(1);
            let share_3hop = self.dispatched_3hop.saturating_mul(100) / total;
            if share_3hop > 100u64.saturating_sub(self.budget_2hop_pct) {
                self.borrowed_3hop = self.borrowed_3hop.saturating_add(1);
            }
        } else {
            self.dispatched_2hop = self.dispatched_2hop.saturating_add(1);
            let total = self.dispatched_total.max(1);
            let share_2hop = self.dispatched_2hop.saturating_mul(100) / total;
            if share_2hop > self.budget_2hop_pct {
                self.borrowed_2hop = self.borrowed_2hop.saturating_add(1);
            }
        }
        PopOutcome::Dispatched(Box::new(SchedulerDispatch {
            task,
            family,
            market,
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
        // Phase 21 P1-5: undo every counter pop_next incremented, not only
        // in-flight/market-served. Family served, dispatched totals, and
        // the sliding hop window previously leaked on every Full requeue.
        let is_three_hop = dispatch.task.candidate.route_hops.len() >= 3;
        if let Some(state) = self.families.get_mut(&dispatch.family) {
            state.in_flight = state.in_flight.saturating_sub(1);
            state.served = state.served.saturating_sub(1);
        }
        if let Some(market_stats) = self.markets.get_mut(&dispatch.market) {
            market_stats.in_flight = market_stats.in_flight.saturating_sub(1);
            market_stats.served = market_stats.served.saturating_sub(1);
        }
        self.in_flight_total = self.in_flight_total.saturating_sub(1);
        self.dispatched_total = self.dispatched_total.saturating_sub(1);
        if is_three_hop {
            self.dispatched_3hop = self.dispatched_3hop.saturating_sub(1);
        } else {
            self.dispatched_2hop = self.dispatched_2hop.saturating_sub(1);
        }
        if self
            .dispatch_hop_window
            .back()
            .copied()
            .is_some_and(|hop| hop == u8::from(is_three_hop))
        {
            self.dispatch_hop_window.pop_back();
        }
        let generation = {
            let gen = self.generations.entry(route_index).or_insert(0);
            *gen = gen.saturating_add(1);
            *gen
        };
        let family = dispatch.family;
        let market = dispatch.market;
        let failure_penalty = self
            .route_failure_penalties
            .get(&route_index)
            .copied()
            .unwrap_or(0);
        if let Some(state) = self.families.get_mut(&family) {
            state
                .market_heaps
                .entry(market)
                .or_default()
                .push(Reverse(HeapEntry {
                    tier: dispatch.tier,
                    failure_penalty,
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
        let placeholder_market = MarketPairKey {
            mint_a: Pubkey::default(),
            mint_b: Pubkey::default(),
        };
        self.record_completion_classified(
            family,
            placeholder_market,
            execution_us,
            queue_wait_us,
            false,
        );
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
        market: MarketPairKey,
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
            if let Some(market_stats) = self.markets.get_mut(&market) {
                market_stats.in_flight = market_stats.in_flight.saturating_sub(1);
                market_stats.fast_reject_total = market_stats.fast_reject_total.saturating_add(1);
            }
            self.in_flight_total = self.in_flight_total.saturating_sub(1);
            return;
        }
        push_sample(&mut self.execution_samples_us, execution_us);
        if let Some(state) = self.families.get_mut(&family) {
            state.in_flight = state.in_flight.saturating_sub(1);
            push_sample(&mut state.execution_samples_us, execution_us);
        }
        if let Some(market_stats) = self.markets.get_mut(&market) {
            market_stats.in_flight = market_stats.in_flight.saturating_sub(1);
            market_stats.exact_completed = market_stats.exact_completed.saturating_add(1);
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
    pub(super) fn note_dispatch_abandoned(&mut self, family: DexFamily, market: MarketPairKey) {
        if let Some(state) = self.families.get_mut(&family) {
            state.in_flight = state.in_flight.saturating_sub(1);
        }
        if let Some(market_stats) = self.markets.get_mut(&market) {
            market_stats.in_flight = market_stats.in_flight.saturating_sub(1);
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
        let per_market: serde_json::Map<String, Value> = self
            .markets
            .iter()
            .map(|(market, stats)| {
                let label =
                    super::super::curated::market_label_for_pair(market.mint_a, market.mint_b)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("{}:{}", market.mint_a, market.mint_b));
                (
                    label,
                    serde_json::json!({
                        "mint_a": market.mint_a.to_string(),
                        "mint_b": market.mint_b.to_string(),
                        "dispatched": stats.served,
                        "in_flight": stats.in_flight,
                        "exact_completed": stats.exact_completed,
                        "fast_reject_total": stats.fast_reject_total,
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
            "dispatch_hop_window_len": self.dispatch_hop_window.len(),
            "dispatch_hop_window_3hop": self
                .dispatch_hop_window
                .iter()
                .filter(|hop| **hop == 1)
                .count(),
            "coalesced_total": self.coalesced_total,
            "full_total": self.full_total,
            "expired_total": self.expired_total,
            "obsolete_total": self.obsolete_total,
            "scheduler_wait_p50_us": self.scheduler_wait_percentile_us(50),
            "scheduler_wait_p95_us": self.scheduler_wait_percentile_us(95),
            "scheduler_wait_p99_us": self.scheduler_wait_percentile_us(99),
            "evicted_expired_total": self.evicted_expired_total,
            "penalized_routes_count": self.route_failure_penalties.len(),
            "scheduler_wait_by_hop_us": {
                "2_hop": {
                    "p50": latency_percentile_us(&self.scheduler_wait_2hop_samples_us, 50),
                    "p95": latency_percentile_us(&self.scheduler_wait_2hop_samples_us, 95),
                    "p99": latency_percentile_us(&self.scheduler_wait_2hop_samples_us, 99),
                },
                "3_hop": {
                    "p50": latency_percentile_us(&self.scheduler_wait_3hop_samples_us, 50),
                    "p95": latency_percentile_us(&self.scheduler_wait_3hop_samples_us, 95),
                    "p99": latency_percentile_us(&self.scheduler_wait_3hop_samples_us, 99),
                },
            },
            "scheduler_wait_by_tier_us": {
                "tier_0_near_profit": {
                    "p50": latency_percentile_us(&self.scheduler_wait_by_tier_us[0], 50),
                    "p95": latency_percentile_us(&self.scheduler_wait_by_tier_us[0], 95),
                    "p99": latency_percentile_us(&self.scheduler_wait_by_tier_us[0], 99),
                },
                "tier_1_ws_triggered": {
                    "p50": latency_percentile_us(&self.scheduler_wait_by_tier_us[1], 50),
                    "p95": latency_percentile_us(&self.scheduler_wait_by_tier_us[1], 95),
                    "p99": latency_percentile_us(&self.scheduler_wait_by_tier_us[1], 99),
                },
                "tier_2_route_refresh": {
                    "p50": latency_percentile_us(&self.scheduler_wait_by_tier_us[2], 50),
                    "p95": latency_percentile_us(&self.scheduler_wait_by_tier_us[2], 95),
                    "p99": latency_percentile_us(&self.scheduler_wait_by_tier_us[2], 99),
                },
                "tier_3_first_quote": {
                    "p50": latency_percentile_us(&self.scheduler_wait_by_tier_us[3], 50),
                    "p95": latency_percentile_us(&self.scheduler_wait_by_tier_us[3], 95),
                    "p99": latency_percentile_us(&self.scheduler_wait_by_tier_us[3], 99),
                },
            },
            "scheduler_budget_by_hop_count": {
                "2_hop_pct": self.budget_2hop_pct,
                "3_hop_pct": 100u64.saturating_sub(self.budget_2hop_pct),
            },
            "scheduler_enqueued_by_hop_count": {
                "2_hop": self.enqueued_2hop,
                "3_hop": self.enqueued_3hop,
            },
            "scheduler_consumed_by_hop_count": {
                "2_hop": self.dispatched_2hop,
                "3_hop": self.dispatched_3hop,
            },
            "scheduler_borrowed_capacity_by_hop_count": {
                "2_hop": self.borrowed_2hop,
                "3_hop": self.borrowed_3hop,
            },
            "execution_p50_us": self.execution_percentile_us(50),
            "execution_p95_us": self.execution_percentile_us(95),
            "execution_p99_us": self.execution_percentile_us(99),
            "fast_reject_total": self.fast_reject_total,
            "fast_reject_p50_us": self.fast_reject_percentile_us(50),
            "fast_reject_p95_us": self.fast_reject_percentile_us(95),
            "fast_reject_p99_us": self.fast_reject_percentile_us(99),
            "per_family": per_family,
            "per_market": per_market,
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
            scheduler.record_completion_classified(
                family,
                MarketPairKey {
                    mint_a: Pubkey::default(),
                    mint_b: Pubkey::default(),
                },
                800_000,
                10,
                false,
            );
        }
        // A burst of microsecond fast-rejects must not enter the genuine
        // percentiles nor grow the AIMD window via the fast streak.
        let window_after_genuine = scheduler.window();
        for _ in 0..64 {
            scheduler.in_flight_total = scheduler.in_flight_total.saturating_add(1);
            scheduler.record_completion_classified(
                family,
                MarketPairKey {
                    mint_a: Pubkey::default(),
                    mint_b: Pubkey::default(),
                },
                44,
                10,
                true,
            );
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

    #[test]
    fn busy_market_cannot_monopolize_same_family_and_coalesce_preserves_aging() {
        let mut scheduler = QuoteScheduler::new(128, Duration::from_secs(60), 16, 4);
        let t0 = Instant::now();
        let wsol = arb_pool_filter::majors::WSOL.mint;
        let usdc = arb_pool_filter::majors::USDC.mint;
        let pump = arb_pool_filter::majors::PUMP.mint;

        let mut busy_cand = candidate("Meteora-DLMM", "Meteora-DLMM", 1_000_000);
        busy_cand.loan_mint = wsol;
        busy_cand.mid_mint = usdc;

        let mut starved_cand = candidate("Meteora-DLMM", "Meteora-DLMM", 10);
        starved_cand.loan_mint = wsol;
        starved_cand.mid_mint = pump;

        // Route 1 (WSOL/PUMP) enters at FirstQuote; Route 0 (SOL/USDC) is
        // repeatedly re-triggered at WS_TRIGGERED and dispatched twice
        // (`MARKET_MONOPOLY_LEAD = 2`).
        scheduler.enqueue(
            task(1, 10, starved_cand.clone()),
            TIER_FIRST_QUOTE,
            4,
            0,
            t0,
        );
        let revisions = vec![10u64; 2];
        let empty = HashSet::new();
        for rev in 1..=2 {
            let b_task = task(0, 10, busy_cand.clone());
            scheduler.enqueue(b_task, TIER_WS_TRIGGERED, 20, rev, t0);
            match scheduler.pop_next(t0, &revisions, &empty) {
                PopOutcome::Dispatched(d) => {
                    assert_eq!(d.task.route_index, 0);
                    scheduler.record_completion_classified(d.family, d.market, 500_000, 10, false);
                }
                _ => panic!("expected busy route dispatch on iteration {rev}"),
            }
        }
        // Coalesce Route 1 at t0 + 4s; its aging clock must NOT reset to t0 + 4s.
        scheduler.enqueue(
            task(1, 10, starved_cand),
            TIER_FIRST_QUOTE,
            4,
            50,
            t0 + Duration::from_secs(4),
        );
        // Enqueue Route 0 again at WS_TRIGGERED; because Route 0 already leads
        // by >= MARKET_MONOPOLY_LEAD (2 >= 0 + 2), Route 1 must dispatch next!
        scheduler.enqueue(
            task(0, 10, busy_cand),
            TIER_WS_TRIGGERED,
            20,
            60,
            t0 + Duration::from_secs(6),
        );
        match scheduler.pop_next(t0 + Duration::from_secs(6), &revisions, &empty) {
            PopOutcome::Dispatched(d) => {
                assert_eq!(
                    d.task.route_index, 1,
                    "starved market must beat monopolizing busy market"
                );
                // Waited since t0 (6s), NOT since coalesce time (t0 + 4s = 2s)!
                assert!(d.task.scheduler_wait_us >= 5_500_000);
            }
            _ => panic!("expected starved route 1 dispatch"),
        }
    }

    #[test]
    fn phase18_three_hop_fair_budget_prevents_starvation() {
        let mut scheduler = QuoteScheduler::new(4, Duration::from_secs(60), 2, 4);
        let t0 = Instant::now();
        let wsol = Pubkey::new_unique();
        let usdc = Pubkey::new_unique();

        let mut two_hop = candidate("Raydium-CLMM", "Meteora-DLMM", 10);
        two_hop.loan_mint = wsol;
        two_hop.mid_mint = usdc;

        let mut three_hop = candidate("Raydium-CLMM", "Meteora-DLMM", 10);
        three_hop.loan_mint = wsol;
        three_hop.mid_mint = usdc;
        let jup = Pubkey::new_unique();
        three_hop.route_hops = vec![
            RouteHop {
                pool: Pubkey::new_unique(),
                direction: LegDirection {
                    swap_for_y: SwapForY::X_TO_Y,
                    input_mint: wsol,
                    output_mint: usdc,
                },
            },
            RouteHop {
                pool: Pubkey::new_unique(),
                direction: LegDirection {
                    swap_for_y: SwapForY::X_TO_Y,
                    input_mint: usdc,
                    output_mint: jup,
                },
            },
            RouteHop {
                pool: Pubkey::new_unique(),
                direction: LegDirection {
                    swap_for_y: SwapForY::Y_TO_X,
                    input_mint: jup,
                    output_mint: wsol,
                },
            },
        ];
        three_hop.route_dexes.push("Raydium-CPMM");

        let revisions = vec![10u64; 2];
        let empty = HashSet::new();
        // Dispatch one 2-hop first so 3-hop share is 0% (< 30% reserved budget).
        scheduler.enqueue(task(0, 10, two_hop.clone()), TIER_WS_TRIGGERED, 10, 1, t0);
        match scheduler.pop_next(t0, &revisions, &empty) {
            PopOutcome::Dispatched(d) => {
                assert_eq!(d.task.route_index, 0);
                scheduler.record_completion_classified(d.family, d.market, 100_000, 10, false);
            }
            _ => panic!("expected initial 2-hop dispatch"),
        }

        // Now enqueue both a higher-rank 2-hop and a lower-rank 3-hop at the same tier.
        scheduler.enqueue(task(0, 10, two_hop), TIER_WS_TRIGGERED, 10, 2, t0);
        scheduler.enqueue(task(1, 10, three_hop), TIER_WS_TRIGGERED, 10, 3, t0);
        match scheduler.pop_next(t0, &revisions, &empty) {
            PopOutcome::Dispatched(d) => {
                assert_eq!(
                    d.task.route_index, 1,
                    "starved 3-hop route must be prioritized under 30% fair budget"
                );
            }
            _ => panic!("expected 3-hop dispatch under fair budget"),
        }
    }

    #[test]
    fn phase19_opportunity_aware_scheduler_evicts_expired_and_deprioritizes_failing_routes() {
        let mut scheduler = QuoteScheduler::new(8, Duration::from_secs(5), 4, 4);
        let t0 = Instant::now();
        let wsol = Pubkey::new_unique();
        let usdc = Pubkey::new_unique();

        let mut failing_cand = candidate("Raydium-CLMM", "Meteora-DLMM", 100);
        failing_cand.loan_mint = wsol;
        failing_cand.mid_mint = usdc;

        let mut healthy_cand = candidate("Raydium-CLMM", "Meteora-DLMM", 100);
        healthy_cand.loan_mint = wsol;
        healthy_cand.mid_mint = usdc;

        let mut old_cand = candidate("Raydium-CLMM", "Meteora-DLMM", 50);
        old_cand.loan_mint = wsol;
        old_cand.mid_mint = usdc;

        let revisions = vec![1u64; 3];
        let empty = HashSet::new();

        // Mark route 0 as repeatedly failing (e.g. missing_after_recovery).
        scheduler.note_route_failure_penalty(0);
        scheduler.note_route_failure_penalty(0);
        // Enqueue route 0 (failing) and route 1 (healthy) at same tier & rank.
        scheduler.enqueue(task(0, 1, failing_cand), TIER_WS_TRIGGERED, 7, 1, t0);
        scheduler.enqueue(task(1, 1, healthy_cand), TIER_WS_TRIGGERED, 7, 2, t0);
        // Healthy route must dispatch BEFORE failing route!
        match scheduler.pop_next(t0, &revisions, &empty) {
            PopOutcome::Dispatched(d) => assert_eq!(d.task.route_index, 1),
            _ => panic!("expected healthy route 1 to dispatch first"),
        }
        // Clearing penalty restores route 0 eligibility.
        scheduler.clear_route_failure_penalty(0);
        // Proactive sweep evicts expired entries before dispatch.
        scheduler.enqueue(task(2, 1, old_cand), TIER_FIRST_QUOTE, 6, 3, t0);
        let evicted = scheduler.sweep_expired(t0 + Duration::from_secs(6));
        assert!(evicted.contains(&0));
        assert!(evicted.contains(&2));
        assert_eq!(scheduler.pending_count(), 0);
        let summary = scheduler.summary();
        assert_eq!(summary["evicted_expired_total"], 2);
        assert!(summary["scheduler_wait_by_hop_us"]["2_hop"]["p50"].is_number());
        assert!(summary["scheduler_wait_by_tier_us"]["tier_1_ws_triggered"]["p50"].is_number());
    }

    #[test]
    fn phase21_requeue_restores_dispatch_counters_and_penalty_refreshes_heap() {
        let mut scheduler = QuoteScheduler::new(8, Duration::from_secs(60), 4, 4);
        let t0 = Instant::now();
        let wsol = Pubkey::new_unique();
        let usdc = Pubkey::new_unique();
        let mut cand = candidate("Raydium-CLMM", "Meteora-DLMM", 100);
        cand.loan_mint = wsol;
        cand.mid_mint = usdc;
        let revisions = vec![1u64; 2];
        let empty = HashSet::new();

        scheduler.enqueue(task(0, 1, cand.clone()), TIER_WS_TRIGGERED, 7, 1, t0);
        let dispatch = match scheduler.pop_next(t0, &revisions, &empty) {
            PopOutcome::Dispatched(d) => d,
            _ => panic!("expected dispatch"),
        };
        assert_eq!(scheduler.summary()["dispatched_total"], 1);
        assert_eq!(scheduler.summary()["dispatch_hop_window_len"], 1);
        scheduler.requeue(*dispatch);
        let summary = scheduler.summary();
        assert_eq!(summary["dispatched_total"], 0);
        assert_eq!(summary["dispatch_hop_window_len"], 0);
        assert_eq!(summary["dispatch_hop_window_3hop"], 0);
        assert_eq!(scheduler.pending_count(), 1);

        // Penalty note on a pending route refreshes its heap entry
        // (generation bump) so the live penalty reaches dispatch scoring.
        let generation_before = scheduler.generations.get(&0).copied().unwrap_or(0);
        scheduler.note_route_failure_penalty(0);
        assert_eq!(scheduler.summary()["penalized_routes_count"], 1);
        assert!(
            scheduler.generations.get(&0).copied().unwrap_or(0) > generation_before,
            "penalty change must refresh the pending heap entry"
        );
        // A fresh enqueue decays the penalty (route inputs changed).
        scheduler.enqueue(task(0, 1, cand), TIER_WS_TRIGGERED, 7, 2, t0);
        assert_eq!(scheduler.summary()["penalized_routes_count"], 0);
    }
}
