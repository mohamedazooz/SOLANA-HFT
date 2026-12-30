use super::Engine;
use crate::tx_budget::ValidatedTxBudget;
use crate::tx_budget::HEADROOM_BPS_UNITY;
use arb_config::ComputeUnitLimitMode;
use arb_config::RiskConfig;
use arb_errors::ArbError;
use arb_errors::ArbResult;
use arb_errors::SimulationError;
use arb_tx::seal_message_v1;
use arb_tx::ComposedFlashArb;
use arb_tx::SealedV1;
use arb_tx::TxConstraints;
use arb_tx::V1Budget;
use arb_tx::MAX_COMPUTE_UNIT_LIMIT;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Maximum number of route-shape CU estimates retained in memory.
pub(crate) const DEFAULT_CU_CACHE_CAPACITY: usize = 256;

/// Cache key identifying a transaction's compute-unit shape: ordered
/// `(program_id, account_count)` instruction layout, per-hop traversed
/// auxiliary account counts (bin/tick arrays), and V1 resource bounds.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CuCacheKey {
    instructions: Vec<(solana_pubkey::Pubkey, usize)>,
    traversed_aux_counts: Vec<usize>,
    loaded_accounts_data_size_limit: u32,
    heap_size: Option<u32>,
}

impl CuCacheKey {
    pub(crate) fn from_composed(
        composed: &ComposedFlashArb,
        traversed_aux_counts: &[usize],
        budget: &V1Budget,
    ) -> Self {
        let instructions = composed
            .instructions
            .iter()
            .map(|ix| (ix.program_id, ix.accounts.len()))
            .collect();
        Self {
            instructions,
            traversed_aux_counts: traversed_aux_counts.to_vec(),
            loaded_accounts_data_size_limit: budget.loaded_accounts_data_size_limit,
            heap_size: budget.heap_size,
        }
    }
}

#[derive(Debug, Default)]
struct CuEstimateCacheState {
    entries: HashMap<CuCacheKey, u64>,
    order: VecDeque<CuCacheKey>,
}

