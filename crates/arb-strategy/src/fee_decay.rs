//! DW-B DLMM fee-decay scheduling (shadow-only, EXPERIMENTAL).
//!
//! Source of truth: `docs/knowledge/protocols/meteora-dlmm/04-dynamic-fees.md`
//! (`update_references` step rule + `compute_variable_fee` +
//! `get_total_fee`, verified in pinned `commons` rev `1532e54`) and the
//! scheduling model in solana-info `docs/DLMM-FEE-DECAY-RESEARCH.md`
//! (2026-12-24). DLMM volatility decays LAZILY on the next on-chain
//! interaction, so no account-write event fires when the fee drops; the
//! fee-in-time function is a 3-level step function of the on-chain
//! periods, and only `last_update + filter_period` /
//! `+ decay_period` boundaries can matter.
//!
//! STRICT BOUNDARY: everything here is a *scheduling projection* used to
//! decide when a fresh requote is worth attempting. Projected fees are
//! never quoted and never admitted as profit. The only authoritative fee
//! is a fresh same-snapshot requote through the DLMM adapter at trigger
//! time (which recomputes `get_total_fee` from `commons`). No live DW-B
//! trigger evidence exists yet (carried honest gap from solana-info);
//! do not treat projections as expected profit.
//!
//! All arithmetic is checked integer arithmetic. A negative elapsed
//! (snapshot clock behind `last_update_timestamp`) rejects with `None`
//! per the KB — it is never clamped to zero.

use solana_pubkey::Pubkey;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

/// Fee-rate precision of classic DLMM (`FEE_PRECISION`).
pub const FEE_PRECISION_1E9: u128 = 1_000_000_000;
/// Classic DLMM total-fee cap (10%).
pub const DLMM_MAX_FEE_RATE_1E9: u128 = 100_000_000;
/// Denominator of the variable-fee ceiling division.
pub const VARIABLE_FEE_DENOMINATOR: u128 = 100_000_000_000;
/// Minimum projected fee drop that justifies a watchlist entry (1 bp).
pub const MIN_FEE_DROP_1E9: u128 = 100_000;
/// Basis-points denominator used by `reduction_factor`.
pub const BASIS_POINTS: u64 = 10_000;

/// Decoded DLMM lazy-decay inputs, taken from ONE snapshot by the caller
/// (same fetch batch/slot as the quote; never mixed across slots).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DlmmDecayParams {
    /// LbPair static parameter (`base_factor`).
    pub base_factor: u32,
    /// LbPair static parameter (`bin_step`, basis points).
    pub bin_step: u32,
    /// LbPair static parameter (`base_fee_power_factor`).
    pub base_fee_power_factor: u32,
    /// Seconds before the reference starts decaying.
    pub filter_period_s: i64,
    /// Seconds after which the reference resets to zero.
    pub decay_period_s: i64,
    /// Decay applied to the accumulator, basis points of the accumulator.
    pub reduction_factor: u32,
    /// Variable-fee control; zero disables the variable fee entirely.
    pub variable_fee_control: u32,
    /// Cap on the volatility accumulator.
    pub max_volatility_accumulator: u32,
    /// Current `volatility_accumulator` from the snapshot.
    pub volatility_accumulator: u32,
    /// Current `volatility_reference` from the snapshot.
    pub volatility_reference: u32,
    /// Current `index_reference` from the snapshot.
    pub index_reference: i32,
    /// Current `active_id` from the snapshot.
    pub active_id: i32,
    /// `last_update_timestamp` (unix seconds) from the snapshot.
    pub last_update_timestamp: i64,
}

/// Which decay boundary a projection targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecayStage {
    /// `last_update + filter_period`: reference decays by `reduction_factor`.
    FilterDecay,
    /// `last_update + decay_period`: reference resets to zero.
    FullDecay,
}

/// A projected fee-drop window (scheduling heuristic, never a quote).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeeDecayWindow {
    /// Which decay boundary this window targets (filter decay or full decay).
    pub stage: DecayStage,
    /// Unix-second boundary at which the lower fee first applies.
    pub t_trigger_s: i64,
    /// Total fee rate (1e9 precision) projected at detection time.
    pub fee_now_1e9: u128,
    /// Total fee rate (1e9 precision) projected at the boundary.
    pub fee_at_trigger_1e9: u128,
}

impl DlmmDecayParams {
    /// Static parameters are only meaningful when `filter <= decay`;
    /// a corrupt/inverted pair is rejected rather than projected.
    fn periods_valid(&self) -> bool {
        self.filter_period_s >= 0
            && self.decay_period_s >= self.filter_period_s
            && self.reduction_factor <= 10_000
    }

    /// `base_factor * bin_step * 10 * 10^base_fee_power_factor` (checked).
    pub fn base_fee_rate_1e9(&self) -> Option<u128> {
        let power = 10u128.checked_pow(self.base_fee_power_factor)?;
        u128::from(self.base_factor)
            .checked_mul(u128::from(self.bin_step))?
            .checked_mul(10)?
            .checked_mul(power)
    }

    /// Volatility reference at `target_unix_s` per the documented
    /// `update_references` step rule. Returns
    /// `(volatility_reference, index_reference)` effective at the target,
    /// or `None` on negative elapsed / corrupt periods / overflow.
    pub fn decayed_reference_at(&self, target_unix_s: i64) -> Option<(u32, i32)> {
        if !self.periods_valid() {
            return None;
        }
        let elapsed = target_unix_s.checked_sub(self.last_update_timestamp)?;
        if elapsed < 0 {
            // KB: a clock behind last_update_timestamp must reject.
            return None;
        }
        if elapsed < self.filter_period_s {
            Some((self.volatility_reference, self.index_reference))
        } else if elapsed < self.decay_period_s {
            let decayed = (u64::from(self.volatility_accumulator)
                .checked_mul(u64::from(self.reduction_factor))?
                / BASIS_POINTS) as u32;
            Some((decayed, self.active_id))
        } else {
            Some((0, self.active_id))
        }
    }

    /// Projected volatility accumulator at `target_unix_s`:
    /// `min(decayed_reference + |index_ref - active| * 10_000, max_acc)`.
    pub fn projected_volatility_accumulator(&self, target_unix_s: i64) -> Option<u32> {
        let (reference, index_reference) = self.decayed_reference_at(target_unix_s)?;
        let distance = i64::from(index_reference)
            .checked_sub(i64::from(self.active_id))?
            .unsigned_abs();
        let raw = u64::from(reference).saturating_add(distance.checked_mul(BASIS_POINTS)?);
        Some(raw.min(u64::from(self.max_volatility_accumulator)) as u32)
    }

    /// `ceil(control * (volatility_accumulator * bin_step)^2 / 1e11)`;
    /// zero when `variable_fee_control == 0`. Checked (overflow = None).
    pub fn variable_fee_rate_1e9(&self, volatility_accumulator: u32) -> Option<u128> {
        if self.variable_fee_control == 0 {
            return Some(0);
        }
        let product = u128::from(volatility_accumulator).checked_mul(u128::from(self.bin_step))?;
        let square = product.checked_mul(product)?;
        let numerator = u128::from(self.variable_fee_control).checked_mul(square)?;
        let denom = VARIABLE_FEE_DENOMINATOR;
        Some(numerator.checked_add(denom - 1)? / denom)
    }

    /// Projected `min(base + variable, 10%)` total fee rate at a target
    /// timestamp. Scheduling projection ONLY — see module boundary.
    pub fn total_fee_rate_1e9(&self, target_unix_s: i64) -> Option<u128> {
        let base = self.base_fee_rate_1e9()?;
        let accumulator = self.projected_volatility_accumulator(target_unix_s)?;
        let variable = self.variable_fee_rate_1e9(accumulator)?;
        Some(base.saturating_add(variable).min(DLMM_MAX_FEE_RATE_1E9))
    }