/// Bounded LRU cache of simulated compute-unit consumption keyed by route shape
/// and traversed bin/tick-array counts.
#[derive(Debug)]
pub(crate) struct CuEstimateCache {
    capacity: usize,
    state: Mutex<CuEstimateCacheState>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl Default for CuEstimateCache {
    fn default() -> Self {
        Self::new(DEFAULT_CU_CACHE_CAPACITY)
    }
}

impl CuEstimateCache {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            state: Mutex::new(CuEstimateCacheState::default()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    pub(crate) fn get(&self, key: &CuCacheKey) -> Option<u64> {
        if self.capacity == 0 {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(&units) = guard.entries.get(key) {
            guard.order.retain(|existing| existing != key);
            guard.order.push_back(key.clone());
            self.hits.fetch_add(1, Ordering::Relaxed);
            Some(units)
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    pub(crate) fn insert(&self, key: CuCacheKey, units: u64) {
        if self.capacity == 0 {
            return;
        }
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.entries.contains_key(&key) {
            guard.entries.insert(key.clone(), units);
            guard.order.retain(|existing| existing != &key);
            guard.order.push_back(key);
            return;
        }
        while guard.entries.len() >= self.capacity {
            if let Some(evicted) = guard.order.pop_front() {
                guard.entries.remove(&evicted);
            } else {
                break;
            }
        }
        guard.order.push_back(key.clone());
        guard.entries.insert(key, units);
    }

    pub(crate) fn invalidate(&self, key: &CuCacheKey) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.entries.remove(key).is_some() {
            guard.order.retain(|existing| existing != key);
        }
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> (u64, u64, usize) {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
            guard.entries.len(),
        )
    }
}

impl Engine {
    /// Seal the composed transaction and, in `Measured` CU mode, probe the
    /// simulator at the ceiling (or reuse a warm route-shape CU estimate to
    /// skip the exploratory ceiling probe) and re-seal at the tuned limit (A4).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn seal_for_execution(
        &self,
        user: &solana_pubkey::Pubkey,
        composed: &ComposedFlashArb,
        budget: &mut V1Budget,
        blockhash_hash: solana_sdk::hash::Hash,
        constraints: &TxConstraints,
        effective_staleness: u64,
        traversed_aux_counts: &[usize],
    ) -> ArbResult<(SealedV1, RiskConfig, Option<crate::SimulationReport>)> {
        // Fail-closed budget validation (stricter than the `arb-tx` seal
        // checks): loaded-accounts limit in (32 KiB, 64 MiB], valid heap,
        // and no ComputeBudgetProgram instructions in a V1 transaction —
        // V1 budget limits live in the message transactionConfig.
        let budget_error = |e: crate::tx_budget::TxBudgetError| {
            ArbError::Executor(format!("invalid tx budget: {e}"))
        };
        ValidatedTxBudget::validate_loaded_accounts_data_size_limit(
            budget.loaded_accounts_data_size_limit,
        )
        .map_err(budget_error)?;
        ValidatedTxBudget::validate_heap_size(budget.heap_size).map_err(budget_error)?;
        ValidatedTxBudget::validate_v1_instructions(&composed.instructions)
            .map_err(budget_error)?;
        let mut execution_risk = self.risk.clone();
        execution_risk.max_staleness_slots = effective_staleness;

        if self.risk.compute_unit_limit_mode != ComputeUnitLimitMode::Measured {
            let sealed = seal_message_v1(
                user,
                &composed.instructions,
                budget,
                blockhash_hash,
                constraints,
            )?;
            return Ok((sealed, execution_risk, None));
        }

        // Validated derivation: total headroom = 10_000 bps (1.00x) +
        // configured safety margin; zero simulated units and sub-unity
        // headroom are rejected instead of clamping to a 1-CU budget.
        let headroom_bps = HEADROOM_BPS_UNITY
            .checked_add(self.risk.cu_safety_margin_bps)
            .ok_or_else(|| {
                ArbError::Executor("cu_safety_margin_bps headroom overflow".to_string())
            })?;
        let initial_limit = budget.compute_unit_limit;
        let cache_key = CuCacheKey::from_composed(composed, traversed_aux_counts, budget);

        if let Some(cached_units) = self.cu_estimate_cache.get(&cache_key) {
            if let Ok(cached_clamped) = ValidatedTxBudget::derive_cu_limit(
                cached_units,
                headroom_bps,
                self.risk.cu_fixed_overhead,
            ) {
                let tuned_limit = cached_clamped.min(initial_limit);
                budget.compute_unit_limit = tuned_limit;
                execution_risk.compute_unit_limit = tuned_limit;
                let warm_sealed = seal_message_v1(
                    user,
                    &composed.instructions,
                    budget,
                    blockhash_hash,
                    constraints,
                )?;
                if let Ok(warm_report) = self.executor.simulator.simulate(&warm_sealed) {
                    if warm_report.units_consumed <= u64::from(tuned_limit) {
                        self.cu_estimate_cache
                            .insert(cache_key, warm_report.units_consumed.max(cached_units));
                        return Ok((warm_sealed, execution_risk, Some(warm_report)));
                    }
                    // Warm simulation exceeded the cached limit; invalidate and
                    // re-seal from the observed units if still within protocol cap.
                    self.cu_estimate_cache.invalidate(&cache_key);
                    if warm_report.units_consumed > u64::from(MAX_COMPUTE_UNIT_LIMIT) {
                        return Err(ArbError::Simulation(SimulationError::ComputeUnits {
                            units: warm_report.units_consumed,
                            max: u64::from(MAX_COMPUTE_UNIT_LIMIT),
                        }));
                    }
                    let clamped = ValidatedTxBudget::derive_cu_limit(
                        warm_report.units_consumed,
                        headroom_bps,
                        self.risk.cu_fixed_overhead,
                    )
                    .map_err(|e| ArbError::Executor(format!("invalid measured CU budget: {e}")))?;
                    self.cu_estimate_cache
                        .insert(cache_key, warm_report.units_consumed);
                    budget.compute_unit_limit = clamped;
                    execution_risk.compute_unit_limit = clamped;
                    let re_sealed = seal_message_v1(
                        user,
                        &composed.instructions,
                        budget,
                        blockhash_hash,
                        constraints,
                    )?;
                    let verified = self.executor.simulator.simulate(&re_sealed).map_err(|e| {
                        ArbError::Simulation(SimulationError::Failed(e.to_string()))
                    })?;
                    return Ok((re_sealed, execution_risk, Some(verified)));
                }
                // Warm simulation failed (for example, CU limit too tight);
                // invalidate stale entry and fall back to the ceiling probe.
                self.cu_estimate_cache.invalidate(&cache_key);
                budget.compute_unit_limit = initial_limit;
                execution_risk.compute_unit_limit = initial_limit;
            } else {
                self.cu_estimate_cache.invalidate(&cache_key);
            }
        }

        let mut sealed = seal_message_v1(
            user,
            &composed.instructions,
            budget,
            blockhash_hash,
            constraints,
        )?;
        let probe_report = self
            .executor
            .simulator
            .simulate(&sealed)
            .map_err(|e| ArbError::Simulation(SimulationError::Failed(e.to_string())))?;
        if probe_report.units_consumed > u64::from(MAX_COMPUTE_UNIT_LIMIT) {
            return Err(ArbError::Simulation(SimulationError::ComputeUnits {
                units: probe_report.units_consumed,
                max: u64::from(MAX_COMPUTE_UNIT_LIMIT),
            }));
        }
        let clamped = ValidatedTxBudget::derive_cu_limit(
            probe_report.units_consumed,
            headroom_bps,
            self.risk.cu_fixed_overhead,
        )
        .map_err(|e| ArbError::Executor(format!("invalid measured CU budget: {e}")))?;
        self.cu_estimate_cache
            .insert(cache_key, probe_report.units_consumed);

        let measured_probe = if clamped != budget.compute_unit_limit {
            budget.compute_unit_limit = clamped;
            execution_risk.compute_unit_limit = clamped;
            sealed = seal_message_v1(
                user,
                &composed.instructions,
                budget,
                blockhash_hash,
                constraints,
            )?;
            Some(
                self.executor
                    .simulator
                    .simulate(&sealed)
                    .map_err(|e| ArbError::Simulation(SimulationError::Failed(e.to_string())))?,
            )
        } else {
            Some(probe_report)
        };
        Ok((sealed, execution_risk, measured_probe))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use solana_instruction::{AccountMeta, Instruction};
    use solana_pubkey::Pubkey;

    #[test]
    fn cu_estimate_cache_evicts_lru_when_bounded() {
        let cache = CuEstimateCache::new(2);
        let prog_a = Pubkey::new_unique();
        let prog_b = Pubkey::new_unique();
        let prog_c = Pubkey::new_unique();
        let key = |p: Pubkey, aux: usize| CuCacheKey {
            instructions: vec![(p, 2)],
            traversed_aux_counts: vec![aux],
            loaded_accounts_data_size_limit: 1_000_000,
            heap_size: None,
        };

        let k1 = key(prog_a, 1);
        let k2 = key(prog_b, 1);
        let k3 = key(prog_c, 2);

        cache.insert(k1.clone(), 100_000);
        cache.insert(k2.clone(), 200_000);
        // Touch k1 so k2 becomes least-recently-used.
        assert_eq!(cache.get(&k1), Some(100_000));
        cache.insert(k3.clone(), 300_000);

        assert_eq!(cache.get(&k2), None, "LRU entry k2 must be evicted");
        assert_eq!(cache.get(&k1), Some(100_000));
        assert_eq!(cache.get(&k3), Some(300_000));
        let (hits, misses, len) = cache.stats();
        assert_eq!(len, 2);
        assert_eq!(hits, 3);
        assert_eq!(misses, 1);
    }

    #[test]
    fn cu_cache_key_distinguishes_route_shape_and_aux_count() {
        let prog = Pubkey::new_unique();
        let payer = Pubkey::new_unique();
        let composed_a = ComposedFlashArb {
            instructions: vec![Instruction {
                program_id: prog,
                accounts: vec![AccountMeta::new_readonly(payer, true)],
                data: vec![1],
            }],
            borrow_index: 0,
            priority_fee_lamports: 1_000,
            tip_lamports: 0,
            network_fee_lamports: 5_000,
        };
        let composed_b = ComposedFlashArb {
            instructions: vec![Instruction {
                program_id: prog,
                accounts: vec![
                    AccountMeta::new_readonly(payer, true),
                    AccountMeta::new_readonly(Pubkey::new_unique(), false),
                ],
                data: vec![1],
            }],
            borrow_index: 0,
            priority_fee_lamports: 1_000,
            tip_lamports: 0,
            network_fee_lamports: 5_000,
        };
        let budget = V1Budget {
            compute_unit_limit: 400_000,
            loaded_accounts_data_size_limit: 32 * 1024 * 1024,
            priority_fee_lamports: 1_000,
            heap_size: None,
        };
        let k1 = CuCacheKey::from_composed(&composed_a, &[1, 1], &budget);
        let k2 = CuCacheKey::from_composed(&composed_a, &[1, 2], &budget);
        let k3 = CuCacheKey::from_composed(&composed_b, &[1, 1], &budget);
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);
    }
}