    /// Earliest future boundary at which the projected total fee drops
    /// by at least `min_drop_1e9` (default [`MIN_FEE_DROP_1E9`] = 1 bp).
    /// `None` when the variable fee is disabled, the accumulator is
    /// already zero, inputs are corrupt, or no boundary qualifies.
    pub fn earliest_decay_window(
        &self,
        now_unix_s: i64,
        min_drop_1e9: u128,
    ) -> Option<FeeDecayWindow> {
        if !self.periods_valid()
            || self.variable_fee_control == 0
            || self.volatility_accumulator == 0
        {
            return None;
        }
        let fee_now = self.total_fee_rate_1e9(now_unix_s)?;
        let t_filter = self
            .last_update_timestamp
            .checked_add(self.filter_period_s)?;
        if t_filter > now_unix_s {
            let fee_filter = self.total_fee_rate_1e9(t_filter)?;
            if fee_now.saturating_sub(fee_filter) >= min_drop_1e9 {
                return Some(FeeDecayWindow {
                    stage: DecayStage::FilterDecay,
                    t_trigger_s: t_filter,
                    fee_now_1e9: fee_now,
                    fee_at_trigger_1e9: fee_filter,
                });
            }
        }
        let t_decay = self
            .last_update_timestamp
            .checked_add(self.decay_period_s)?;
        if t_decay > now_unix_s {
            let fee_decay = self.total_fee_rate_1e9(t_decay)?;
            if fee_now.saturating_sub(fee_decay) >= min_drop_1e9 {
                return Some(FeeDecayWindow {
                    stage: DecayStage::FullDecay,
                    t_trigger_s: t_decay,
                    fee_now_1e9: fee_now,
                    fee_at_trigger_1e9: fee_decay,
                });
            }
        }
        None
    }
}

/// DW-B candidate admission (all conditions from the research model):
/// positive gross edge today, non-positive net today, a live variable
/// fee, a >= 1 bp projected drop, and projected net at trigger covering
/// `max(min_tip, 2 * fixed_costs)`. Amounts are loan-mint raw units;
/// overflow in `2 * fixed` rejects.
#[allow(clippy::too_many_arguments)]
pub fn decay_candidate_eligible(
    gross_edge_now_raw: i128,
    net_now_raw: i128,
    projected_net_at_trigger_raw: i128,
    min_tip_raw: i128,
    fixed_costs_raw: i128,
    variable_fee_control: u32,
    window: &FeeDecayWindow,
) -> bool {
    if variable_fee_control == 0 || gross_edge_now_raw <= 0 || net_now_raw > 0 {
        return false;
    }
    if window.fee_now_1e9.saturating_sub(window.fee_at_trigger_1e9) < MIN_FEE_DROP_1E9 {
        return false;
    }
    let Some(two_fixed) = fixed_costs_raw.checked_mul(2) else {
        return false;
    };
    projected_net_at_trigger_raw >= min_tip_raw.max(two_fixed)
}

/// One shadow-watchlisted DW-B candidate. Projections are scheduling
/// inputs only; pools are held unchanged by assumption until the
/// mandatory fresh requote at trigger time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecayWatchCandidate {
    /// Stable identifier of the watched arbitrage cycle; the watchlist deduplication key.
    pub cycle_id: String,
    /// Human-readable pool path of the watched cycle.
    pub cycle_path: String,
    /// The DLMM pool whose fee is expected to decay.
    pub dlmm_pool: Pubkey,
    /// Every pool in the cycle; an update to ANY leg evicts.
    pub leg_pools: Vec<Pubkey>,
    /// Unix-second time the candidate was detected and enqueued.
    pub t_detected_s: i64,
    /// Unix-second decay boundary at which the lower projected fee first applies.
    pub t_trigger_s: i64,
    /// Millisecond fire time (typically a small transport lead before
    /// `t_trigger_s`); never a fee-model assumption.
    pub t_fire_ms: i64,
    /// Decay boundary being watched for this candidate.
    pub stage: DecayStage,
    /// Total DLMM fee rate (1e9 precision) projected at detection time.
    pub fee_now_1e9: u128,
    /// Total DLMM fee rate (1e9 precision) projected at `t_trigger_s`.
    pub fee_at_trigger_1e9: u128,
    /// Projected loan size in raw loan-mint units at trigger time.
    pub projected_loan_raw: u64,
    /// Projected gross profit in raw loan-mint units at trigger time (scheduling projection, not a quote).
    pub projected_gross_raw: i128,
    /// Projected net profit in raw loan-mint units at trigger time (scheduling projection, not a quote).
    pub projected_net_raw: i128,
    /// Assigned by [`ShadowWatchlist::enqueue`] (generation guard).
    pub generation: u64,
}

/// Integer telemetry counters for the shadow watchlist.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecayTelemetry {
    /// Candidates ever enqueued as new cycle ids.
    pub detected: u64,
    /// Candidates evicted before their trigger time.
    pub evicted_before_trigger: u64,
    /// Candidates that reached their trigger time.
    pub triggered: u64,
}

/// Min-heap shadow watchlist keyed by `t_fire_ms`, deduplicated by
/// `cycle_id` with lazy generation checks (superseded heap entries are
/// skipped on pop). Pure data structure: no clock, no I/O, no requote.
#[derive(Debug, Default)]
pub struct ShadowWatchlist {
    heap: BinaryHeap<Reverse<(i64, u64, String)>>,
    active: BTreeMap<String, DecayWatchCandidate>,
    next_generation: u64,
    telemetry: DecayTelemetry,
}

impl ShadowWatchlist {
    /// Empty watchlist with zeroed telemetry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of currently active (not yet triggered or evicted) candidates.
    pub fn len(&self) -> usize {
        self.active.len()
    }

    /// Whether no candidate is currently active.
    pub fn is_empty(&self) -> bool {
        self.active.is_empty()
    }

    /// Snapshot of the integer telemetry counters.
    pub fn telemetry(&self) -> DecayTelemetry {
        self.telemetry
    }

    /// Insert or supersede a candidate. Re-enqueueing an existing
    /// `cycle_id` replaces it (new generation) without double-counting
    /// `detected`.
    pub fn enqueue(&mut self, mut candidate: DecayWatchCandidate) {
        let is_new = !self.active.contains_key(&candidate.cycle_id);
        self.next_generation = self.next_generation.wrapping_add(1);
        candidate.generation = self.next_generation;
        let key = (
            candidate.t_fire_ms,
            candidate.generation,
            candidate.cycle_id.clone(),
        );
        self.active.insert(candidate.cycle_id.clone(), candidate);
        self.heap.push(Reverse(key));
        if is_new {
            self.telemetry.detected = self.telemetry.detected.saturating_add(1);
        }
    }

    /// Evict one watched cycle (e.g. its spread closed). Returns true
    /// when a live candidate was removed.
    pub fn evict(&mut self, cycle_id: &str) -> bool {
        if self.active.remove(cycle_id).is_some() {
            self.telemetry.evicted_before_trigger =
                self.telemetry.evicted_before_trigger.saturating_add(1);
            true
        } else {
            false
        }
    }

    /// Evict every candidate touching any of `updated_pools` (any leg,
    /// including the DLMM leg itself). Returns the eviction count.
    pub fn evict_pools(&mut self, updated_pools: &[Pubkey]) -> usize {
        if updated_pools.is_empty() || self.active.is_empty() {
            return 0;
        }
        let touched: BTreeSet<Pubkey> = updated_pools.iter().copied().collect();
        let ids: Vec<String> = self
            .active
            .values()
            .filter(|c| {
                touched.contains(&c.dlmm_pool) || c.leg_pools.iter().any(|p| touched.contains(p))
            })
            .map(|c| c.cycle_id.clone())
            .collect();
        ids.iter().filter(|id| self.evict(id)).count()
    }

    /// Pop all due candidates (`t_fire_ms <= now_ms`), skipping entries
    /// that were evicted or superseded since enqueue.
    pub fn pop_due(&mut self, now_ms: i64) -> Vec<DecayWatchCandidate> {
        let mut due = Vec::new();
        loop {
            let is_due = self
                .heap
                .peek()
                .map(|Reverse((t_fire_ms, _, _))| *t_fire_ms <= now_ms)
                .unwrap_or(false);
            if !is_due {
                break;
            }
            let Some(Reverse((_, generation, cycle_id))) = self.heap.pop() else {
                break;
            };
            if self
                .active
                .get(&cycle_id)
                .map(|cur| cur.generation == generation)
                .unwrap_or(false)
            {
                if let Some(candidate) = self.active.remove(&cycle_id) {
                    due.push(candidate);
                }
            }
        }
        due
    }

    /// Record that a popped candidate reached its trigger (the caller
    /// owns the mandatory fresh requote and any logging).
    pub fn record_trigger(&mut self) {
        self.telemetry.triggered = self.telemetry.triggered.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_params() -> DlmmDecayParams {
        DlmmDecayParams {
            base_factor: 1_000,
            bin_step: 10,
            base_fee_power_factor: 0,
            filter_period_s: 30,
            decay_period_s: 600,
            reduction_factor: 5_000,
            variable_fee_control: 40_000,
            max_volatility_accumulator: 350_000,
            volatility_accumulator: 200_000,
            volatility_reference: 150_000,
            index_reference: 0,
            active_id: 0,
            last_update_timestamp: 1_000,
        }
    }

    #[test]
    fn kb_synthetic_base_and_variable_fees() {
        // KB 04 worked examples: 10_000 * 25 * 10 * 10^0 = 2_500_000.
        let mut p = sample_params();
        p.base_factor = 10_000;
        p.bin_step = 25;
        assert_eq!(p.base_fee_rate_1e9(), Some(2_500_000));
        // acc 10_000, bin_step 25, control 40_000 -> ceil = 25_000.
        assert_eq!(p.variable_fee_rate_1e9(10_000), Some(25_000));
        // Control zero disables the variable fee entirely.
        p.variable_fee_control = 0;
        assert_eq!(p.variable_fee_rate_1e9(10_000), Some(0));
    }

    #[test]
    fn decay_matches_all_three_regimes() {
        let p = sample_params();
        // Regime 1 (elapsed 10 < filter 30): reference kept.
        assert_eq!(p.decayed_reference_at(1_010), Some((150_000, 0)));
        // Regime 2 (30 <= 50 < 600): 200_000 * 5_000 / 10_000 = 100_000,
        // index reference resets to the active bin.
        assert_eq!(p.decayed_reference_at(1_050), Some((100_000, 0)));
        // Regime 3 (elapsed 700 >= decay 600): reference resets to zero.
        assert_eq!(p.decayed_reference_at(1_700), Some((0, 0)));
        // Fees strictly decrease across regimes; regime 3 is pure base.
        let base = p.base_fee_rate_1e9().expect("base");
        let f1 = p.total_fee_rate_1e9(1_010).expect("f1");
        let f2 = p.total_fee_rate_1e9(1_050).expect("f2");
        let f3 = p.total_fee_rate_1e9(1_700).expect("f3");
        assert!(f2 < f1 && f3 < f2);
        assert_eq!(f3, base);
    }

    #[test]
    fn distance_from_reference_feeds_pre_decay_accumulator() {
        let mut p = sample_params();
        p.active_id = 5;
        p.index_reference = 0;
        // Before the filter boundary the index reference is kept, so the
        // projected accumulator includes |0 - 5| * 10_000 = 50_000.
        assert_eq!(p.projected_volatility_accumulator(1_010), Some(200_000));
        // At/after the filter boundary the index resets to active: the
        // distance term vanishes (KB step rule).
        assert_eq!(p.projected_volatility_accumulator(1_050), Some(100_000));
    }

    #[test]
    fn negative_elapsed_and_corrupt_inputs_reject() {
        let p = sample_params();
        // Clock behind last_update_timestamp: reject, never clamp.
        assert_eq!(p.decayed_reference_at(999), None);
        assert_eq!(p.total_fee_rate_1e9(999), None);
        // Inverted periods reject.
        let mut bad = p;
        bad.decay_period_s = 10;
        assert_eq!(bad.decayed_reference_at(1_010), None);
        assert_eq!(bad.earliest_decay_window(1_010, MIN_FEE_DROP_1E9), None);
        // Absurd power factor overflows checked: reject.
        let mut bad = p;
        bad.base_fee_power_factor = u32::MAX;
        assert_eq!(bad.base_fee_rate_1e9(), None);
        // Variable-fee overflow rejects instead of wrapping.
        let mut bad = p;
        bad.variable_fee_control = u32::MAX;
        bad.bin_step = u32::MAX;
        assert_eq!(bad.variable_fee_rate_1e9(u32::MAX), None);
    }

    #[test]
    fn earliest_window_prefers_filter_boundary_then_full_decay() {
        let p = sample_params();
        let window = p
            .earliest_decay_window(1_010, MIN_FEE_DROP_1E9)
            .expect("filter window");
        assert_eq!(window.stage, DecayStage::FilterDecay);
        assert_eq!(window.t_trigger_s, 1_030);
        assert!(window.fee_now_1e9 - window.fee_at_trigger_1e9 >= MIN_FEE_DROP_1E9);
        // After the filter boundary only the full-decay boundary remains.
        let late = p
            .earliest_decay_window(1_100, MIN_FEE_DROP_1E9)
            .expect("full decay window");
        assert_eq!(late.stage, DecayStage::FullDecay);
        assert_eq!(late.t_trigger_s, 1_600);
        // Variable fee disabled: no window at any time.
        let mut off = p;
        off.variable_fee_control = 0;
        assert_eq!(off.earliest_decay_window(1_010, MIN_FEE_DROP_1E9), None);
        // A drop threshold above the possible decay yields no window.
        assert_eq!(p.earliest_decay_window(1_010, u128::MAX), None);
    }

    #[test]
    fn candidate_eligibility_gates() {
        let p = sample_params();
        let window = p
            .earliest_decay_window(1_010, MIN_FEE_DROP_1E9)
            .expect("window");
        // Happy path: gross > 0, net <= 0, projected covers max(tip, 2*fixed).
        assert!(decay_candidate_eligible(
            50_000, -5_000, 20_000, 1_000, 5_000, 40_000, &window
        ));
        // Already profitable today: not a decay candidate.
        assert!(!decay_candidate_eligible(
            50_000, 1, 20_000, 1_000, 5_000, 40_000, &window
        ));
        // No gross edge: projections on a non-viable cycle do not count.
        assert!(!decay_candidate_eligible(
            0, -5_000, 20_000, 1_000, 5_000, 40_000, &window
        ));
        // Projected net below the floor (2 * fixed = 10_000 > 9_999) rejects.
        assert!(!decay_candidate_eligible(
            50_000, -5_000, 9_999, 1_000, 5_000, 40_000, &window
        ));
        // Variable fee disabled rejects regardless of projections.
        assert!(!decay_candidate_eligible(
            50_000, -5_000, 20_000, 1_000, 5_000, 0, &window
        ));
    }

    fn candidate(cycle_id: &str, leg_pools: Vec<Pubkey>, t_fire_ms: i64) -> DecayWatchCandidate {
        DecayWatchCandidate {
            cycle_id: cycle_id.to_string(),
            cycle_path: "WSOL->T->WSOL".to_string(),
            dlmm_pool: leg_pools[0],
            leg_pools,
            t_detected_s: 1_000,
            t_trigger_s: 1_030,
            t_fire_ms,
            stage: DecayStage::FilterDecay,
            fee_now_1e9: 1_000_000,
            fee_at_trigger_1e9: 500_000,
            projected_loan_raw: 100_000_000,
            projected_gross_raw: 50_000,
            projected_net_raw: 15_000,
            generation: 0,
        }
    }

    #[test]
    fn watchlist_enqueue_evict_and_pop_due() {
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let c = Pubkey::new_unique();
        let mut wl = ShadowWatchlist::new();
        wl.enqueue(candidate("cyc_1", vec![a, b], 1_029_500));
        wl.enqueue(candidate("cyc_2", vec![a, c], 1_050_000));
        assert_eq!(wl.len(), 2);
        assert_eq!(wl.telemetry().detected, 2);

        assert!(wl.evict("cyc_2"));
        assert_eq!(wl.telemetry().evicted_before_trigger, 1);
        assert!(!wl.evict("cyc_2"));

        assert!(wl.pop_due(1_029_000).is_empty());
        let due = wl.pop_due(1_029_500);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].cycle_id, "cyc_1");
        wl.record_trigger();
        assert_eq!(wl.telemetry().triggered, 1);
        assert!(wl.is_empty());
    }

    #[test]
    fn watchlist_evicts_on_any_leg_update() {
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let c = Pubkey::new_unique();
        let unrelated = Pubkey::new_unique();
        let mut wl = ShadowWatchlist::new();
        wl.enqueue(candidate("cyc_x", vec![a, b, c], 1_599_700));
        assert_eq!(wl.evict_pools(&[unrelated]), 0);
        assert_eq!(wl.len(), 1);
        // Middle-leg update evicts.
        assert_eq!(wl.evict_pools(&[b]), 1);
        assert!(wl.is_empty());
        // DLMM-leg update evicts too.
        wl.enqueue(candidate("cyc_y", vec![a, b, c], 1_599_700));
        assert_eq!(wl.evict_pools(&[a]), 1);
        assert!(wl.is_empty());
    }

    #[test]
    fn watchlist_supersede_skips_stale_heap_entries() {
        let a = Pubkey::new_unique();
        let mut wl = ShadowWatchlist::new();
        wl.enqueue(candidate("cyc_1", vec![a], 1_000));
        // Re-enqueue same cycle later: detected must not double-count and
        // the stale early heap entry must not fire the new candidate.
        wl.enqueue(candidate("cyc_1", vec![a], 9_000));
        assert_eq!(wl.len(), 1);
        assert_eq!(wl.telemetry().detected, 1);
        assert!(wl.pop_due(5_000).is_empty());
        let due = wl.pop_due(9_000);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].t_fire_ms, 9_000);
    }
}
