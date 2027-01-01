use super::*;
use arb_errors::{classify_rejection_text, RiskRejection};
use arb_strategy::risk::check_price_impact_bps;

const DEFAULT_SCAN_MAX_LOAN_SIZE_EVALUATIONS: usize = 2_048;
const MIN_SCAN_MAX_LOAN_SIZE_EVALUATIONS: usize = 64;
const MAX_SCAN_MAX_LOAN_SIZE_EVALUATIONS: usize = 2_048;

fn parse_scan_max_loan_size_evaluations(raw: Option<&str>) -> Result<usize, Box<dyn Error>> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_SCAN_MAX_LOAN_SIZE_EVALUATIONS);
    };
    let value = raw
        .trim()
        .parse::<usize>()
        .map_err(|error| format!("SCAN_MAX_LOAN_SIZE_EVALUATIONS must be an integer: {error}"))?;
    if !(MIN_SCAN_MAX_LOAN_SIZE_EVALUATIONS..=MAX_SCAN_MAX_LOAN_SIZE_EVALUATIONS).contains(&value) {
        return Err(format!(
            "SCAN_MAX_LOAN_SIZE_EVALUATIONS must be in {MIN_SCAN_MAX_LOAN_SIZE_EVALUATIONS}..={MAX_SCAN_MAX_LOAN_SIZE_EVALUATIONS}"
        )
        .into());
    }
    Ok(value)
}

fn configured_scan_max_loan_size_evaluations() -> Result<usize, Box<dyn Error>> {
    parse_scan_max_loan_size_evaluations(
        std::env::var("SCAN_MAX_LOAN_SIZE_EVALUATIONS")
            .ok()
            .as_deref(),
    )
}

#[cfg(test)]
mod loan_size_budget_config_tests {
    use super::parse_scan_max_loan_size_evaluations;

    #[test]
    fn loan_size_budget_defaults_to_high_precision_search() {
        assert_eq!(parse_scan_max_loan_size_evaluations(None).unwrap(), 2_048);
    }

    #[test]
    fn loan_size_budget_accepts_configured_bounded_values() {
        assert_eq!(
            parse_scan_max_loan_size_evaluations(Some("64")).unwrap(),
            64
        );
        assert_eq!(
            parse_scan_max_loan_size_evaluations(Some("2048")).unwrap(),
            2_048
        );
    }

    #[test]
    fn loan_size_budget_rejects_unbounded_or_too_small_values() {
        assert!(parse_scan_max_loan_size_evaluations(Some("0")).is_err());
        assert!(parse_scan_max_loan_size_evaluations(Some("63")).is_err());
        assert!(parse_scan_max_loan_size_evaluations(Some("2049")).is_err());
        assert!(parse_scan_max_loan_size_evaluations(Some("unlimited")).is_err());
    }
}

/// Scanner diagnostics for bounded exact-quote multi-hop sizing. This records
/// the best candidate found inside the finite search budget; it is not a proof
/// that every raw integer in a large feasible interval was evaluated.
struct BoundedExactSizingReport {
    plan: arb_strategy::graph::MultiHopArbPlan,
    candidates_evaluated: usize,
    candidates_infeasible: usize,
    price_impact_rejected: usize,
    price_impact_unknown: usize,
    tip_convergence_passes: usize,
    exact_selected_route_quotes: usize,
    analytical_seed: Option<u64>,
    continuous_model_maximum_proven: bool,
    evaluation_budget: usize,
    evaluation_budget_exhausted: bool,
    analytical_curve_segments: usize,
    elapsed_ns: u64,
}

struct LiveSnapshotContext<'a> {
    account_store: &'a AccountStore,
    observed_ws_account_keys: &'a RwLock<HashSet<Pubkey>>,
    max_staleness_slots: u64,
}

impl BoundedExactSizingReport {
    fn selected_profitable_loan_amount(&self) -> Option<u64> {
        (self.plan.net_profit_raw > 0).then_some(self.plan.loan_amount)
    }
}

#[cfg(test)]
type RouteDependencyCacheKey = (
    Pubkey,
    Pubkey,
    Option<Pubkey>,
    Vec<(Pubkey, Pubkey, Pubkey)>,
);

#[cfg(test)]
struct RouteDependencyCacheEntry {
    keys: Vec<Pubkey>,
}

/// Bounded FIFO cache. The queue is the source of eviction order; a HashMap's
/// iteration order is deliberately never treated as insertion order.
/// Retained under `#[cfg(test)]` to keep FIFO eviction invariants covered while
/// live evaluation reads dynamic dependencies directly from fresh snapshots.
#[cfg(test)]
#[derive(Default)]
struct RouteDependencyCache {
    entries: HashMap<RouteDependencyCacheKey, RouteDependencyCacheEntry>,
    insertion_order: std::collections::VecDeque<RouteDependencyCacheKey>,
}

#[cfg(test)]
impl RouteDependencyCache {
    fn get(&self, key: &RouteDependencyCacheKey) -> Option<&RouteDependencyCacheEntry> {
        self.entries.get(key)
    }

    fn insert(
        &mut self,
        key: RouteDependencyCacheKey,
        entry: RouteDependencyCacheEntry,
        capacity: usize,
    ) {
        if capacity == 0 {
            return;
        }

        if !self.entries.contains_key(&key) {
            while self.entries.len() >= capacity {
                let Some(oldest_key) = self.insertion_order.pop_front() else {
                    break;
                };
                self.entries.remove(&oldest_key);
            }
            self.insertion_order.push_back(key.clone());
        }

        self.entries.insert(key, entry);
    }
}

#[cfg(test)]
mod route_dependency_cache_tests {
    use super::{RouteDependencyCache, RouteDependencyCacheEntry, RouteDependencyCacheKey};
    use solana_pubkey::Pubkey;

    fn key(seed: u8) -> RouteDependencyCacheKey {
        (
            Pubkey::new_from_array([seed; 32]),
            Pubkey::new_from_array([seed.wrapping_add(1); 32]),
            None,
            Vec::new(),
        )
    }

    fn entry(seed: u8) -> RouteDependencyCacheEntry {
        RouteDependencyCacheEntry {
            keys: vec![Pubkey::new_from_array([seed; 32])],
        }
    }

    #[test]
    fn fifo_eviction_uses_explicit_insertion_order_not_hash_iteration() {
        let mut cache = RouteDependencyCache::default();
        let first = key(1);
        let second = key(10);
        let third = key(20);

        cache.insert(first.clone(), entry(1), 2);
        cache.insert(second.clone(), entry(10), 2);

        // A read does not silently mutate FIFO order.
        assert_eq!(cache.get(&first).map(|e| e.keys.len()), Some(1));

        cache.insert(third.clone(), entry(20), 2);

        assert!(cache.get(&first).is_none());
        assert_eq!(cache.get(&second).map(|e| e.keys.len()), Some(1));
        assert_eq!(cache.get(&third).map(|e| e.keys.len()), Some(1));
    }

    #[test]
    fn updating_an_existing_key_does_not_duplicate_fifo_nodes() {
        let mut cache = RouteDependencyCache::default();
        let first = key(1);
        let second = key(10);
        let third = key(20);

        cache.insert(first.clone(), entry(1), 2);
        cache.insert(second.clone(), entry(10), 2);
        cache.insert(first.clone(), entry(2), 2);
        cache.insert(third.clone(), entry(20), 2);

        assert!(cache.get(&first).is_none());
        assert!(cache.get(&second).is_some());
        assert!(cache.get(&third).is_some());
        assert_eq!(cache.insertion_order.len(), 2);
    }
}
fn contains_all_sorted(available: &[Pubkey], requested: &[Pubkey]) -> bool {
    requested
        .iter()
        .all(|key| available.binary_search(key).is_ok())
}

/// Retry budget for transient route failures (pool-snapshot drift and
/// typed provider/state errors). Hot pools drift legitimately while their
/// quote account set is discovered; each retry re-runs the whole inner
/// evaluation, which re-fetches the bootstrap, discovery and final-quote
/// snapshot views, so a retry never re-quotes from the stale view that
/// drifted. Three retries cover a pool moving on consecutive slots without
/// masking a permanently moving pool (the exhaustion path still rejects).
const MAX_DRIFT_RETRIES: usize = 3;

fn drift_retry_should_continue(retryable: bool, retries_used: usize) -> bool {
    retryable && retries_used < MAX_DRIFT_RETRIES
}

fn is_retryable_route_error(error: &(dyn Error + 'static)) -> bool {
    // Pool drift from `ensure_pool_unchanged` is explicitly retryable: it
    // arrives as a typed `ArbError::State` (matched below) and carries the
    // `DRIFT_ERROR_PREFIX` tag, which also matches if the error was
    // re-boxed as plain text anywhere upstream.
    if error
        .to_string()
        .contains(super::snapshot::DRIFT_ERROR_PREFIX)
    {
        return true;
    }
    matches!(
        error.downcast_ref::<arb_errors::ArbError>(),
        Some(
            arb_errors::ArbError::Provider(_)
                | arb_errors::ArbError::Snapshot(_)
                | arb_errors::ArbError::State(_)
                | arb_errors::ArbError::Ingestion(_)
                | arb_errors::ArbError::Io(_)
                | arb_errors::ArbError::Json(_)
        )
    )
}

pub(super) type UsedAccountDigest = (Pubkey, u64, u64);

pub(super) fn raw_account_digest(owner: &Pubkey, data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in owner.as_ref().iter().chain(data.iter()) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn format_raw_amount_ui(raw: u64, decimals: u8) -> String {
    if decimals == 0 {
        return raw.to_string();
    }
    let scale = 10u128.pow(u32::from(decimals));
    let val = u128::from(raw);
    let whole = val / scale;
    let frac = val % scale;
    if frac == 0 {
        return whole.to_string();
    }
    let frac_padded = format!("{frac:0width$}", width = usize::from(decimals));
    format!("{whole}.{}", frac_padded.trim_end_matches('0'))
}

#[allow(clippy::too_many_arguments)] // pre-existing scanner entry point; splitting its context is a separate refactor
pub(super) fn evaluate_candidate(
    urls: &[String],
    candidate: &Candidate,
    dex: &dyn DexAdapter,
    flash: &KaminoKlendAdapter,
    max_price_impact_limit_bps: u32,
    max_staleness_slots: u64,
    account_store: &AccountStore,
    observed_ws_account_keys: &RwLock<HashSet<Pubkey>>,
) -> Result<serde_json::Value, Box<dyn Error>> {
    evaluate_candidate_with_provenance(
        urls,
        candidate,
        dex,
        flash,
        max_price_impact_limit_bps,
        max_staleness_slots,
        account_store,
        observed_ws_account_keys,
    )
    .map(|(evaluation, _)| evaluation)
}

#[allow(clippy::too_many_arguments)] // pre-existing scanner entry point; splitting its context is a separate refactor
pub(super) fn evaluate_candidate_with_provenance(
    urls: &[String],
    candidate: &Candidate,
    dex: &dyn DexAdapter,
    flash: &KaminoKlendAdapter,
    max_price_impact_limit_bps: u32,
    max_staleness_slots: u64,
    account_store: &AccountStore,
    observed_ws_account_keys: &RwLock<HashSet<Pubkey>>,
) -> Result<(serde_json::Value, Vec<UsedAccountDigest>), Box<dyn Error>> {
    let evaluation_started_at = Instant::now();
    let live_snapshot = LiveSnapshotContext {
        account_store,
        observed_ws_account_keys,
        max_staleness_slots,
    };
    let mut monitored_keys = HashSet::new();
    let mut drift_retries = 0usize;
    loop {
        let mut attempt_keys = HashSet::new();
        let mut used_digests = Vec::new();
        match evaluate_candidate_inner(
            urls,
            candidate,
            dex,
            flash,
            max_price_impact_limit_bps,
            &live_snapshot,
            &mut attempt_keys,
            &mut used_digests,
        ) {
            Ok(mut evaluation) => {
                monitored_keys.extend(attempt_keys);
                let mut keys = monitored_keys
                    .into_iter()
                    .map(|key| key.to_string())
                    .collect::<Vec<_>>();
                keys.sort_unstable();
                evaluation["monitored_account_keys"] = serde_json::json!(keys);
                let total_us =
                    u64::try_from(evaluation_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
                evaluation["evaluation_latency_ms"] = serde_json::json!(total_us / 1_000);
                if let Some(timings) = evaluation
                    .get_mut("evaluation_timings_us")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    timings.insert("total".to_string(), serde_json::json!(total_us));
                    timings.insert(
                        "snapshot_drift_retries".to_string(),
                        serde_json::json!(drift_retries),
                    );
                }
                return Ok((evaluation, used_digests));
            }
            Err(error) => {
                monitored_keys.extend(attempt_keys);
                let raw_reason = error.to_string();
                let classified = classify_rejection_text(&raw_reason);
                let rejection_code = if classified.is_unclassified() {
                    "unclassified"
                } else {
                    classified.code
                };
                let rejection_stage = classified.stage.as_str();
                let snapshot_drift = raw_reason.contains(super::snapshot::DRIFT_ERROR_PREFIX)
                    || raw_reason.contains("changed while discovering its quote account set");
                let retryable = is_retryable_route_error(error.as_ref());
                if drift_retry_should_continue(retryable, drift_retries) {
                    drift_retries += 1;
                    eprintln!(
                        "retryable route state/provider failure ({drift_retries}/{MAX_DRIFT_RETRIES}) pool_a={} pool_b={} stage={rejection_stage} code={rejection_code}: {raw_reason}",
                        candidate.pool_a, candidate.pool_b
                    );
                    // Do not sleep in the quote worker: provider backoff and
                    // endpoint rotation belong to the transport layer.
                    continue;
                }
                let reason = if snapshot_drift {
                    format!("snapshot drift retry exhausted: {raw_reason}")
                } else {
                    raw_reason.clone()
                };
                // Keep the discovered DLMM bin arrays / CLMM tick arrays even when
                // quote sizing fails. Otherwise the scanner subscribes only to the
                // pool state and silently misses the accounts that actually move.
                let mut keys = monitored_keys
                    .into_iter()
                    .map(|key| key.to_string())
                    .collect::<Vec<_>>();
                keys.sort_unstable();
                let total_elapsed_us =
                    u64::try_from(evaluation_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
                return Ok((
                    serde_json::json!({
                        "status": "quote_rejected",
                        "loan_mint": candidate.loan_mint,
                        "pool_a": candidate.pool_a,
                        "pool_b": candidate.pool_b,
                        "rejection_reason": reason.clone(),
                        "reason": reason,
                        "rejection_code": rejection_code,
                        "rejection_stage": rejection_stage,
                        "failure_stage": "route_evaluation",
                        "monitored_account_keys": keys,
                        "evaluation_latency_ms": total_elapsed_us / 1_000,
                        "evaluation_timings_us": {
                            "total": total_elapsed_us,
                            "snapshot_drift_retries": drift_retries
                        }
                    }),
                    used_digests,
                ));
            }
        }
    }
}

/// Categorize rejection text without discarding its original diagnostic.
/// Delegates to the canonical classifier in `arb-errors`.
/// Test-only wrapper: production call sites use `classify_rejection_text`
/// directly so the stage travels with the code.
#[cfg(test)]
fn quote_rejection_reason(raw: &str) -> Option<&'static str> {
    // Canonical taxonomy lives in arb-errors (shared with the bot engine
    // funnel); this wrapper preserves the historical Option contract.
    let classified = classify_rejection_text(raw);
    if classified.is_unclassified() {
        None
    } else {
        Some(classified.code)
    }
}

fn combine_discovered_key_sets(sets: &[DiscoveredKeys]) -> DiscoveredKeys {
    let mut required = sets
        .iter()
        .flat_map(|set| set.required.iter().copied())
        .collect::<Vec<_>>();
    required.sort_unstable();
    required.dedup();

    let required_set = required.iter().copied().collect::<HashSet<_>>();
    let mut optional = sets
        .iter()
        .flat_map(|set| set.optional.iter().copied())
        .filter(|key| !required_set.contains(key))
        .collect::<Vec<_>>();
    optional.sort_unstable();
    optional.dedup();
    DiscoveredKeys { required, optional }
}

#[cfg(test)]
fn combine_discovered_keys(first: &DiscoveredKeys, second: &DiscoveredKeys) -> DiscoveredKeys {
    combine_discovered_key_sets(&[first.clone(), second.clone()])
}

fn validate_candidate_route(candidate: &Candidate) -> Result<(), Box<dyn Error>> {
    if candidate.route_hops.len() < 2
        || candidate.route_hops.len() > arb_strategy::graph::MAX_ROUTE_HOPS
    {
        return Err(format!(
            "candidate route must contain 2..={} hops, got {}",
            arb_strategy::graph::MAX_ROUTE_HOPS,
            candidate.route_hops.len()
        )
        .into());
    }
    let mut seen_pools = HashSet::with_capacity(candidate.route_hops.len());
    for hop in &candidate.route_hops {
        if !seen_pools.insert(hop.pool) {
            return Err(format!(
                "candidate route contains duplicate pool {}; each hop must use a distinct pool",
                hop.pool
            )
            .into());
        }
    }
    if candidate
        .route_hops
        .first()
        .map(|hop| hop.direction.input_mint)
        != Some(candidate.loan_mint)
        || candidate
            .route_hops
            .last()
            .map(|hop| hop.direction.output_mint)
            != Some(candidate.loan_mint)
        || candidate
            .route_hops
            .windows(2)
            .any(|pair| pair[0].direction.output_mint != pair[1].direction.input_mint)
    {
        return Err("candidate route is not a continuous closed cycle for its loan mint".into());
    }
    Ok(())
}

struct MarginalSpreadRejectContext {
    reserve_available: u64,
    reserve_flash_loan_fee_sf: u64,
    minimum_flash_loan_fee_sf: u64,
    effective_flash_loan_fee_sf: Option<u64>,
    quote_slot: u64,
    forward_verdict: SpreadVerdict,
    reverse_verdict: SpreadVerdict,
    route_marginal_verdict: SpreadVerdict,
    adapter_verification_statuses: Vec<Value>,
}

/// Per-hop adapter verification status for the evaluation JSON. The
/// `MultiDexRouter` trait object does not dispatch `verification_status`
/// per pool, so the four expansion adapters that override it are resolved
/// from their pinned `VERIFICATION_STATUS` constants by route DEX name;
/// every other venue reports the evaluated adapter's own status (the trait
/// default `Unverified` unless overridden).
fn adapter_verification_status_for_dex(
    dex_name: &str,
    dex: &dyn DexAdapter,
) -> AdapterVerificationStatus {
    match dex_name {
        "DAMM-V1" => arb_meteora_damm_v1::VERIFICATION_STATUS,
        "DLMM-Pro" => arb_meteora_dlmm_pro::VERIFICATION_STATUS,
        "Raydium-AMMv4" => arb_raydium_amm_v4::VERIFICATION_STATUS,
        "Raydium-Stable" => arb_raydium_stable::VERIFICATION_STATUS,
        _ => dex.verification_status(),
    }
}

fn adapter_verification_statuses(candidate: &Candidate, dex: &dyn DexAdapter) -> Vec<Value> {
    candidate
        .route_hops
        .iter()
        .enumerate()
        .map(|(index, hop)| {
            let dex_name = candidate
                .route_dexes
                .get(index)
                .copied()
                .unwrap_or("unknown");
            serde_json::json!({
                "dex": dex_name,
                "pool": hop.pool.to_string(),
                "verification_status":
                    adapter_verification_status_for_dex(dex_name, dex).as_str(),
            })
        })
        .collect()
}
fn marginal_spread_rejected_report(
    candidate: &Candidate,
    context: MarginalSpreadRejectContext,
) -> serde_json::Value {
    let route_pools = candidate
        .route_hops
        .iter()
        .map(|hop| hop.pool.to_string())
        .collect::<Vec<_>>();
    let reason = "fee_free_marginal_prices_do_not_cover_the_flash_loan_fee";

    serde_json::json!({
        "status": "marginal_spread_rejected",
        "reason": reason,
        "rejection_reason": reason,
        "rejection_reasons": [reason],
        "rejection_stage": "marginal_spread_prefilter",
        "rejection_code": "marginal_spread_reject_both_directions",
        "marginal_spread_verdict": "Reject",
        "marginal_spread_forward_verdict": format!("{:?}", context.forward_verdict),
        "marginal_spread_reverse_verdict": format!("{:?}", context.reverse_verdict),
        "route_marginal_verdict": format!("{:?}", context.route_marginal_verdict),
        "adapter_verification_statuses": context.adapter_verification_statuses,
        "marginal_spread_reject_reason": reason,
        "marginal_spread_evaluated_before_sizing": true,
        "optimizer_attempted": false,
        "optimizer_algorithm": "skipped_by_marginal_upper_bound",
        "optimizer_exact_amount_evaluations": 0,
        "optimizer_elapsed_ns": 0,
        "exact_quote_attempted": false,
        "external_costs_evaluated": false,
        "costs_complete": null,
        "gross_profit_raw": null,
        "net_profit_raw": null,
        "profit_after_modeled_costs_raw": null,
        "ata_rent_deducted_from_route_profit": false,
        "priority_fee_basis": null,
        "best_evaluated_loan_amount_raw": null,
        "selected_candidate_loan_amount_raw": null,
        "profitable_loan_amount_available": false,
        "flash_loan_fee_in_loan_mint_raw": null,
        "flash_loan_fee_sf": context.reserve_flash_loan_fee_sf,
        "reserve_flash_loan_fee_sf": context.reserve_flash_loan_fee_sf,
        "minimum_flash_loan_fee_sf": context.minimum_flash_loan_fee_sf,
        "effective_flash_loan_fee_sf": context.effective_flash_loan_fee_sf,
        "flash_reserve_available_raw": context.reserve_available,
        // Pre-quote marginal reject: the fee-free marginal upper bound
        // already fails to cover the flash-loan fee (see the simulation
        // reason below), which entails UNPROFITABLE_AFTER_FLASH_FEE
        // without any exact quote being attempted.
        "profitability_classification": "UNPROFITABLE_AFTER_FLASH_FEE",
        "fee_snapshot": null,
        "network_fee_lamports": null,
        "priority_fee_lamports": null,
        "jito_tip_lamports": null,
        "quote_slot": context.quote_slot,
        "all_quote_accounts_same_slot": true,
        "loan_mint": candidate.loan_mint,
        "flash_reserve": candidate.flash_reserve,
        "route_hop_count": candidate.route_hops.len(),
        "route_dexes": candidate.route_dexes,
        "route_pools": route_pools,
        "simulation": {
            "status": "skipped",
            "reason": "marginal spread upper bound rejected the route before exact sizing"
        },
        "rejection_diagnostics": {
            "marginal_spread_verdict": "Reject",
            "optimizer_attempted": false,
            "external_costs_evaluated": false,
            "exact_quote_attempted": false
        },
        "evaluation_timings_us": {
            "external_costs": 0,
            "bounded_exact_optimizer_pipeline": 0,
            "optimizer_exact_amount_evaluations": 0
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn evaluate_candidate_inner(
    urls: &[String],
    candidate: &Candidate,
    dex: &dyn DexAdapter,
    flash: &KaminoKlendAdapter,
    max_price_impact_limit_bps: u32,
    live_snapshot: &LiveSnapshotContext<'_>,
    monitored_keys: &mut HashSet<Pubkey>,
    used_account_digests: &mut Vec<UsedAccountDigest>,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let inner_started_at = Instant::now();
    validate_candidate_route(candidate)?;
    let mut base_keys = vec![
        candidate.flash_reserve,
        candidate.loan_mint,
        CLOCK_SYSVAR_ID,
    ];
    for hop in &candidate.route_hops {
        base_keys.extend([
            hop.pool,
            hop.direction.input_mint,
            hop.direction.output_mint,
        ]);
    }
    if let Some(wsol_reserve) = candidate.wsol_reserve {
        base_keys.push(wsol_reserve);
    }
    base_keys.sort_unstable();
    base_keys.dedup();
    monitored_keys.extend(
        base_keys
            .iter()
            .copied()
            .filter(|key| *key != CLOCK_SYSVAR_ID),
    );
    // Bootstrap only the route's fixed pool/mint/reserve set. Dynamic
    // TickArray/BinArray dependencies are discovered from these live pool
    // states below; cached dependency lists may contain absent optional PDAs.
    let bootstrap_keys = base_keys.clone();
    let bootstrap_snapshot_started_at = Instant::now();
    let bootstrap = live_or_rpc_snapshot_view(
        urls,
        &bootstrap_keys,
        &[],
        live_snapshot.max_staleness_slots,
        live_snapshot.account_store,
        live_snapshot.observed_ws_account_keys,
    )?;
    let bootstrap_snapshot_elapsed_us =
        u64::try_from(bootstrap_snapshot_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    bootstrap.coherent(0)?;

    // Validate the complete directed cycle against decoded on-chain mints and
    // hydrate only the forward swap direction of each hop (the exact-in quote
    // and composer never traverse the reverse direction). Skipping reverse
    // discovery halves BinArray/TickArray load and keeps routes inside the WS
    // subscription budget and single getMultipleAccounts batches.
    let initial_discovery_started_at = Instant::now();
    let mut initial_sets = Vec::with_capacity(candidate.route_hops.len());
    for (index, hop) in candidate.route_hops.iter().enumerate() {
        let _pair = dex.pool_mints(&hop.pool, &bootstrap)?;
        let verified = derive_leg_direction(
            dex,
            &hop.pool,
            &bootstrap,
            &hop.direction.input_mint,
            Some(&hop.direction.output_mint),
        )?;
        if verified != hop.direction {
            return Err(format!(
                "candidate route hop {index} direction differs from decoded pool mints"
            )
            .into());
        }
        initial_sets.push(dex.discover_account_keys(
            &hop.pool,
            &bootstrap,
            hop.direction.swap_for_y,
        )?);
    }
    let initial_all = combine_discovered_key_sets(&initial_sets);
    let initial_flash = flash.required_accounts(&candidate.flash_reserve, &bootstrap)?;
    let empty = DiscoveredKeys {
        required: Vec::new(),
        optional: Vec::new(),
    };
    let first_keys = merge_discovered_keys(&base_keys, &initial_all, &empty, &initial_flash);
    monitored_keys.extend(
        first_keys
            .iter()
            .copied()
            .filter(|key| *key != CLOCK_SYSVAR_ID),
    );
    let initial_account_discovery_elapsed_us =
        u64::try_from(initial_discovery_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    let discovery_view_reused_bootstrap = contains_all_sorted(&bootstrap_keys, &first_keys);
    let discovery_snapshot_started_at = Instant::now();
    let discovery_view = if discovery_view_reused_bootstrap {
        bootstrap.clone()
    } else {
        live_or_rpc_snapshot_view(
            urls,
            &first_keys,
            &initial_all.optional,
            live_snapshot.max_staleness_slots,
            live_snapshot.account_store,
            live_snapshot.observed_ws_account_keys,
        )?
    };
    let discovery_snapshot_elapsed_us = if discovery_view_reused_bootstrap {
        0
    } else {
        u64::try_from(discovery_snapshot_started_at.elapsed().as_micros()).unwrap_or(u64::MAX)
    };
    let discovery_view_keys = if discovery_view_reused_bootstrap {
        bootstrap_keys.as_slice()
    } else {
        first_keys.as_slice()
    };
    // Pools can legitimately move between the bootstrap read and dependency
    // hydration. The discovery_view is a newer coherent same-slot snapshot;
    // re-discover every direction from that state below. Only require the
    // pool to remain unchanged between this final dependency-discovery state
    // and the snapshot that will actually be used for quoting.

    // Re-discover after optional bitmap/tick extensions have been hydrated.
    let refined_discovery_started_at = Instant::now();
    let mut refined_sets = Vec::with_capacity(candidate.route_hops.len());
    for hop in &candidate.route_hops {
        let _pair = dex.pool_mints(&hop.pool, &discovery_view)?;
        refined_sets.push(dex.discover_account_keys(
            &hop.pool,
            &discovery_view,
            hop.direction.swap_for_y,
        )?);
    }
    let refined_all = combine_discovered_key_sets(&refined_sets);
    let refined_flash = flash.required_accounts(&candidate.flash_reserve, &discovery_view)?;
    let final_keys = merge_discovered_keys(&first_keys, &refined_all, &empty, &refined_flash);
    let mut final_optional_set = initial_all
        .optional
        .iter()
        .chain(refined_all.optional.iter())
        .copied()
        .collect::<HashSet<_>>();
    for required in refined_all.required.iter().chain(refined_flash.iter()) {
        final_optional_set.remove(required);
    }
    let final_optional_keys = final_optional_set.into_iter().collect::<Vec<_>>();
    monitored_keys.extend(
        final_keys
            .iter()
            .copied()
            .filter(|key| *key != CLOCK_SYSVAR_ID),
    );
    let refined_account_discovery_elapsed_us =
        u64::try_from(refined_discovery_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    let final_snapshot_reused_discovery_view =
        contains_all_sorted(discovery_view_keys, &final_keys);
    let final_snapshot_started_at = Instant::now();
    let view = if final_snapshot_reused_discovery_view {
        discovery_view.clone()
    } else {
        live_or_rpc_snapshot_view(
            urls,
            &final_keys,
            &final_optional_keys,
            live_snapshot.max_staleness_slots,
            live_snapshot.account_store,
            live_snapshot.observed_ws_account_keys,
        )?
    };
    let final_snapshot_elapsed_us = if final_snapshot_reused_discovery_view {
        0
    } else {
        u64::try_from(final_snapshot_started_at.elapsed().as_micros()).unwrap_or(u64::MAX)
    };
    let snapshot_fetch_calls = 1usize
        + usize::from(!discovery_view_reused_bootstrap)
        + usize::from(!final_snapshot_reused_discovery_view);
    view.coherent(0)?;

    let mut missing_keys: Vec<Pubkey> = refined_all
        .required
        .iter()
        .chain(refined_flash.iter())
        .copied()
        .filter(|key| view.get(key).is_none())
        .collect();
    missing_keys.sort_unstable();
    missing_keys.dedup();
    let mut recovered_via_targeted = false;
    let view = if missing_keys.is_empty() {
        view
    } else {
        let neg_cache = super::recovery::global_negative_cache();
        let now_check = std::time::Instant::now();
        if let Some((quarantined_key, q_reason)) = missing_keys
            .iter()
            .find_map(|k| neg_cache.check_quarantined(k, now_check).map(|r| (*k, r)))
        {
            neg_cache
                .deferred_routes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            neg_cache
                .recovery_suppressed
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            neg_cache
                .recovery_attempts_saved
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Err(format!(
                "required quote account missing from coherent snapshot (negative_cache_quarantined:{}): {quarantined_key}",
                q_reason.as_str()
            )
            .into());
        }
        let rec_tel = super::recovery::global_recovery_telemetry();
        // Phase 21 P0-2: label missing accounts from the actual pool states
        // in this snapshot (traversal-adjacent tick/bin arrays only) instead
        // of collapsing every miss to MissingUnknownAccount. DLMM bin-array
        // index = floor(active_bin_id / 70) (KB 01); Raydium CLMM tick-array
        // width = 60 * tick_spacing (arb-raydium TICK_ARRAY_SIZE=60).
        let (tick_array_pdas, bin_array_pdas) = {
            let mut tick_pdas: Vec<Pubkey> = Vec::new();
            let mut bin_pdas: Vec<Pubkey> = Vec::new();
            for (hop, dex_name) in candidate
                .route_hops
                .iter()
                .zip(candidate.route_dexes.iter())
            {
                let Some(pool_snap) = view.get(&hop.pool) else {
                    continue;
                };
                match *dex_name {
                    "Raydium-CLMM" => {
                        if let Ok(adapter) = arb_raydium::RaydiumClmmAdapter::mainnet(0) {
                            if let Ok(state) = adapter.decode_pool(pool_snap) {
                                let width = 60i32.saturating_mul(i32::from(state.tick_spacing));
                                if width > 0 {
                                    let base =
                                        state.tick_current.div_euclid(width).saturating_mul(width);
                                    for step in -8i32..=8 {
                                        let start = base.saturating_add(step.saturating_mul(width));
                                        let (pda, _) = Pubkey::find_program_address(
                                            &[
                                                b"tick_array",
                                                hop.pool.as_ref(),
                                                &start.to_be_bytes(),
                                            ],
                                            &arb_raydium::CLMM_PROGRAM_ID,
                                        );
                                        tick_pdas.push(pda);
                                    }
                                }
                            }
                        }
                    }
                    "Meteora-DLMM" => {
                        if let Ok(pair) = MeteoraDlmmAdapter::mainnet(0)
                            .and_then(|adapter| adapter.decode_lb_pair(pool_snap))
                        {
                            let active_index = i64::from(pair.active_id).div_euclid(70);
                            for step in -16i64..=16 {
                                let index = active_index.saturating_add(step);
                                let (pda, _) = Pubkey::find_program_address(
                                    &[b"bin_array", hop.pool.as_ref(), &index.to_le_bytes()],
                                    &MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID,
                                );
                                bin_pdas.push(pda);
                            }
                        }
                    }
                    _ => {}
                }
            }
            (tick_pdas, bin_pdas)
        };
        let route_pool_keys: Vec<Pubkey> =
            candidate.route_hops.iter().map(|hop| hop.pool).collect();
        let missing_classes: Vec<super::recovery::MissingAccountClass> = missing_keys
            .iter()
            .map(|key| {
                super::recovery::classify_missing_account(
                    key,
                    &route_pool_keys,
                    &tick_array_pdas,
                    &bin_array_pdas,
                )
            })
            .collect();
        for class in &missing_classes {
            rec_tel.record_missing(1, *class);
        }
        for key in &missing_keys {
            super::integrity::global_auditor()
                .record_missing_account(*key, "missing from coherent snapshot before recovery");
        }
        // Phase 21 P0-2: keep the permit's uniquely-owned keys. Keys already
        // in flight under another worker's recovery must not be recorded as
        // absent by this attempt when its fetch fails.
        let (permit, unique_new_keys) =
            super::recovery::try_acquire_recovery_permit(&missing_keys, rec_tel).map_err(
                |code| -> Box<dyn Error> {
                    format!(
                        "required quote account missing from coherent snapshot ({code}): {}",
                        missing_keys[0]
                    )
                    .into()
                },
            )?;
        let recovered_view = super::recovery::run_bounded_recovery(rec_tel, |_attempt| {
            // Re-fetch strictly the coherent view via existing provider/coalescer path.
            // Never mutates any previously captured immutable snapshot.
            let fresh = fetch_snapshot_view(urls, &final_keys).map_err(|e| e.to_string())?;
            fresh.coherent(0).map_err(|e| e.to_string())?;
            if let Some(still_missing) = refined_all
                .required
                .iter()
                .chain(refined_flash.iter())
                .find(|key| fresh.get(key).is_none())
            {
                return Err(format!(
                    "required quote account missing after recovery: {still_missing}"
                ));
            }
            Ok(fresh)
        });
        drop(permit);
        match recovered_view {
            Ok(fresh) => {
                let fresh_slot = Some(fresh.clock.slot.0);
                for key in &unique_new_keys {
                    neg_cache.invalidate_by_rpc(key, fresh_slot);
                }
                recovered_via_targeted = true;
                fresh
            }
            Err(code) => {
                let reason = super::recovery::NegativeAccountReason::from_recovery_code(code);
                if reason.is_cacheable() {
                    let obs_slot = Some(view.clock.slot.0);
                    let now_insert = std::time::Instant::now();
                    for key in &unique_new_keys {
                        let class = missing_keys
                            .iter()
                            .position(|candidate_key| candidate_key == key)
                            .and_then(|index| missing_classes.get(index).copied())
                            .unwrap_or(super::recovery::MissingAccountClass::MissingUnknownAccount);
                        neg_cache.record_absence(*key, None, class, reason, obs_slot, now_insert);
                    }
                }
                return Err(format!(
                    "required quote account missing from coherent snapshot ({code}): {}",
                    missing_keys[0]
                )
                .into());
            }
        }
    };
    for hop in &candidate.route_hops {
        if let Err(err) = ensure_pool_unchanged(&discovery_view, &view, &hop.pool) {
            let _ = super::integrity::certify_snapshot_before_quote(
                super::integrity::global_auditor(),
                &hop.pool.to_string(),
                &final_keys,
                &view,
                live_snapshot.account_store.head_slot(),
                0,
                live_snapshot.max_staleness_slots,
                false,
            );
            return Err(err);
        }
    }
    let cert_pool_label = candidate
        .route_hops
        .first()
        .map_or_else(|| candidate.pool_a.to_string(), |hop| hop.pool.to_string());
    // RC-04: certify every account actually loaded into the quote view,
    // including optional (expanded tick/bin-array) accounts that were
    // fetched; required-only certification left loaded optionals unverified.
    let mut cert_required_keys: Vec<Pubkey> = refined_all
        .required
        .iter()
        .chain(refined_flash.iter())
        .copied()
        .chain(
            final_optional_keys
                .iter()
                .copied()
                .filter(|key| view.get(key).is_some()),
        )
        .chain(std::iter::once(CLOCK_SYSVAR_ID))
        .collect();
    // Phase 21 P1-6: certify every account actually loaded into the quote
    // view, including optional accounts present for this route/direction.
    // Absent optional PDAs stay uncertified-by-design (not needed for this
    // traversal); present ones must not bypass owner/layout certification.
    for key in &final_optional_keys {
        if view.get(key).is_some() {
            cert_required_keys.push(*key);
        }
    }
    cert_required_keys.sort_unstable();
    cert_required_keys.dedup();
    let capture_ctx = super::immutable_snapshot::CaptureContext::from_live(
        cert_pool_label.clone(),
        live_snapshot.account_store.head_slot(),
        live_snapshot.max_staleness_slots,
    );
    let freshness_policy = super::immutable_snapshot::FreshnessPolicy::strict_default(
        live_snapshot.max_staleness_slots,
    );
    let immutable_snapshot = super::immutable_snapshot::capture_route_snapshot(
        super::integrity::global_auditor(),
        &cert_required_keys,
        &view,
        &capture_ctx,
    )
    .map_err(|err| -> Box<dyn Error> { err.to_string().into() })?;
    let certified_snapshot = super::immutable_snapshot::certify_snapshot(
        immutable_snapshot,
        super::integrity::global_auditor(),
        &freshness_policy,
        &capture_ctx,
    )
    .map_err(|err| -> Box<dyn Error> {
        format!("snapshot_certification_rejected: {err}").into()
    })?;
    if recovered_via_targeted {
        let rec_tel = super::recovery::global_recovery_telemetry();
        rec_tel
            .recovery_snapshot_recaptured
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        rec_tel
            .recovery_snapshot_certified
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        rec_tel
            .recovery_candidate_rescued
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let snapshot_age_at_quote_start_ms = certified_snapshot.age_ms();
    if !certified_snapshot.is_within_quote_start_budget(&freshness_policy) {
        super::immutable_snapshot::global_phase8_metrics()
            .record_rejection(super::immutable_snapshot::StaleDiscardReason::SnapshotTooOld);
        return Err(format!(
            "snapshot_too_old: age_at_quote_start={snapshot_age_at_quote_start_ms}ms max={}ms",
            freshness_policy.max_age_at_quote_start_ms
        )
        .into());
    }
    let snapshot_id = certified_snapshot.snapshot().snapshot_id;
    let snapshot_digest = certified_snapshot.snapshot().snapshot_digest;
    let snapshot_slot_skew = certified_snapshot.snapshot().slot_skew;
    let snapshot_account_count = certified_snapshot.snapshot().account_count;
    let snapshot_memory_bytes = certified_snapshot.snapshot().memory_bytes;
    let snapshot_data_revision_digest = certified_snapshot.snapshot().data_revision_digest;
    let snapshot_provider_provenance = certified_snapshot.snapshot().provider_provenance.clone();
    // Exact Quote consumes strictly `&SnapshotView` from `&CertifiedSnapshot`.
    // No reads from mutable `AccountStore` occur after this line.
    let view = certified_snapshot.view();
    let exact_quote_guard = super::immutable_snapshot::ExactQuoteSpanGuard::start(
        &certified_snapshot,
        candidate.route_hops.len(),
    );

    used_account_digests.clear();
    let mut oldest_snapshot_received_ns = u64::MAX;
    for key in view.keys() {
        if *key == CLOCK_SYSVAR_ID {
            continue;
        }
        if let Some(snap) = view.get(key) {
            oldest_snapshot_received_ns = oldest_snapshot_received_ns.min(snap.received_at_ns.0);
            used_account_digests.push((
                *key,
                snap.slot.0,
                raw_account_digest(&snap.owner, snap.data.as_ref()),
            ));
        }
    }
    used_account_digests.sort_unstable_by_key(|(k, _, _)| *k);
    let quote_age_ms = if oldest_snapshot_received_ns == u64::MAX {
        0
    } else {
        now_unix_ns().0.saturating_sub(oldest_snapshot_received_ns) / 1_000_000
    };

    let first_pool = candidate
        .route_hops
        .first()
        .ok_or("candidate route has no first hop")?
        .pool;
    let last_pool = candidate
        .route_hops
        .last()
        .ok_or("candidate route has no last hop")?
        .pool;
    let loop_def = ArbLoop {
        flash_reserve: candidate.flash_reserve,
        loan_mint: candidate.loan_mint,
        pool_a: first_pool,
        pool_b: last_pool,
    };
    let reserve_snapshot = view
        .get(&candidate.flash_reserve)
        .ok_or("Kamino reserve missing from coherent snapshot")?;
    let reserve_state = flash.decode_reserve(reserve_snapshot)?;
    if reserve_state.liquidity.mint_pubkey != candidate.loan_mint {
        return Err(format!(
            "Kamino reserve {} liquidity mint {} does not match candidate loan mint {}",
            candidate.flash_reserve, reserve_state.liquidity.mint_pubkey, candidate.loan_mint
        )
        .into());
    }
    let reserve_available = reserve_state.available_liquidity();
    if reserve_state.status() != 0
        || reserve_state.is_emergency_mode()
        || reserve_state.config.fees.flash_loan_fee_sf == u64::MAX
    {
        return Err(
            "Kamino reserve is inactive, in emergency mode, or has flash loans disabled".into(),
        );
    }
    if reserve_available == 0 {
        return Err("Kamino reserve has no available liquidity".into());
    }
    let min_loan_amount = configured_min_loan_amount()?;
    if min_loan_amount > reserve_available {
        return Err(format!("configured MIN_LOAN_AMOUNT {min_loan_amount} exceeds Kamino available liquidity {reserve_available}").into());
    }
    const KAMINO_FEE_SF_ONE: u64 = 1u64 << 60;
    let reserve_flash_loan_fee_sf = reserve_state.config.fees.flash_loan_fee_sf;
    let minimum_flash_loan_fee_sf = flash.minimum_flash_loan_fee_sf();
    let effective_flash_loan_fee_sf = reserve_flash_loan_fee_sf.max(minimum_flash_loan_fee_sf);
    let flash_loan_fee_source = if reserve_flash_loan_fee_sf >= minimum_flash_loan_fee_sf {
        "on_chain_reserve"
    } else {
        "local_conservative_floor"
    };
    let flash_fee_fraction = flash.flash_fee_fraction(&candidate.flash_reserve, view);
    if flash_fee_fraction != Some((effective_flash_loan_fee_sf, KAMINO_FEE_SF_ONE)) {
        return Err(format!(
            "Kamino flash-fee model mismatch: reserve_sf={reserve_flash_loan_fee_sf}, minimum_sf={minimum_flash_loan_fee_sf}, effective_sf={effective_flash_loan_fee_sf}, adapter_fraction={flash_fee_fraction:?}"
        )
        .into());
    }
    super::filter_gate::evaluate_candidate_static_gates(
        candidate.flash_reserve,
        candidate.loan_mint,
        &candidate.route_hops,
        dex,
        flash,
        view,
    )
    .map_err(|reason| format!("static_gate rejected route: {reason:?}"))?;
    // Ordered segment hops for the multi-hop marginal verdict. This runs for
    // every 2..=6 hop route before `external_costs()`; `Unknown` (missing
    // depth rate / fee input) never rejects and fails open to exact quoting,
    // while a `Reject` is a mathematical upper-bound proof that only the
    // two-hop bidirectional combination or this ordered verdict can produce.
    let segment_hops = candidate
        .route_hops
        .iter()
        .map(|hop| arb_strategy::segments::SegmentHop {
            pool: hop.pool,
            swap_for_y: hop.direction.swap_for_y,
        })
        .collect::<Vec<_>>();
    let route_marginal_verdict = if (2..=arb_strategy::graph::MAX_ROUTE_HOPS)
        .contains(&segment_hops.len())
    {
        flash_fee_fraction.map_or(SpreadVerdict::Unknown, |fee| {
            arb_strategy::segments::route_marginal_verdict(dex, view, &segment_hops, Some(fee), 0)
        })
    } else {
        SpreadVerdict::Unknown
    };
    let (marginal_spread_verdict, forward_verdict, reverse_verdict) =
        if candidate.route_hops.len() == 2 {
            if let Some(fee) = flash_fee_fraction {
                let reversed_loop = ArbLoop {
                    flash_reserve: loop_def.flash_reserve,
                    loan_mint: loop_def.loan_mint,
                    pool_a: loop_def.pool_b,
                    pool_b: loop_def.pool_a,
                };
                let fwd = marginal_spread_filter(&loop_def, dex, Some(fee), 0, view);
                let rev = marginal_spread_filter(&reversed_loop, dex, Some(fee), 0, view);
                let combined =
                    arb_strategy::evaluation::combine_bidirectional_marginal_verdicts(fwd, rev);
                (combined, fwd, rev)
            } else {
                (
                    SpreadVerdict::Unknown,
                    SpreadVerdict::Unknown,
                    SpreadVerdict::Unknown,
                )
            }
        } else if segment_hops.len() >= 2 {
            (
                route_marginal_verdict,
                route_marginal_verdict,
                SpreadVerdict::Unknown,
            )
        } else {
            (
                SpreadVerdict::Unknown,
                SpreadVerdict::Unknown,
                SpreadVerdict::Unknown,
            )
        };
    if marginal_spread_verdict == SpreadVerdict::Reject {
        let effective_flash_loan_fee_sf = flash_fee_fraction.map(|(numerator, _)| numerator);
        let mut rejected = marginal_spread_rejected_report(
            candidate,
            MarginalSpreadRejectContext {
                reserve_available,
                reserve_flash_loan_fee_sf: reserve_state.config.fees.flash_loan_fee_sf,
                minimum_flash_loan_fee_sf: flash.minimum_flash_loan_fee_sf(),
                effective_flash_loan_fee_sf,
                quote_slot: view.clock.slot.0,
                forward_verdict,
                reverse_verdict,
                route_marginal_verdict,
                adapter_verification_statuses: adapter_verification_statuses(candidate, dex),
            },
        );
        if let Some(obj) = rejected.as_object_mut() {
            obj.insert("snapshot_certified".to_string(), Value::Bool(true));
            obj.insert("snapshot_id".to_string(), serde_json::json!(snapshot_id));
            obj.insert(
                "snapshot_digest".to_string(),
                serde_json::json!(snapshot_digest.to_string()),
            );
            obj.insert(
                "snapshot_slot_skew".to_string(),
                serde_json::json!(snapshot_slot_skew),
            );
            obj.insert(
                "snapshot_account_count".to_string(),
                serde_json::json!(snapshot_account_count),
            );
            obj.insert(
                "snapshot_memory_bytes".to_string(),
                serde_json::json!(snapshot_memory_bytes),
            );
        }
        // Phase 21 P1-6: a marginal-spread rejection before any exact quote
        // is not a successful exact-quote span.
        exact_quote_guard.finish_failure();
        return Ok(rejected);
    }

    // Priority-fee writable set: route pools alone understate the locks of
    // the composed transaction (Kamino borrow/repay also write-locks the
    // reserve, lending market, mint and supply/fee vaults). Include the
    // flash source's required accounts, deduplicated via the canonical helper
    // shared with proactive Fee Oracle refresh (Phase 19).
    let route_pool_keys = {
        let hop_pools: Vec<Pubkey> = candidate.route_hops.iter().map(|hop| hop.pool).collect();
        let flash_keys = flash
            .required_accounts(&candidate.flash_reserve, view)
            .map_err(|error| -> Box<dyn Error> { error.to_string().into() })?;
        let keys = super::pricing::canonical_fee_writable_keys(
            &hop_pools,
            &flash_keys,
            candidate.loan_mint,
        );
        super::pricing::register_active_route_fee_keys(&keys);
        keys
    };
    let external_costs_started_at = Instant::now();
    let mut cost_quote = external_costs(
        urls,
        dex,
        flash,
        view,
        &loop_def,
        candidate.mid_mint,
        candidate.wsol_reserve,
        &route_pool_keys,
    )?;
    let external_costs_elapsed_us =
        u64::try_from(external_costs_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    let mut min_required_profit_raw = super::pricing::configured_minimum_profit_raw(
        candidate.loan_mint,
        cost_quote.costs.raw_per_lamport,
    )?;
    let mut max_notional_raw =
        super::pricing::configured_max_notional_raw(cost_quote.costs.raw_per_lamport)?;
    let mut max_loan_amount = reserve_available.min(max_notional_raw);
    if min_loan_amount > max_loan_amount {
        return Err(format!(
            "minimum loan amount {min_loan_amount} exceeds effective normalized notional / reserve cap {max_loan_amount}"
        )
        .into());
    }
    let mut modeled_costs = cost_quote.costs;

    // The scanner and live executor both use a bounded exact-quote search.
    // Every candidate is quoted against this coherent snapshot and ranked
    // after its own dynamic Jito tip; no continuous model point is treated as
    // an executable or globally optimal principal.
    let optimizer_started = Instant::now();
    let max_loan_size_evaluations = configured_scan_max_loan_size_evaluations()?;
    let max_route_hops = candidate
        .route_hops
        .len()
        .clamp(2, arb_strategy::graph::MAX_ROUTE_HOPS);
    let route = arb_strategy::graph::MultiHopRoute {
        flash_reserve: candidate.flash_reserve,
        loan_mint: candidate.loan_mint,
        hops: candidate.route_hops.clone(),
    };
    let run_sizing = |active_cost_quote: &super::pricing::ExternalCostQuote,
                      active_modeled_costs: &mut ExternalCosts,
                      upper_loan: u64|
     -> Result<arb_strategy::graph::MultiHopTipConvergence, Box<dyn Error>> {
        let tip_bps = active_cost_quote.jito_tip_profit_bps;
        let fixed_tip_lamports = active_modeled_costs.tip_lamports;
        arb_strategy::graph::converge_multi_hop_tip_with_sizing_scored_and_impact_limit(
            &route,
            flash,
            dex,
            view,
            SizingBounds {
                min_loan_amount,
                max_loan_amount: upper_loan,
            },
            max_loan_size_evaluations,
            active_modeled_costs,
            |gross_profit_raw| match tip_bps {
                Some(bps) => resolve_dynamic_tip(gross_profit_raw, bps, active_cost_quote)
                    .map_err(|error| arb_errors::ArbError::Optimizer(error.to_string())),
                None => Ok(fixed_tip_lamports),
            },
            4,
            Some(max_price_impact_limit_bps),
            |plan, modeled_tip_lamports| {
                let candidate_price_impacts = plan
                    .legs
                    .iter()
                    .map(|leg| leg.price_impact_bps)
                    .collect::<Vec<_>>();
                score_with_price_impact_guard(
                    &candidate_price_impacts,
                    plan.route.hops.len(),
                    max_price_impact_limit_bps,
                    || {
                        score_multi_hop_after_candidate_tip(
                            plan,
                            modeled_tip_lamports,
                            &candidate.loan_mint,
                            tip_bps,
                            fixed_tip_lamports,
                            active_cost_quote,
                        )
                    },
                )
            },
        )
        .map_err(|error| -> Box<dyn Error> {
            format!(
                "{error}; bounded exact multi-hop sizing failed closed; priority_fee_source={} priority_fee_samples={} priority_fee_percentile_bps={} jito_tip_source={} jito_tip_profit_bps={:?} valuation_source={} valuation_fallback_reason={:?} costs_incomplete_reasons={:?} base_network_fee_lamports={} priority_fee_lamports={} configured_jito_tip_lamports={} external_cost_total_lamports={}",
                active_cost_quote.priority_fee_source,
                active_cost_quote.priority_fee_sample_count,
                active_cost_quote.priority_fee_percentile_bps,
                active_cost_quote.jito_tip_source,
                active_cost_quote.jito_tip_profit_bps,
                active_cost_quote.valuation_source,
                active_cost_quote.valuation_fallback_reason,
                active_cost_quote.incomplete_reasons(),
                active_cost_quote.costs.network_fee_lamports,
                active_cost_quote.costs.priority_fee_lamports,
                active_cost_quote.costs.tip_lamports,
                active_cost_quote.costs.total_lamports().unwrap_or(u64::MAX)
            )
            .into()
        })
    };

    let mut convergence = match run_sizing(&cost_quote, &mut modeled_costs, max_loan_amount) {
        Ok(value) => value,
        Err(error) => {
            let reason = error.to_string();
            let rejection_code = arb_errors::classify_rejection_text(&reason).code;
            exact_quote_guard.finish_failure();
            return Ok(serde_json::json!({
                "status": "quote_rejected",
                "rejection_code": rejection_code,
                "reason": reason,
                "loan_mint": candidate.loan_mint,
                "pool_a": candidate.pool_a,
                "pool_b": candidate.pool_b,
                "quote_slot": view.clock.slot.0,
                "all_quote_accounts_same_slot": true,
                "snapshot_certified": true,
                "snapshot_id": snapshot_id,
                "snapshot_digest": snapshot_digest.to_string(),
                "snapshot_slot_skew": snapshot_slot_skew,
                "snapshot_account_count": snapshot_account_count,
                "snapshot_memory_bytes": snapshot_memory_bytes,
                "snapshot_age_ms_at_quote_start": snapshot_age_at_quote_start_ms,
                "snapshot_age_ms_at_quote_end": certified_snapshot.age_ms(),
                "snapshot_provider_provenance": snapshot_provider_provenance,
            }));
        }
    };

    // Scope Lock #2 (Conditional Sync Priority Fee): only if the exact quote is
    // gross-positive AND priority fee lacked a fresh market observation, fetch
    // bounded <=400ms live priority fee once, rebuild ONE immutable FeeSnapshot,
    // and recompute net sizing using that unified immutable snapshot.
    if convergence.plan.gross_profit_raw > 0
        && !cost_quote.costs_complete
        && cost_quote
            .priority_fee_status
            .eligible_for_conditional_sync()
    {
        if let Ok(refreshed) = super::pricing::sync_refresh_external_costs_on_gross_positive(
            urls,
            &route_pool_keys,
            &cost_quote,
        ) {
            if refreshed.priority_fee_status.is_fresh_market_observation() {
                cost_quote = refreshed;
                min_required_profit_raw = super::pricing::configured_minimum_profit_raw(
                    candidate.loan_mint,
                    cost_quote.costs.raw_per_lamport,
                )?;
                max_notional_raw =
                    super::pricing::configured_max_notional_raw(cost_quote.costs.raw_per_lamport)?;
                max_loan_amount = reserve_available.min(max_notional_raw);
                modeled_costs = cost_quote.costs;
                if min_loan_amount <= max_loan_amount {
                    convergence = run_sizing(&cost_quote, &mut modeled_costs, max_loan_amount)?;
                }
            }
        }
    }
    let route_quote_count = convergence.plan.legs.len();
    let elapsed_ns = u64::try_from(optimizer_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    super::snapshot::record_stage_sample("quote_execution_cpu", Duration::from_nanos(elapsed_ns));
    let bounded = BoundedExactSizingReport {
        plan: convergence.plan,
        candidates_evaluated: convergence.candidates_evaluated,
        candidates_infeasible: convergence.candidates_infeasible,
        price_impact_rejected: convergence.price_impact_rejected,
        price_impact_unknown: convergence.price_impact_unknown,
        tip_convergence_passes: convergence.passes,
        exact_selected_route_quotes: route_quote_count,
        analytical_seed: convergence.analytical_seed,
        continuous_model_maximum_proven: convergence.continuous_model_maximum_proven,
        evaluation_budget: convergence.evaluation_budget,
        evaluation_budget_exhausted: convergence.evaluation_budget_exhausted,
        analytical_curve_segments: convergence.analytical_curve_segments,
        elapsed_ns,
    };
    let bounded_optimizer_pipeline_elapsed_us = bounded.elapsed_ns / 1_000;
    let costs_complete = cost_quote.costs_complete;
    // Final per-evaluation fee snapshot: tip convergence may have repriced
    // the tip from the selected quote (with route re-verification inside
    // convergence), so rebuild the snapshot from the plan's committed fee
    // ledger instead of mutating the optimizer's snapshot.
    let final_tip_lamports = bounded
        .plan
        .fee_ledger
        .entries()
        .iter()
        .filter(|entry| entry.component == arb_types::FeeComponent::JitoTipLamports)
        .map(|entry| u64::try_from(entry.raw).unwrap_or(u64::MAX))
        .sum();
    let final_fee_snapshot = if final_tip_lamports == cost_quote.fee_snapshot.jito_tip_lamports {
        cost_quote.fee_snapshot.clone()
    } else {
        cost_quote
            .fee_snapshot
            .with_jito_tip(final_tip_lamports, "jito-dynamic-tip-convergence")
    };
    // ATA rent is never deducted from route profit: missing ATAs are wallet
    // inventory state handled at execution (`arb_tx::AtaInventory`), not a
    // trading expense. Selection, ranking and the profit floor below use
    // `plan.net_profit_raw` (flash fee, DEX fees, base/priority/tip only)
    // unchanged by any ATA creation requirement.
    let route_execution_price_x64 = bounded.plan.route_execution_price_x64();
    let route_spot_price_x64 = bounded.plan.route_spot_price_x64();
    let route_price_impact_bps = bounded.plan.route_price_impact_bps();
    let price_impact_observations = bounded
        .plan
        .legs
        .iter()
        .map(|leg| leg.price_impact_bps)
        .collect::<Vec<_>>();
    let price_impact_guard = check_price_impact_bps(
        &price_impact_observations,
        bounded.plan.route.hops.len(),
        max_price_impact_limit_bps,
    );
    let price_impact_guard_status = match &price_impact_guard {
        Ok(_) => "within_limit",
        Err(RiskRejection::PriceImpactLimit { .. }) => "rejected_limit",
        Err(RiskRejection::PriceImpactUnavailable { .. }) => "unknown",
        Err(_) => "rejected",
    };
    let best_profitable_loan_amount = bounded.selected_profitable_loan_amount();
    let selected_candidate_loan_amount = if costs_complete
        && price_impact_guard.is_ok()
        && bounded.plan.net_profit_raw > 0
        && bounded.plan.net_profit_raw >= min_required_profit_raw
    {
        best_profitable_loan_amount
    } else {
        None
    };

    let costs = &modeled_costs;

    let selected_hop_a = bounded
        .plan
        .route
        .hops
        .first()
        .ok_or("bounded exact-quote search returned an empty route")?;
    let selected_hop_b = bounded
        .plan
        .route
        .hops
        .last()
        .ok_or("bounded exact-quote search returned an empty route")?;
    let selected_pool_a = selected_hop_a.pool;
    let selected_pool_b = selected_hop_b.pool;
    let selected_mid_mint = selected_hop_a.direction.output_mint;
    let loan_mint_decimals = dex
        .mint_identity(&selected_pool_a, view, &candidate.loan_mint)?
        .decimals;
    let mid_mint_decimals = dex
        .mint_identity(&selected_pool_a, view, &selected_mid_mint)?
        .decimals;
    let route_dex_for_pool = |pool: Pubkey| {
        candidate
            .route_hops
            .iter()
            .position(|hop| hop.pool == pool)
            .and_then(|index| candidate.route_dexes.get(index).copied())
            .unwrap_or("Unknown")
    };
    let selected_pool_a_dex = route_dex_for_pool(selected_pool_a);
    let selected_pool_b_dex = route_dex_for_pool(selected_pool_b);
    let selected_route_dexes = bounded
        .plan
        .route
        .hops
        .iter()
        .map(|hop| route_dex_for_pool(hop.pool))
        .collect::<Vec<_>>();
    let selected_route_hop_count = bounded.plan.route.hops.len();
    let selected_route_steps = bounded
        .plan
        .route
        .hops
        .iter()
        .zip(bounded.plan.legs.iter())
        .enumerate()
        .map(|(index, (hop, quote))| {
            serde_json::json!({
                "hop_index": index,
                "pool": hop.pool,
                "dex": selected_route_dexes.get(index).copied().unwrap_or("Unknown"),
                "input_mint": hop.direction.input_mint,
                "output_mint": hop.direction.output_mint,
                "swap_for_y": format!("{:?}", hop.direction.swap_for_y),
                "amount_in_raw": quote.consumed_input,
                "amount_out_raw": quote.amount_out,
                "fee_raw": quote.fee,
                "protocol_fee_raw": quote.protocol_fee,
                "creator_fee_raw": quote.creator_fee,
                "input_transfer_fee_raw": quote.input_transfer_fee,
                "output_transfer_fee_raw": quote.output_transfer_fee,
                "required_account_count": quote.required_accounts.len(),
                "price_impact_bps": quote.price_impact_bps,
                "next_initialized_tick": quote.next_initialized_tick,
                "end_bin": quote.end_bin
            })
        })
        .collect::<Vec<_>>();
    let selected_route_pool_depths = bounded
        .plan
        .route
        .hops
        .iter()
        .enumerate()
        .map(|(index, hop)| {
            let depth = dex.depth_profile(&hop.pool, view, hop.direction.swap_for_y);
            let boundary_count = dex
                .depth_boundaries(&hop.pool, view, hop.direction.swap_for_y)
                .map_or(0, |boundaries| boundaries.len());
            serde_json::json!({
                "hop_index": index,
                "pool": hop.pool,
                "dex": selected_route_dexes.get(index).copied().unwrap_or("Unknown"),
                "mechanism": format!("{:?}", dex.mechanism(&hop.pool, view)),
                "absorbable_input_hint_raw": depth.map(|profile| profile.absorbable_input.to_string()),
                "first_step_depth_raw": depth.map(|profile| profile.first_step_depth),
                "step_bps": depth.map(|profile| profile.step_bps),
                "depth_boundary_count": boundary_count
            })
        })
        .collect::<Vec<_>>();
    let leg_a_marginal_rate = dex
        .depth_profile(&selected_pool_a, view, selected_hop_a.direction.swap_for_y)
        .and_then(|depth| depth.rate());
    let leg_b_marginal_rate = dex
        .depth_profile(&selected_pool_b, view, selected_hop_b.direction.swap_for_y)
        .and_then(|depth| depth.rate());
    // The shim is the executor's 2-pool tracking projection (admission,
    // observability, pending tracking); totals stay the exact multi-hop
    // values. Real N-hop composition happens in arb-tx
    // (`compose_multi_hop_flash_arb`) and is exercised end-to-end by
    // `simulate_multi_hop_plan` before any submission decision.
    let plan = bounded.plan.execution_shim();

    let gross_edge_bps = edge_bps(plan.gross_profit_raw, plan.loan_amount);
    let after_modeled_costs_edge_bps = edge_bps(plan.net_profit_raw, plan.loan_amount);
    let actual_leg_a_rate = (
        u128::from(plan.leg_a.amount_out),
        u128::from(plan.leg_a.consumed_input),
    );
    let actual_leg_b_rate = (
        u128::from(plan.leg_b.amount_out),
        u128::from(plan.leg_b.consumed_input),
    );
    let mut status = classify_profit(plan.net_profit_raw, costs_complete);
    if plan.net_profit_raw > 0 && costs_complete {
        status = if plan.net_profit_raw < min_required_profit_raw {
            "positive_candidate_below_minimum_net_profit_floor"
        } else {
            match &price_impact_guard {
                Err(RiskRejection::PriceImpactLimit { .. }) => "price_impact_rejected",
                Err(RiskRejection::PriceImpactUnavailable { .. }) => "price_impact_unknown",
                Err(_) => "price_impact_rejected",
                Ok(_) => "positive_candidate_bounded_exact_search_not_global_proof",
            }
        };
    }
    let net_profit = if costs_complete {
        serde_json::Value::String(plan.net_profit_raw.to_string())
    } else {
        serde_json::Value::Null
    };
    let is_sol_loan = candidate.loan_mint == WSOL_MINT && loan_mint_decimals == 9;
    let sol_amount = |raw: i128| is_sol_loan.then(|| format_sol_from_lamports(raw));
    let simulation = if selected_candidate_loan_amount.is_some() {
        if scan_simulate_enabled() {
            match std::env::var("SCAN_SIMULATION_PAYER") {
                Ok(payer) if !payer.trim().is_empty() => {
                    if selected_route_hop_count > 2 {
                        match ensure_multi_hop_simulation_prerequisites_with_pre_balance(
                            urls,
                            &payer,
                            &bounded.plan.route,
                            view,
                        ) {
                            Err(error) => {
                                status = "positive_candidate_simulation_failed";
                                serde_json::json!({"status": "failed", "reason": error.to_string()})
                            }
                            Ok((accounts, pre_balance)) => {
                                match simulate_multi_hop_plan_with_pre_balance(
                                    urls,
                                    &accounts,
                                    flash,
                                    dex,
                                    view,
                                    &bounded.plan,
                                    costs,
                                    Some(pre_balance),
                                ) {
                                    Ok(result) => {
                                        if result["status"].as_str() == Some("passed") {
                                            status = "positive_candidate_simulation_passed";
                                        } else {
                                            status = "positive_candidate_simulation_failed";
                                        }
                                        result
                                    }
                                    Err(error) => {
                                        status = "positive_candidate_simulation_failed";
                                        serde_json::json!({"status":"failed","reason":error.to_string()})
                                    }
                                }
                            }
                        }
                    } else {
                        match ensure_simulation_prerequisites_with_pre_balance(
                            urls, &payer, &plan, view,
                        ) {
                            Ok((accounts, pre_balance)) => {
                                match simulate_flash_plan_with_pre_balance(
                                    urls,
                                    flash,
                                    dex,
                                    view,
                                    &plan,
                                    costs,
                                    &accounts,
                                    Some(pre_balance),
                                ) {
                                    Ok(result) => {
                                        if result["status"].as_str() == Some("passed") {
                                            status = "positive_candidate_simulation_passed";
                                        } else {
                                            status = "positive_candidate_simulation_failed";
                                        }
                                        result
                                    }
                                    Err(error) => {
                                        status = "positive_candidate_simulation_failed";
                                        serde_json::json!({"status":"failed","reason":error.to_string()})
                                    }
                                }
                            }
                            Err(error) => {
                                status = "positive_candidate_simulation_failed";
                                serde_json::json!({"status": "failed", "reason": error.to_string()})
                            }
                        }
                    }
                }
                _ => serde_json::json!({
                    "status":"not_configured",
                    "reason":"SCAN_SIMULATION_PAYER is required; use a funded Devnet test wallet with both token ATAs"
                }),
            }
        } else {
            serde_json::json!({"status":"not_requested"})
        }
    } else {
        let reason = if plan.net_profit_raw <= 0 {
            "no_evaluated_loan_size_has_positive_profit_after_modeled_costs"
        } else if plan.net_profit_raw < min_required_profit_raw {
            "positive_candidate_below_minimum_net_profit_floor"
        } else if !cost_quote.costs_complete {
            "external_cost_inputs_are_incomplete"
        } else {
            match &price_impact_guard {
                Err(RiskRejection::PriceImpactLimit { .. }) => "maximum_price_impact_exceeded",
                Err(RiskRejection::PriceImpactUnavailable { .. }) => {
                    "price_impact_unknown_for_one_or_more_hops"
                }
                Err(_) => "price_impact_guard_rejected",
                Ok(_) => "no_positive_candidate_in_bounded_exact_quote_search",
            }
        };
        serde_json::json!({"status":"skipped","reason":reason})
    };

    let mut rejection_reasons = Vec::<&str>::new();
    if selected_candidate_loan_amount.is_none() {
        if plan.net_profit_raw <= 0 {
            rejection_reasons
                .push("no_evaluated_loan_size_has_positive_profit_after_modeled_costs");
        } else if plan.net_profit_raw < min_required_profit_raw {
            rejection_reasons.push("positive_candidate_below_minimum_net_profit_floor");
        }
        if !cost_quote.costs_complete {
            rejection_reasons.push("external_cost_inputs_are_incomplete");
        }
        match &price_impact_guard {
            Err(RiskRejection::PriceImpactLimit { .. }) => {
                rejection_reasons.push("maximum_price_impact_exceeded");
            }
            Err(RiskRejection::PriceImpactUnavailable { .. }) => {
                rejection_reasons.push("price_impact_unknown_for_one_or_more_hops");
            }
            Err(_) => rejection_reasons.push("price_impact_guard_rejected"),
            Ok(_) => {}
        }
        if marginal_spread_verdict == SpreadVerdict::Reject {
            rejection_reasons.push("fee_free_marginal_prices_do_not_cover_the_flash_loan_fee");
        }
    }
    let rejection_reason = rejection_reasons.first().copied();
    // Anomaly-1 audit fields: ratio + ceiled cost conversion actually
    // subtracted in the winning plan. `bounded.plan.cost_lamports` is the
    // lamport total priced into that plan and `costs.raw_per_lamport` is
    // the valuation ratio its economics used, so
    // `net_profit_raw == gross_profit_raw - cost_in_loan_raw` (gross is
    // already post-repayment) is reconstructable from the report alone.
    let (raw_per_lamport_num, raw_per_lamport_den, cost_in_loan_raw) = report_audit_cost_fields(
        bounded.plan.cost_lamports,
        &candidate.loan_mint,
        costs.raw_per_lamport,
    );
    let rejection_diagnostics = serde_json::json!({
        "best_evaluated_loan_amount_raw": plan.loan_amount,
        "best_evaluated_profit_after_modeled_costs_raw": plan.net_profit_raw.to_string(),
        "optimizer_candidate_budget": max_loan_size_evaluations,
        "optimizer_effective_candidate_budget": bounded.evaluation_budget,
        "optimizer_candidates_evaluated": bounded.candidates_evaluated,
        "optimizer_candidates_infeasible": bounded.candidates_infeasible,
        "optimizer_price_impact_rejected_candidates": bounded.price_impact_rejected,
        "optimizer_price_impact_unknown_candidates": bounded.price_impact_unknown,
        "optimizer_exact_selected_route_quotes": bounded.exact_selected_route_quotes,
        "max_price_impact_bps": bounded.plan.max_price_impact_bps,
        "route_execution_price_x64": route_execution_price_x64.map(|value| value.to_string()),
        "route_spot_price_x64": route_spot_price_x64.map(|value| value.to_string()),
        "route_price_impact_bps": route_price_impact_bps,
        "max_price_impact_limit_bps": max_price_impact_limit_bps,
        "price_impact_guard_status": price_impact_guard_status,
        "price_impact_guard_error": price_impact_guard.as_ref().err().map(ToString::to_string),
        "marginal_spread_verdict": format!("{marginal_spread_verdict:?}"),
        "marginal_spread_reject_reason": if marginal_spread_verdict == SpreadVerdict::Reject {
            Some("fee_free_marginal_prices_do_not_cover_the_flash_loan_fee")
        } else {
            None
        },
        "costs_complete": cost_quote.costs_complete,
        "costs_incomplete_reasons": if cost_quote.costs_complete {
            Vec::<String>::new()
        } else {
            vec!["external_cost_inputs_are_incomplete".to_string()]
        }
    });

    let optimality_status = if bounded.continuous_model_maximum_proven {
        "continuous_model_seed_proven_exact_quote_ranked"
    } else if bounded.evaluation_budget_exhausted {
        "bounded_exact_search_budget_exhausted"
    } else {
        "bounded_exact_search_completed"
    };
    let exact_candidate_search_diagnostics = serde_json::json!({
        "algorithm": "depth_aware_log_grid_boundary_sampling_multipeak_segment_guarded_golden_refinement",
        "golden_section_max_iterations": null,
        "golden_section_bound": "evaluation_budget_and_interval_width_gt_3",
        "golden_section_integer_arithmetic": true,
        "golden_section_requires_stable_tick_bin_signature": true,
        "golden_section_multi_peak_brackets": true,
        // Effective last-pass budget reported by the sizing engine
        // (arb-strategy clamps the configured value on its fast/fallback
        // paths); `configured_candidate_budget` preserves the raw config
        // input so `candidate_budget` never claims the unclamped value.
        "candidate_budget": bounded.evaluation_budget,
        "effective_candidate_budget": bounded.evaluation_budget,
        "configured_candidate_budget": max_loan_size_evaluations,
        "candidates_evaluated": bounded.candidates_evaluated,
        "candidates_infeasible": bounded.candidates_infeasible,
        "price_impact_rejected_candidates": bounded.price_impact_rejected,
        "price_impact_unknown_candidates": bounded.price_impact_unknown,
        "tip_convergence_passes": bounded.tip_convergence_passes,
        "exact_selected_route_quotes": bounded.exact_selected_route_quotes,
        "analytical_seed": bounded.analytical_seed,
        "continuous_model_maximum_proven": bounded.continuous_model_maximum_proven,
        "evaluation_budget_exhausted": bounded.evaluation_budget_exhausted,
        "optimality_status": optimality_status,
        "raw_integer_domain_exhaustively_proven": false
    });

    let fee_snapshot_json = serde_json::json!({
        "base_fee_lamports": final_fee_snapshot.base_fee_lamports,
        "priority_fee_lamports": final_fee_snapshot.priority_fee_lamports,
        "jito_tip_lamports": final_fee_snapshot.jito_tip_lamports,
        "total_lamports": final_fee_snapshot.total_lamports().ok(),
        "transaction_version": final_fee_snapshot.transaction_version.label(),
        "signature_count": final_fee_snapshot.signature_count,
        "compute_unit_limit": final_fee_snapshot.compute_unit_limit,
        "priority_fee_source": final_fee_snapshot.priority_fee_source,
        "priority_fee_status": cost_quote.priority_fee_status.as_str(),
        "priority_fee_provider": cost_quote.priority_fee_provider,
        "priority_fee_observation_timestamp_ms": cost_quote.priority_fee_observation_timestamp_ms,
        "priority_fee_observation_slot": cost_quote.priority_fee_observation_slot,
        "priority_fee_sample_age_ms": cost_quote.priority_fee_sample_age_ms,
        "priority_fee_raw_cu_price_micro_lamports": cost_quote.priority_fee_raw_cu_price_micro_lamports,
        "priority_fee_budget_capped": cost_quote.priority_fee_budget_capped,
        "jito_tip_source": final_fee_snapshot.jito_tip_source,
        "jito_tip_status": cost_quote.jito_tip_status,
        "jito_tip_applicable": cost_quote.jito_tip_applicable,
        "observation_timestamp_ms": final_fee_snapshot.observation_timestamp_ms,
        "observation_slot": view.clock.slot.0,
        "bundle_enabled": final_fee_snapshot.bundle_enabled,
        "kamino_flash_loan_fee_source": flash_loan_fee_source,
        "kamino_flash_loan_fee_floor_applied": reserve_flash_loan_fee_sf < minimum_flash_loan_fee_sf,
        "kamino_reserve_flash_loan_fee_sf": reserve_flash_loan_fee_sf,
        "kamino_minimum_flash_loan_fee_sf": minimum_flash_loan_fee_sf,
        "ata_rent_deducted_from_route_profit": false,
        "costs_complete": costs_complete,
        "costs_incomplete_reasons": cost_quote.incomplete_reasons(),
        "typed_costs_incomplete_reasons": cost_quote.typed_incomplete_reasons(),
        "priority_fee_basis": cost_quote.priority_fee_basis,
        "priority_fee_floor_applied": cost_quote.priority_fee_basis == "sample_floored_to_fallback",
        "fallback_flags": {
            "priority_fallback": final_fee_snapshot.fallback_flags.priority_fallback,
            "priority_stale": final_fee_snapshot.fallback_flags.priority_stale,
            "tip_stale_or_unavailable": final_fee_snapshot.fallback_flags.tip_stale_or_unavailable,
            "base_fee_defaulted": final_fee_snapshot.fallback_flags.base_fee_defaulted,
        }
    });
    // Unified profitability classification (see
    // `arb_strategy::classify_profitability`). This point is only reached
    // with a slot-coherent snapshot (`view.coherent(0)?` gates quoting
    // above; stale candidates error out before evaluation), a non-empty
    // bounded route, and a completed exact-quote plan — structural
    // inputs reflect exactly that. The standalone scanner owns no wallet
    // ATA inventory, so funding is unknown (never assumed insufficient);
    // the bot executor's inventory gate owns that decision. ATA rent is
    // never part of any stage value.
    let jito_tip_loan_raw = arb_strategy::convert_costs_conservative(
        final_tip_lamports,
        &candidate.loan_mint,
        cost_quote.costs.raw_per_lamport,
    )
    .map(|v| i128::try_from(v).unwrap_or(0))
    // Only reachable for non-WSOL loans without a valuation ratio; the
    // after-network stage then equals net (documented approximation,
    // affects only the funnel label, never any amount).
    .unwrap_or(0);
    let after_network_fees_raw = plan
        .net_profit_raw
        .checked_add(jito_tip_loan_raw)
        .unwrap_or(plan.net_profit_raw);
    let profitability_classification =
        arb_strategy::classify_profitability(&arb_strategy::ProfitabilityInputs {
            route_valid: true,
            market_fresh: true,
            exact_quote_ok: plan.gross_edge_raw().is_some(),
            liquidity_ok: !matches!(
                price_impact_guard,
                Err(RiskRejection::PriceImpactLimit { .. })
            ),
            borrow_liquidity_ok: bounded.plan.loan_amount > 0,
            wallet_funding_known_insufficient: false,
            optimizer_verified: !bounded.evaluation_budget_exhausted,
            simulation_verified: status == "positive_candidate_simulation_passed",
            gross_edge_raw: plan.gross_edge_raw().unwrap_or(plan.gross_profit_raw),
            after_flash_fee_raw: plan.gross_profit_raw,
            after_network_fees_raw,
            net_profit_raw: plan.net_profit_raw,
            min_required_net_raw: min_required_profit_raw,
        });
    let fee_and_optimizer_diagnostics = serde_json::json!({
        "profitability_classification": profitability_classification.as_str(),
        "profitability_stage_gross_edge_raw": plan
            .gross_edge_raw()
            .unwrap_or(plan.gross_profit_raw)
            .to_string(),
        "profitability_stage_after_flash_fee_raw": plan.gross_profit_raw.to_string(),
        "profitability_stage_after_network_fees_raw": after_network_fees_raw.to_string(),
        "fee_snapshot": fee_snapshot_json.clone(),
        "priority_fee_source": cost_quote.priority_fee_source,
        "priority_fee_sample_count": cost_quote.priority_fee_sample_count,
        "priority_fee_percentile_bps": cost_quote.priority_fee_percentile_bps,
        "priority_fee_basis": cost_quote.priority_fee_basis,
        "ata_rent_deducted_from_route_profit": false,
        "trading_net_profit_lamports": bounded.plan.net_profit_lamports(cost_quote.costs.raw_per_lamport).map(|v| v.to_string()),
        "jito_tip_source": cost_quote.jito_tip_source,
        "jito_tip_profit_bps": cost_quote.jito_tip_profit_bps,
        "jito_tip_repriced_from_selected_quote": true,
        "jito_tip_cap_lamports": cost_quote.max_tip_lamports,
        "jito_tip_minimum_lamports": cost_quote.min_jito_tip_lamports,
        "valuation_fallback_reason": cost_quote.valuation_fallback_reason,
        "priority_fee_writable_account_count": route_pool_keys.len(),
        "max_notional_raw_env": std::env::var("MAX_NOTIONAL_RAW").ok(),
        "max_notional_lamports_env": std::env::var("MAX_NOTIONAL_LAMPORTS").ok(),
        "min_loan_amount_raw": min_loan_amount,
        "max_loan_amount_raw": max_loan_amount,
        "candidate_budget": max_loan_size_evaluations,
        "amount_candidate_search_enabled": true
    });

    let mut sorted_monitored_keys = monitored_keys
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    sorted_monitored_keys.sort_unstable();

    // Build the JSON object incrementally so macro expansion stays O(1) depth
    // regardless of field count and never trips crate recursion_limit.
    let mut report = serde_json::Map::with_capacity(96);
    macro_rules! put {
        ($key:literal, $val:expr) => {
            report.insert($key.to_string(), serde_json::json!($val));
        };
    }

    put!("status", status);
    put!(
        "min_net_profit_floor_raw",
        min_required_profit_raw.to_string()
    );
    put!("reason", rejection_reason);
    put!("rejection_reason", rejection_reason);
    put!("rejection_reasons", rejection_reasons);
    put!("rejection_diagnostics", rejection_diagnostics);
    put!("simulation", simulation);
    put!("max_price_impact_bps", bounded.plan.max_price_impact_bps);
    put!(
        "route_execution_price_x64",
        route_execution_price_x64.map(|value| value.to_string())
    );
    put!(
        "route_spot_price_x64",
        route_spot_price_x64.map(|value| value.to_string())
    );
    put!("route_price_impact_bps", route_price_impact_bps);
    put!("max_price_impact_limit_bps", max_price_impact_limit_bps);
    put!("price_impact_guard_status", price_impact_guard_status);
    put!(
        "price_impact_guard_error",
        price_impact_guard.as_ref().err().map(ToString::to_string)
    );
    put!("loan_mint", candidate.loan_mint);
    put!(
        "profit_currency",
        if is_sol_loan { "SOL" } else { "loan_mint" }
    );
    put!("profit_currency_mint", candidate.loan_mint);
    put!("profit_currency_decimals", loan_mint_decimals);
    put!("optimal_loan_amount_sol", None::<String>);
    put!(
        "selected_candidate_loan_amount_sol",
        if is_sol_loan {
            selected_candidate_loan_amount
                .map(|amount| format_sol_from_lamports(i128::from(amount)))
        } else {
            None
        }
    );
    put!(
        "best_evaluated_loan_amount_sol",
        if is_sol_loan {
            sol_amount(i128::from(plan.loan_amount))
        } else {
            None
        }
    );
    put!(
        "best_evaluated_loan_amount_in_loan_mint_raw",
        plan.loan_amount.to_string()
    );
    put!(
        "total_repayment_sol",
        if is_sol_loan {
            sol_amount(i128::from(plan.total_repayment))
        } else {
            None
        }
    );
    put!(
        "total_repayment_in_loan_mint_raw",
        plan.total_repayment.to_string()
    );
    put!(
        "gross_profit_sol",
        if is_sol_loan {
            sol_amount(plan.gross_profit_raw)
        } else {
            None
        }
    );
    put!(
        "gross_profit_in_loan_mint_raw",
        plan.gross_profit_raw.to_string()
    );
    put!(
        "profit_after_modeled_costs_sol",
        if is_sol_loan {
            sol_amount(plan.net_profit_raw)
        } else {
            None
        }
    );
    put!(
        "profit_after_modeled_costs_in_loan_mint_raw",
        plan.net_profit_raw.to_string()
    );
    // Canonical accounting currency: lamports (single numeraire for
    // cross-route ranking). Null when no valuation ratio is available.
    put!(
        "profit_lamports",
        bounded
            .plan
            .net_profit_lamports(costs.raw_per_lamport)
            .map(|value| value.to_string())
    );
    put!(
        "gross_profit_lamports",
        bounded
            .plan
            .gross_profit_lamports(costs.raw_per_lamport)
            .map(|value| value.to_string())
    );
    // Anomaly-1 audit fields (additive): the valuation ratio and the
    // ceiled external cost actually subtracted, so
    // `net_profit_raw == gross_profit_raw - cost_in_loan_raw` holds from
    // the report alone (gross is post-repayment, i.e. the flash fee is
    // already inside it; equivalently
    // `net == (gross + flash_fee) - flash_fee - cost_in_loan_raw`).
    // WSOL loans carry the pricing identity ratio (1, 1) here; when no
    // valuation exists both fields are null rather than a fabricated 1/1,
    // matching the null lamport profits above.
    put!("raw_per_lamport_num", raw_per_lamport_num);
    put!("raw_per_lamport_den", raw_per_lamport_den);
    put!("cost_in_loan_raw", cost_in_loan_raw);
    put!("accounting_currency", "lamports");
    put!(
        "net_profit_sol",
        if is_sol_loan && costs_complete {
            sol_amount(plan.net_profit_raw)
        } else {
            None
        }
    );
    put!(
        "flash_loan_fee_sol",
        if is_sol_loan {
            sol_amount(i128::from(plan.flash_terms.origination_fee))
        } else {
            None
        }
    );
    put!(
        "flash_loan_fee_in_loan_mint_raw",
        plan.flash_terms.origination_fee.to_string()
    );
    put!(
        "network_fee_sol",
        sol_amount(i128::from(costs.network_fee_lamports))
    );
    put!(
        "priority_fee_sol",
        sol_amount(i128::from(costs.priority_fee_lamports))
    );
    put!("jito_tip_sol", sol_amount(i128::from(costs.tip_lamports)));
    put!("intermediate_mint", selected_mid_mint);
    put!("flash_reserve", candidate.flash_reserve);
    put!("pool_a", selected_pool_a);
    put!("pool_a_dex", selected_pool_a_dex);
    put!("pool_b", selected_pool_b);
    put!("pool_b_dex", selected_pool_b_dex);
    put!("route_kind", route_kind_for_dexes(&selected_route_dexes));
    put!("route_hop_count", selected_route_hop_count);
    put!("route_dexes", selected_route_dexes);
    put!("route_hops", selected_route_steps.clone());
    let hop0_first_step_depth_raw = selected_route_pool_depths
        .first()
        .and_then(|entry| entry.get("first_step_depth_raw"))
        .and_then(Value::as_u64);
    // Diagnostic only: a thin first active bin can only cap L* on a
    // single-bin-ladder (DLMM) hop. Depth on concentrated-liquidity /
    // constant-product hops is not an active-bin constraint, so do not
    // attribute the shortfall to a thin bin there.
    let hop0_mechanism_is_single_bin_ladder = selected_route_pool_depths
        .first()
        .and_then(|entry| entry.get("mechanism"))
        .and_then(Value::as_str)
        == Some("SingleBinLadder");
    let thin_active_bin_capped = hop0_mechanism_is_single_bin_ladder
        && plan.gross_profit_raw > 0
        && plan.net_profit_raw <= 0
        && hop0_first_step_depth_raw
            .is_some_and(|depth| depth <= plan.loan_amount.saturating_mul(2));
    put!("route_pool_depths", selected_route_pool_depths);
    put!("hop0_first_step_depth_raw", hop0_first_step_depth_raw);
    put!("thin_active_bin_capped", thin_active_bin_capped);
    put!(
        "route_executable_by_current_composer",
        (2..=arb_strategy::graph::MAX_ROUTE_HOPS).contains(&selected_route_hop_count)
    );
    put!(
        "route_execution_status",
        "composer_and_engine_support_2_to_6_hop_execution_live_multi_hop_stage_evaluates_3_to_6"
    );
    put!("quote_slot", view.clock.slot.0);
    put!(
        "profitability_classification",
        profitability_classification.as_str()
    );
    put!("all_quote_accounts_same_slot", true);
    put!("snapshot_account_count", view.len());
    put!("loan_mint_decimals", loan_mint_decimals);
    put!("intermediate_mint_decimals", mid_mint_decimals);
    put!(
        "marginal_spread_verdict",
        format!("{marginal_spread_verdict:?}")
    );
    put!(
        "route_marginal_verdict",
        format!("{route_marginal_verdict:?}")
    );
    put!(
        "adapter_verification_statuses",
        adapter_verification_statuses(candidate, dex)
    );
    put!(
        "marginal_spread_reject_reason",
        if marginal_spread_verdict == SpreadVerdict::Reject {
            Some("fee_free_marginal_prices_do_not_cover_the_flash_loan_fee")
        } else {
            None
        }
    );
    put!(
        "leg_a_marginal_rate_raw",
        leg_a_marginal_rate.map(|(num, den)| {
            serde_json::json!({"numerator": num.to_string(), "denominator": den.to_string()})
        })
    );
    put!(
        "leg_b_marginal_rate_raw",
        leg_b_marginal_rate.map(|(num, den)| {
            serde_json::json!({"numerator": num.to_string(), "denominator": den.to_string()})
        })
    );
    put!(
        "leg_a_actual_rate_raw",
        serde_json::json!({
            "numerator": actual_leg_a_rate.0.to_string(),
            "denominator": actual_leg_a_rate.1.to_string()
        })
    );
    put!(
        "leg_b_actual_rate_raw",
        serde_json::json!({
            "numerator": actual_leg_b_rate.0.to_string(),
            "denominator": actual_leg_b_rate.1.to_string()
        })
    );
    put!("gross_edge_bps", gross_edge_bps);
    put!("after_modeled_costs_edge_bps", after_modeled_costs_edge_bps);
    put!(
        "optimizer_objective",
        "maximize_exact_net_profit_after_flash_swap_transfer_network_priority_and_jito_costs_within_bounded_candidate_set"
    );
    put!(
        "optimizer_search_scope",
        "proven continuous segmented-curve seed plus depth-aware bounded integer candidates; every selected candidate is exact-quoted; local refinement stops at bin/tick segment transitions; integer-domain exhaustion is not claimed"
    );
    put!("optimizer_route_hop_limit", max_route_hops);
    put!("optimizer_route_pool_count", route_pool_keys.len());
    put!("optimizer_route_graph_pool_count", route_pool_keys.len());
    put!(
        "continuous_model_maximum_proven_within_certified_feasible_domain",
        bounded.continuous_model_maximum_proven
    );
    put!(
        "optimizer_analytical_seed_loan_amount_raw",
        bounded.analytical_seed.map(|amount| amount.to_string())
    );
    put!("optimizer_evaluation_budget", bounded.evaluation_budget);
    put!(
        "optimizer_evaluation_budget_exhausted",
        bounded.evaluation_budget_exhausted
    );
    put!("global_integer_domain_maximum_proven", false);
    put!(
        "optimizer_algorithm",
        "proven_analytical_seed_plus_depth_aware_bounded_exact_quote_search_with_full_remaining_golden_refinement"
    );
    put!(
        "exact_quote_objective",
        "maximum_net_profit_after_all_modeled_costs_with_candidate_specific_jito_tip"
    );
    put!(
        "analytical_curve_segments",
        bounded.analytical_curve_segments
    );
    put!(
        "exact_selected_route_quotes",
        bounded.exact_selected_route_quotes
    );
    put!(
        "optimizer_exact_amount_evaluations",
        bounded
            .candidates_evaluated
            .saturating_add(bounded.candidates_infeasible)
    );
    put!("optimizer_amount_grid_enabled", true);
    put!("exact_quote_attempted", true);
    put!("marginal_spread_evaluated_before_sizing", true);
    put!("exact_candidate_search", exact_candidate_search_diagnostics);
    put!("pool_depths", selected_route_pool_depths);
    put!("optimizer_elapsed_ns", bounded.elapsed_ns);
    put!("flash_reserve_available_raw", reserve_available);
    put!("configured_max_notional_raw_cap", max_notional_raw);
    put!("effective_max_borrow_amount_raw", max_loan_amount);
    put!(
        "selected_borrow_amount_within_effective_cap",
        plan.loan_amount <= max_loan_amount
    );
    put!(
        "borrow_cap_binding_constraint",
        if max_loan_amount == reserve_available {
            "kamino_reserve_available_liquidity"
        } else {
            "normalized_notional_or_raw_mint_cap"
        }
    );
    // Keep the legacy field as the raw on-chain Reserve value. The explicit
    // fields below distinguish it from the local conservative modelling floor.
    put!("flash_loan_fee_sf", reserve_flash_loan_fee_sf);
    put!("flash_loan_fee_sf_semantics", "on_chain_reserve_raw");
    put!("reserve_flash_loan_fee_sf", reserve_flash_loan_fee_sf);
    put!("minimum_flash_loan_fee_sf", minimum_flash_loan_fee_sf);
    put!("effective_flash_loan_fee_sf", effective_flash_loan_fee_sf);
    put!("flash_loan_fee_source", flash_loan_fee_source);
    put!("optimal_loan_amount_raw", selected_candidate_loan_amount);
    put!(
        "selected_candidate_loan_amount_raw",
        selected_candidate_loan_amount
    );
    put!("best_evaluated_loan_amount_raw", plan.loan_amount);
    put!(
        "best_evaluated_profit_after_modeled_costs_raw",
        plan.net_profit_raw.to_string()
    );
    put!(
        "profitable_loan_amount_available",
        selected_candidate_loan_amount.is_some()
    );
    put!("leg_a_amount_out_raw", plan.leg_a.amount_out);
    put!("leg_b_amount_out_raw", plan.leg_b.amount_out);
    put!("multi_hop_total_legs", bounded.plan.legs.len());
    put!(
        "multi_hop_aggregate_fee_components",
        serde_json::json!({
            "dex_fee_raw_by_hop": bounded.plan.legs.iter().map(|leg| leg.fee).collect::<Vec<_>>(),
            "protocol_fee_raw_by_hop": bounded.plan.legs.iter().map(|leg| leg.protocol_fee).collect::<Vec<_>>(),
            "creator_fee_raw_by_hop": bounded.plan.legs.iter().map(|leg| leg.creator_fee).collect::<Vec<_>>(),
            "input_transfer_fee_raw_by_hop": bounded.plan.legs.iter().map(|leg| leg.input_transfer_fee).collect::<Vec<_>>(),
            "output_transfer_fee_raw_by_hop": bounded.plan.legs.iter().map(|leg| leg.output_transfer_fee).collect::<Vec<_>>()
        })
    );
    put!("total_repayment_raw", plan.total_repayment);
    put!("flash_loan_fee_raw", plan.flash_terms.origination_fee);
    put!("gross_profit_raw", plan.gross_profit_raw.to_string());
    put!(
        "profit_after_modeled_costs_raw",
        plan.net_profit_raw.to_string()
    );
    put!("net_profit_raw", net_profit);
    put!("costs_complete", costs_complete);
    put!(
        "fee_and_optimizer_diagnostics",
        fee_and_optimizer_diagnostics
    );
    put!(
        "cost_inputs",
        serde_json::json!({
            "base_fee_lamports_configured": cost_quote.base_fee_configured,
            "priority_fee_lamports_configured": cost_quote.priority_fee_configured,
            "jito_tip_lamports_configured": cost_quote.tip_configured,
            "lamport_conversion_complete": cost_quote.conversion_complete
        })
    );
    put!("costs_incomplete_reasons", cost_quote.incomplete_reasons());
    put!(
        "typed_costs_incomplete_reasons",
        cost_quote.typed_incomplete_reasons()
    );
    put!("network_cost_valuation_source", cost_quote.valuation_source);
    put!(
        "wsol_price_reserve",
        candidate.wsol_reserve.map(|key| key.to_string())
    );
    put!(
        "profit_semantics",
        if costs_complete {
            "after_dex_fees_flash_fee_base_priority_and_jito_costs; still requires transaction simulation"
        } else {
            "after_dex_fees_flash_fee_and modeled lamport costs; incomplete and not verified net profit"
        }
    );
    put!("fee_snapshot", fee_snapshot_json);
    put!("network_fee_lamports", costs.network_fee_lamports);
    put!("base_fee_lamports", costs.network_fee_lamports);
    put!("priority_fee_lamports", costs.priority_fee_lamports);
    put!("priority_fee_basis", cost_quote.priority_fee_basis);
    put!("jito_tip_lamports", costs.tip_lamports);
    put!("ata_rent_deducted_from_route_profit", false);
    put!(
        "trading_net_profit_lamports",
        plan.net_profit_lamports(cost_quote.costs.raw_per_lamport)
            .map(|v| v.to_string())
    );
    put!("loan_amount_raw", plan.loan_amount.to_string());
    put!(
        "loan_amount_ui",
        format_raw_amount_ui(plan.loan_amount, loan_mint_decimals)
    );
    put!("route_legs", selected_route_steps);
    put!("pool_ids", route_pool_keys);
    put!("input_raw", plan.loan_amount.to_string());
    put!(
        "output_raw",
        bounded
            .plan
            .legs
            .last()
            .map(|leg| leg.amount_out)
            .unwrap_or(0)
            .to_string()
    );
    put!(
        "dex_fees_raw",
        serde_json::json!({
            "by_hop": bounded.plan.legs.iter().map(|leg| leg.fee.to_string()).collect::<Vec<_>>(),
            "protocol_by_hop": bounded.plan.legs.iter().map(|leg| leg.protocol_fee.to_string()).collect::<Vec<_>>(),
            "creator_by_hop": bounded.plan.legs.iter().map(|leg| leg.creator_fee.to_string()).collect::<Vec<_>>(),
            "input_transfer_by_hop": bounded.plan.legs.iter().map(|leg| leg.input_transfer_fee.to_string()).collect::<Vec<_>>(),
            "output_transfer_by_hop": bounded.plan.legs.iter().map(|leg| leg.output_transfer_fee.to_string()).collect::<Vec<_>>()
        })
    );
    put!(
        "kamino_fee_raw",
        plan.flash_terms.origination_fee.to_string()
    );
    put!("other_costs_raw", "0");
    put!("net_profit_usd", Value::Null);
    put!("snapshot_slot", view.clock.slot.0);
    put!("quote_age_ms", quote_age_ms);
    let snapshot_age_at_quote_end_ms = certified_snapshot.age_ms();
    // Phase 21 P1-6: a quote that ends outside its freshness budget is a
    // failed/expired span, not a success — while still emitting the
    // evaluation so harvest freshness decides acceptance explicitly.
    let quote_end_within_budget = certified_snapshot.is_within_quote_end_budget(&freshness_policy);
    if !quote_end_within_budget {
        super::immutable_snapshot::global_phase8_metrics()
            .record_rejection(super::immutable_snapshot::StaleDiscardReason::SnapshotTooOld);
    }
    if quote_end_within_budget {
        exact_quote_guard.finish_success(
            Some(plan.gross_profit_raw),
            if costs_complete {
                Some(plan.net_profit_raw)
            } else {
                None
            },
        );
    } else {
        exact_quote_guard.finish_failure();
    }
    put!("snapshot_certified", true);
    put!("snapshot_id", snapshot_id);
    put!("snapshot_digest", snapshot_digest.to_string());
    put!(
        "snapshot_data_revision_digest",
        snapshot_data_revision_digest.to_string()
    );
    put!("snapshot_slot_skew", snapshot_slot_skew);
    put!("snapshot_account_count", snapshot_account_count);
    put!("snapshot_memory_bytes", snapshot_memory_bytes);
    put!(
        "snapshot_age_ms_at_quote_start",
        snapshot_age_at_quote_start_ms
    );
    put!("snapshot_age_ms_at_quote_end", snapshot_age_at_quote_end_ms);
    put!("snapshot_fresh_at_quote_end", quote_end_within_budget);
    put!("snapshot_provider_provenance", snapshot_provider_provenance);
    put!("leg_a_fee_raw", plan.leg_a.fee);
    put!("leg_a_protocol_fee_raw", plan.leg_a.protocol_fee);
    put!("leg_a_creator_fee_raw", plan.leg_a.creator_fee);
    put!(
        "leg_a_input_transfer_fee_raw",
        plan.leg_a.input_transfer_fee
    );
    put!(
        "leg_a_output_transfer_fee_raw",
        plan.leg_a.output_transfer_fee
    );
    put!("leg_b_fee_raw", plan.leg_b.fee);
    put!("leg_b_protocol_fee_raw", plan.leg_b.protocol_fee);
    put!("leg_b_creator_fee_raw", plan.leg_b.creator_fee);
    put!(
        "leg_b_input_transfer_fee_raw",
        plan.leg_b.input_transfer_fee
    );
    put!(
        "leg_b_output_transfer_fee_raw",
        plan.leg_b.output_transfer_fee
    );
    put!("monitored_account_keys", sorted_monitored_keys);
    put!(
        "evaluation_timings_us",
        serde_json::json!({
            "bootstrap_snapshot": bootstrap_snapshot_elapsed_us,
            "initial_account_discovery": initial_account_discovery_elapsed_us,
            "discovery_snapshot": discovery_snapshot_elapsed_us,
            "refined_account_discovery": refined_account_discovery_elapsed_us,
            "final_snapshot": final_snapshot_elapsed_us,
            "final_snapshot_reused_discovery_view": final_snapshot_reused_discovery_view,
            "snapshot_fetch_calls": snapshot_fetch_calls,
            "external_costs": external_costs_elapsed_us,
            "bounded_exact_optimizer_pipeline": bounded_optimizer_pipeline_elapsed_us
        })
    );

    let network_wait_us = bootstrap_snapshot_elapsed_us
        .saturating_add(discovery_snapshot_elapsed_us)
        .saturating_add(final_snapshot_elapsed_us)
        .saturating_add(external_costs_elapsed_us);
    let route_eval_cpu = inner_started_at
        .elapsed()
        .saturating_sub(Duration::from_micros(network_wait_us));
    super::snapshot::record_stage_sample("multi_hop_route_eval_cpu", route_eval_cpu);
    Ok(Value::Object(report))
}

fn score_with_price_impact_guard(
    impacts: &[Option<i32>],
    expected_hops: usize,
    limit_bps: u32,
    score: impl FnOnce() -> (i128, i128),
) -> (i128, i128) {
    if check_price_impact_bps(impacts, expected_hops, limit_bps).is_ok() {
        score()
    } else {
        (i128::MIN, i128::MIN)
    }
}

fn score_multi_hop_after_candidate_tip(
    plan: &arb_strategy::graph::MultiHopArbPlan,
    modeled_tip_lamports: u64,
    loan_mint: &solana_pubkey::Pubkey,
    tip_bps: Option<u16>,
    fixed_tip_lamports: u64,
    cost_quote: &pricing::ExternalCostQuote,
) -> (i128, i128) {
    let candidate_tip_lamports = match tip_bps {
        Some(bps) => match resolve_dynamic_tip(plan.gross_profit_raw, bps, cost_quote) {
            Ok(tip) => tip,
            Err(_) => return (i128::MIN, i128::MIN),
        },
        None => fixed_tip_lamports,
    };
    let convert_tip = |lamports: u64| -> Option<i128> {
        if lamports == 0 {
            return Some(0);
        }
        let ratio = cost_quote.costs.raw_per_lamport?;
        let raw =
            arb_strategy::convert_costs_conservative(lamports, loan_mint, Some(ratio)).ok()?;
        i128::try_from(raw).ok()
    };
    let Some(modeled_tip_raw) = convert_tip(modeled_tip_lamports) else {
        return (i128::MIN, i128::MIN);
    };
    let Some(candidate_tip_raw) = convert_tip(candidate_tip_lamports) else {
        return (i128::MIN, i128::MIN);
    };
    let Some(net_before_candidate_tip) = plan.net_profit_raw.checked_add(modeled_tip_raw) else {
        return (i128::MIN, i128::MIN);
    };
    let Some(net_after_candidate_tip) = net_before_candidate_tip.checked_sub(candidate_tip_raw)
    else {
        return (i128::MIN, i128::MIN);
    };
    (net_after_candidate_tip, net_after_candidate_tip)
}

fn resolve_dynamic_tip(
    gross_profit_raw: i128,
    tip_bps: u16,
    cost_quote: &pricing::ExternalCostQuote,
) -> Result<u64, Box<dyn Error>> {
    let calculated_tip = dynamic_tip_lamports(
        gross_profit_raw,
        tip_bps,
        cost_quote.costs.raw_per_lamport,
        cost_quote.max_tip_lamports,
    )?;
    if calculated_tip == 0 {
        return Ok(0);
    }
    if cost_quote.max_tip_lamports < cost_quote.min_jito_tip_lamports {
        return Err(format!(
            "MAX_TIP_LAMPORTS {} is below Jito minimum {}",
            cost_quote.max_tip_lamports, cost_quote.min_jito_tip_lamports
        )
        .into());
    }
    Ok(calculated_tip.max(cost_quote.min_jito_tip_lamports))
}

/// Audit projection for the Anomaly-1 report fields: the exact
/// `raw_per_lamport` valuation ratio and the ceiled lamport->raw cost
/// conversion that the winning plan's net profit already subtracted.
/// `cost_lamports` must be the plan's own `cost_lamports` (the total whose
/// conversion was subtracted), and `raw_per_lamport` the same ratio the
/// plan economics used — this helper only re-runs the canonical
/// `convert_costs_conservative` ceiling conversion for display, it never
/// feeds back into any decision. Returns `(num, den, cost_in_loan_raw)`;
/// the ratio pair is `None` when no valuation was available (the report
/// then also carries null lamport profits), and the cost is `None` when a
/// nonzero cost could not be valued, `Some("0")` for a zero cost.
fn report_audit_cost_fields(
    cost_lamports: u64,
    loan_mint: &solana_pubkey::Pubkey,
    raw_per_lamport: Option<(u64, u64)>,
) -> (Option<u64>, Option<u64>, Option<String>) {
    let (num, den) = match raw_per_lamport {
        Some((num, den)) => (Some(num), Some(den)),
        None => (None, None),
    };
    let cost_in_loan_raw =
        arb_strategy::convert_costs_conservative(cost_lamports, loan_mint, raw_per_lamport)
            .ok()
            .map(|value| value.to_string());
    (num, den, cost_in_loan_raw)
}

fn edge_bps(profit_raw: i128, loan_amount: u64) -> Option<i128> {
    profit_raw
        .checked_mul(10_000)
        .and_then(|scaled| scaled.checked_div(i128::from(loan_amount)))
}

fn parse_scan_simulate_flag(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

fn scan_simulate_enabled() -> bool {
    parse_scan_simulate_flag(std::env::var("SCAN_SIMULATE").ok().as_deref())
}

fn format_sol_from_lamports(raw: i128) -> String {
    const LAMPORTS_PER_SOL: u128 = 1_000_000_000;
    let negative = raw < 0;
    let absolute = raw.unsigned_abs();
    let whole = absolute / LAMPORTS_PER_SOL;
    let fractional = absolute % LAMPORTS_PER_SOL;
    let sign = if negative { "-" } else { "" };
    if fractional == 0 {
        return format!("{sign}{whole}");
    }
    let fractional = format!("{fractional:09}");
    format!("{sign}{whole}.{}", fractional.trim_end_matches('0'))
}

#[cfg(test)]
mod sol_format_tests {
    use super::format_sol_from_lamports;

    #[test]
    fn formats_lamports_as_exact_decimal_sol_without_float_rounding() {
        assert_eq!(format_sol_from_lamports(1), "0.000000001");
        assert_eq!(format_sol_from_lamports(1_500_000_000), "1.5");
        assert_eq!(format_sol_from_lamports(-1), "-0.000000001");
        assert_eq!(format_sol_from_lamports(0), "0");
    }
}
pub(super) fn safe_route_reason(reason: &str) -> String {
    let mut output = String::with_capacity(reason.len().min(192));
    let mut chars = reason.char_indices().peekable();
    while let Some((index, character)) = chars.next() {
        let tail = &reason[index..];
        let is_url = ["https://", "http://", "wss://", "ws://"]
            .iter()
            .any(|scheme| tail.starts_with(scheme));
        if is_url {
            output.push_str("<redacted-endpoint>");
            while let Some((_, next)) = chars.peek() {
                if next.is_whitespace() || matches!(*next, ',' | ';' | ')' | ']' | '}') {
                    break;
                }
                chars.next();
            }
        } else if character.is_control() {
            output.push(' ');
        } else {
            output.push(character);
        }
        if output.len() >= 192 {
            while output.len() > 192 {
                output.pop();
            }
            break;
        }
    }
    output
}

fn route_event_slot(slot: u64, evaluation: &Value) -> Option<u64> {
    (slot > 0)
        .then_some(slot)
        .or_else(|| evaluation.get("quote_slot").and_then(Value::as_u64))
        .filter(|observed| *observed > 0)
}

pub(super) fn route_event_value(
    event: &str,
    route_index: usize,
    slot: u64,
    evaluation: &Value,
) -> Value {
    serde_json::json!({
        "event": event,
        "timestamp_unix_ns": now_unix_ns(),
        "route_index": route_index,
        "slot": route_event_slot(slot, evaluation),
        "status": evaluation.get("status").cloned().unwrap_or(Value::Null),
        "profitability_classification": evaluation
            .get("profitability_classification")
            .cloned()
            .unwrap_or(Value::Null),
        "loan_mint": evaluation.get("loan_mint").cloned().unwrap_or(Value::Null),
        "flash_reserve": evaluation.get("flash_reserve").cloned().unwrap_or(Value::Null),
        "intermediate_mint": evaluation
            .get("intermediate_mint")
            .cloned()
            .unwrap_or(Value::Null),
        "route_dexes": evaluation.get("route_dexes").cloned().unwrap_or(Value::Null),
        "route_hops": evaluation.get("route_hops").cloned().unwrap_or(Value::Null),
        "quote_slot": evaluation.get("quote_slot").cloned().unwrap_or(Value::Null),
        "rejection_reason": evaluation
            .get("rejection_reason")
            .or_else(|| evaluation.get("reason"))
            .and_then(Value::as_str)
            .map(safe_route_reason),
        "reason": evaluation
            .get("reason")
            .or_else(|| evaluation.get("rejection_reason"))
            .or_else(|| evaluation.get("simulation").and_then(|simulation| simulation.get("reason")))
            .and_then(Value::as_str)
            .map(safe_route_reason),
        "profit_currency": evaluation.get("profit_currency").cloned().unwrap_or(Value::Null),
        "profit_currency_decimals": evaluation.get("profit_currency_decimals").cloned().unwrap_or(Value::Null),
        "best_evaluated_loan_amount_raw": evaluation.get("best_evaluated_loan_amount_raw").cloned().unwrap_or(Value::Null),
        "gross_profit_raw": evaluation.get("gross_profit_raw").cloned().unwrap_or(Value::Null),
        "flash_loan_fee_in_loan_mint_raw": evaluation.get("flash_loan_fee_in_loan_mint_raw").cloned().unwrap_or(Value::Null),
        "fee_snapshot": evaluation.get("fee_snapshot").cloned().unwrap_or(Value::Null),
        "network_fee_lamports": evaluation.get("network_fee_lamports").cloned().unwrap_or(Value::Null),
        "priority_fee_lamports": evaluation.get("priority_fee_lamports").cloned().unwrap_or(Value::Null),
        "jito_tip_lamports": evaluation.get("jito_tip_lamports").cloned().unwrap_or(Value::Null),
        "priority_fee_basis": evaluation.get("priority_fee_basis").cloned().unwrap_or(Value::Null),
        "ata_rent_deducted_from_route_profit": evaluation.get("ata_rent_deducted_from_route_profit").cloned().unwrap_or(Value::Null),
        "trading_net_profit_lamports": evaluation.get("trading_net_profit_lamports").cloned().unwrap_or(Value::Null),
        "max_price_impact_bps": evaluation.get("max_price_impact_bps").cloned().unwrap_or(Value::Null),
        "max_price_impact_limit_bps": evaluation.get("max_price_impact_limit_bps").cloned().unwrap_or(Value::Null),
        "price_impact_guard_error": evaluation.get("price_impact_guard_error").cloned().unwrap_or(Value::Null),
        "rejection_reasons": evaluation.get("rejection_reasons").cloned().unwrap_or(Value::Null),
        "net_profit_raw": evaluation.get("net_profit_raw").cloned().unwrap_or(Value::Null),
        "net_profit_sol": evaluation.get("net_profit_sol").cloned().unwrap_or(Value::Null),
        "profit_after_modeled_costs_sol": evaluation
            .get("profit_after_modeled_costs_sol")
            .cloned()
            .unwrap_or(Value::Null),
        "profit_after_modeled_costs_raw": evaluation
            .get("profit_after_modeled_costs_raw")
            .cloned()
            .unwrap_or(Value::Null),
        "simulation": evaluation.get("simulation").cloned().unwrap_or(Value::Null),
        "flash_reserve_available_raw": evaluation.get("flash_reserve_available_raw").cloned().unwrap_or(Value::Null),
        "effective_max_borrow_amount_raw": evaluation.get("effective_max_borrow_amount_raw").cloned().unwrap_or(Value::Null),
        "reserve_flash_loan_fee_sf": evaluation.get("reserve_flash_loan_fee_sf").cloned().unwrap_or(Value::Null),
        "effective_flash_loan_fee_sf": evaluation.get("effective_flash_loan_fee_sf").cloned().unwrap_or(Value::Null)
    })
}

pub(super) fn log_route_event(event: &str, route_index: usize, slot: u64, evaluation: &Value) {
    println!(
        "{}",
        route_event_value(event, route_index, slot, evaluation)
    );
}

#[cfg(test)]
mod event_slot_tests {
    use super::{
        combine_discovered_keys, quote_rejection_reason, route_event_slot, route_event_value,
        safe_route_reason,
    };
    use arb_protocol_interface::DiscoveredKeys;
    use solana_pubkey::Pubkey;

    #[test]
    fn initial_route_event_uses_coherent_quote_slot_when_feed_slot_is_missing() {
        let evaluation = serde_json::json!({ "quote_slot": 480_038_781 });
        assert_eq!(route_event_slot(0, &evaluation), Some(480_038_781));
    }

    #[test]
    fn live_head_slot_takes_precedence_over_quote_slot() {
        let evaluation = serde_json::json!({ "quote_slot": 480_038_781 });
        assert_eq!(
            route_event_slot(480_038_900, &evaluation),
            Some(480_038_900)
        );
    }

    #[test]
    fn missing_slot_is_null_instead_of_a_fake_zero() {
        let evaluation = serde_json::json!({ "status": "quote_rejected" });
        assert_eq!(route_event_slot(0, &evaluation), None);
    }

    #[test]
    fn route_event_carries_reserve_and_effective_flash_fee_fields() {
        let evaluation = serde_json::json!({
            "status": "no_positive_size_after_modeled_costs",
            "flash_reserve_available_raw": 1_234_567u64,
            "effective_max_borrow_amount_raw": 1_000_000u64,
            "reserve_flash_loan_fee_sf": 0u64,
            "effective_flash_loan_fee_sf": 11_529_215_046_069u64
        });
        let event = route_event_value("route_reevaluated", 3, 480_038_781, &evaluation);
        assert_eq!(event["flash_reserve_available_raw"], 1_234_567);
        assert_eq!(event["effective_max_borrow_amount_raw"], 1_000_000);
        assert_eq!(event["reserve_flash_loan_fee_sf"], 0);
        assert_eq!(event["effective_flash_loan_fee_sf"], 11_529_215_046_069u64);
    }

    #[test]
    fn route_event_carries_full_attribution_and_classification() {
        // Streamed events must attribute every evaluated route: pools and
        // DEXs per hop (via route_hops steps), loan/reserve identity, and
        // the unified profitability classification.
        let evaluation = serde_json::json!({
            "status": "no_positive_size_after_modeled_costs",
            "profitability_classification": "UNPROFITABLE_AFTER_NETWORK_FEES",
            "loan_mint": "So11111111111111111111111111111111111111112",
            "flash_reserve": "reservePubkey111111111111111111111111111",
            "intermediate_mint": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
            "quote_slot": 480_038_900u64,
            "route_dexes": ["Meteora-DLMM", "Raydium-CLMM"],
            "route_hops": [
                {"hop_index": 0, "pool": "poolA11111111111111111111111111111111111", "dex": "Meteora-DLMM"},
                {"hop_index": 1, "pool": "poolB22222222222222222222222222222222222", "dex": "Raydium-CLMM"}
            ]
        });
        let event = route_event_value("route_reevaluated", 7, 480_038_900, &evaluation);
        assert_eq!(
            event["profitability_classification"],
            "UNPROFITABLE_AFTER_NETWORK_FEES"
        );
        assert_eq!(
            event["loan_mint"],
            "So11111111111111111111111111111111111111112"
        );
        assert_eq!(event["route_dexes"][1], "Raydium-CLMM");
        assert_eq!(
            event["route_hops"][0]["pool"],
            "poolA11111111111111111111111111111111111"
        );
        assert_eq!(
            event["route_hops"][1]["pool"],
            "poolB22222222222222222222222222222222222"
        );
        assert_eq!(event["quote_slot"], 480_038_900u64);
        // Absent attribution stays explicit null, never fabricated.
        let bare = route_event_value(
            "route_reevaluated",
            8,
            0,
            &serde_json::json!({"status": "quote_rejected"}),
        );
        assert!(bare["profitability_classification"].is_null());
        assert!(bare["route_hops"].is_null());
        assert!(bare["route_dexes"].is_null());
    }

    #[test]
    fn route_rejection_reason_is_preserved_for_diagnostics() {
        let reason =
            safe_route_reason("optimizer: no feasible analytical interval after exact quote");
        assert!(reason.contains("optimizer"));
        assert!(reason.contains("no feasible analytical interval"));
    }

    #[test]
    fn route_rejection_reason_redacts_provider_urls() {
        let reason = safe_route_reason(
            "rpc error from https://rpc.example/v1?api-key=super-secret while fetching account",
        );
        assert!(reason.contains("<redacted-endpoint>"));
        assert!(!reason.contains("super-secret"));
        assert!(!reason.contains("rpc.example"));
    }

    #[test]
    fn rejection_classification_distinguishes_hooks_fees_and_generic_transfers() {
        assert_eq!(
            quote_rejection_reason("Token-2022 transfer hook requires ExtraAccountMetaList"),
            Some("token_transfer_hook")
        );
        assert_eq!(
            quote_rejection_reason("mint transfer fee is non-zero"),
            Some("token_transfer_fee")
        );
        assert_eq!(
            quote_rejection_reason("flash loans are disabled on this reserve (fee sentinel)"),
            Some("flash_loan_disabled")
        );
        assert_eq!(
            quote_rejection_reason("rate limiter fee mode is unsupported"),
            Some("unsupported_fee_model")
        );
        assert_eq!(
            quote_rejection_reason("marginal spread rejects the route before sizing"),
            Some("marginal_spread")
        );
        assert_eq!(
            quote_rejection_reason("whirlpool mint uses unsupported token program"),
            Some("unsupported_token_program")
        );
        assert_eq!(
            quote_rejection_reason(
                "leg B exact-in quote consumed 99 raw units, but the route supplied 100; partial input consumption is unsupported"
            ),
            Some("partial_input_consumption")
        );
        assert_eq!(
            quote_rejection_reason("whirlpool quote provenance drifted; re-quote required"),
            Some("quote_snapshot_drift")
        );
        assert_eq!(
            quote_rejection_reason("pool rounds to zero output"),
            Some("below_minimum_trade_size")
        );
        assert_eq!(
            quote_rejection_reason("generic token transfer failed"),
            None,
            "a generic transfer error must not be mislabeled as a transfer hook"
        );
    }

    #[test]
    fn combines_both_pool_directions_without_losing_required_accounts() {
        let required = Pubkey::new_unique();
        let optional = Pubkey::new_unique();
        let shared = Pubkey::new_unique();
        let first = DiscoveredKeys {
            required: vec![required, shared],
            optional: vec![optional],
        };
        let reverse = DiscoveredKeys {
            required: vec![optional, shared],
            optional: vec![required],
        };

        let combined = combine_discovered_keys(&first, &reverse);
        assert_eq!(combined.required.len(), 3);
        assert!(combined.required.contains(&required));
        assert!(combined.required.contains(&optional));
        assert!(combined.required.contains(&shared));
        assert_eq!(combined.optional, Vec::<Pubkey>::new());
    }
}

#[cfg(test)]
mod evaluation_helper_tests {
    use super::super::pricing::ExternalCostQuote;
    use super::super::Candidate;
    use super::{
        contains_all_sorted, edge_bps, marginal_spread_rejected_report, parse_scan_simulate_flag,
        resolve_dynamic_tip, score_with_price_impact_guard, validate_candidate_route,
        MarginalSpreadRejectContext,
    };
    use arb_strategy::evaluation::SpreadVerdict;
    use arb_strategy::{ExternalCosts, LegDirection, RouteHop};
    use arb_types::SwapForY;
    use solana_pubkey::Pubkey;

    fn sample_quote(max_tip_lamports: u64, min_jito_tip_lamports: u64) -> ExternalCostQuote {
        ExternalCostQuote {
            costs: ExternalCosts {
                network_fee_lamports: 5_000,
                priority_fee_lamports: 1_000,
                tip_lamports: 0,
                raw_per_lamport: Some((1, 1)),
            },
            costs_complete: true,
            valuation_source: "wsol-identity",
            base_fee_configured: true,
            priority_fee_configured: true,
            tip_configured: true,
            conversion_complete: true,
            priority_fee_source: "test".to_string(),
            priority_fee_status: super::pricing::PriorityFeeStatus::LiveObserved,
            priority_fee_provider: Some("test-provider".to_string()),
            priority_fee_observation_timestamp_ms: Some(0),
            priority_fee_observation_slot: Some(100),
            priority_fee_sample_age_ms: Some(0),
            priority_fee_raw_cu_price_micro_lamports: Some(1_000),
            priority_fee_budget_capped: false,
            priority_fee_sample_count: 1,
            priority_fee_percentile_bps: 7_500,
            priority_fee_basis: "flat_fallback",
            fee_snapshot: super::pricing::test_fee_snapshot(1_000, 0),
            jito_tip_source: "jito-dynamic-profit-share",
            jito_tip_status: "configured_dynamic",
            jito_tip_applicable: true,
            jito_tip_profit_bps: Some(5_000),
            max_tip_lamports,
            min_jito_tip_lamports,
            valuation_fallback_reason: None,
        }
    }

    fn make_candidate(loan_mint: Pubkey, hops: Vec<RouteHop>) -> Candidate {
        Candidate {
            flash_reserve: Pubkey::new_unique(),
            wsol_reserve: None,
            loan_mint,
            mid_mint: hops[0].direction.output_mint,
            pool_a: hops[0].pool,
            pool_a_dex: "Meteora-DLMM",
            pool_a_rank: 1,
            pool_b: hops.last().unwrap().pool,
            pool_b_dex: "Raydium-CPMM",
            pool_b_rank: 1,
            route_hops: hops,
            route_dexes: vec!["Meteora-DLMM", "Raydium-CPMM"],
            route_ranks: vec![1, 1],
        }
    }

    #[test]
    fn dependency_cache_coverage_requires_every_requested_key() {
        let mut available = vec![
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        ];
        available.sort_unstable();
        let requested = vec![available[0], available[2]];
        let missing = Pubkey::new_unique();

        assert!(contains_all_sorted(&available, &requested));
        assert!(!contains_all_sorted(&available, &[missing]));
        assert!(contains_all_sorted(&available, &[]));
    }

    #[test]
    fn edge_bps_guards_against_zero_loan_and_overflow() {
        assert_eq!(edge_bps(100, 10_000), Some(100));
        assert_eq!(edge_bps(-50, 10_000), Some(-50));
        assert_eq!(edge_bps(100, 0), None);
        assert_eq!(edge_bps(i128::MAX, 10_000), None);
    }

    #[test]
    fn price_impact_guard_scores_safe_sizes_above_unsafe_or_unknown_sizes() {
        let safe =
            score_with_price_impact_guard(&[Some(800), Some(950)], 2, 1_000, || (12_000, 15_000));
        let over_limit = score_with_price_impact_guard(&[Some(800), Some(1_001)], 2, 1_000, || {
            panic!("over-limit candidate must not reach the scorer")
        });
        let missing_measurement =
            score_with_price_impact_guard(&[Some(800), None], 2, 1_000, || {
                panic!("unknown-impact candidate must not reach the scorer")
            });
        let truncated_quote = score_with_price_impact_guard(&[Some(800)], 2, 1_000, || {
            panic!("truncated quote must not reach the scorer")
        });

        assert_eq!(safe, (12_000, 15_000));
        assert_eq!(over_limit, (i128::MIN, i128::MIN));
        assert_eq!(missing_measurement, (i128::MIN, i128::MIN));
        assert_eq!(truncated_quote, (i128::MIN, i128::MIN));
        assert!(
            safe > over_limit,
            "a valid smaller principal must outrank an unsafe larger principal"
        );
    }

    #[test]
    fn resolve_dynamic_tip_enforces_jito_floor_and_cap_consistency() {
        let quote = sample_quote(500_000, 1_000);
        assert_eq!(resolve_dynamic_tip(0, 5_000, &quote).unwrap(), 0);
        assert_eq!(resolve_dynamic_tip(-10, 5_000, &quote).unwrap(), 0);
        assert_eq!(resolve_dynamic_tip(500, 5_000, &quote).unwrap(), 1_000);
        assert_eq!(resolve_dynamic_tip(10_000, 5_000, &quote).unwrap(), 5_000);

        let invalid_cap = sample_quote(500, 1_000);
        assert!(resolve_dynamic_tip(10_000, 5_000, &invalid_cap).is_err());
    }

    #[test]
    fn scan_simulate_flag_accepts_trimmed_case_insensitive_truthy_values() {
        assert!(parse_scan_simulate_flag(Some("1")));
        assert!(parse_scan_simulate_flag(Some(" TRUE ")));
        assert!(parse_scan_simulate_flag(Some("Yes")));
        assert!(!parse_scan_simulate_flag(Some("false")));
        assert!(!parse_scan_simulate_flag(Some("0")));
        assert!(!parse_scan_simulate_flag(None));
    }

    #[test]
    fn marginal_spread_rejection_skips_expensive_work_and_never_fabricates_profit() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let candidate = make_candidate(
            loan,
            vec![
                RouteHop {
                    pool: Pubkey::new_unique(),
                    direction: LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: loan,
                        output_mint: mid,
                    },
                },
                RouteHop {
                    pool: Pubkey::new_unique(),
                    direction: LegDirection {
                        swap_for_y: SwapForY::Y_TO_X,
                        input_mint: mid,
                        output_mint: loan,
                    },
                },
            ],
        );

        let report = marginal_spread_rejected_report(
            &candidate,
            MarginalSpreadRejectContext {
                reserve_available: 1_000_000,
                reserve_flash_loan_fee_sf: 7,
                minimum_flash_loan_fee_sf: 11,
                effective_flash_loan_fee_sf: Some(13),
                quote_slot: 99,
                forward_verdict: SpreadVerdict::Reject,
                reverse_verdict: SpreadVerdict::Reject,
                route_marginal_verdict: SpreadVerdict::Reject,
                adapter_verification_statuses: Vec::new(),
            },
        );

        assert_eq!(report["status"], "marginal_spread_rejected");
        assert_eq!(report["rejection_stage"], "marginal_spread_prefilter");
        assert_eq!(
            report["rejection_code"],
            "marginal_spread_reject_both_directions"
        );
        assert_eq!(report["marginal_spread_forward_verdict"], "Reject");
        assert_eq!(report["marginal_spread_reverse_verdict"], "Reject");
        assert_eq!(report["marginal_spread_evaluated_before_sizing"], true);
        assert_eq!(report["optimizer_attempted"], false);
        assert_eq!(report["optimizer_exact_amount_evaluations"], 0);
        assert_eq!(report["exact_quote_attempted"], false);
        assert_eq!(report["external_costs_evaluated"], false);
        assert!(report["gross_profit_raw"].is_null());
        assert!(report["net_profit_raw"].is_null());
        assert!(report["best_evaluated_loan_amount_raw"].is_null());
        assert_eq!(report["flash_reserve_available_raw"], 1_000_000);
        assert_eq!(report["effective_flash_loan_fee_sf"], 13);
        assert_eq!(report["quote_slot"], 99);
        assert_eq!(report["simulation"]["status"], "skipped");
        assert_eq!(report["evaluation_timings_us"]["external_costs"], 0);
        assert_eq!(
            report["evaluation_timings_us"]["bounded_exact_optimizer_pipeline"],
            0
        );
    }

    #[test]
    fn validate_candidate_route_rejects_duplicate_pools_and_open_cycles() {
        let loan = Pubkey::new_unique();
        let mid_a = Pubkey::new_unique();
        let mid_b = Pubkey::new_unique();
        let pool_1 = Pubkey::new_unique();
        let pool_2 = Pubkey::new_unique();
        let pool_3 = Pubkey::new_unique();

        let duplicate_pool = make_candidate(
            loan,
            vec![
                RouteHop {
                    pool: pool_1,
                    direction: LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: loan,
                        output_mint: mid_a,
                    },
                },
                RouteHop {
                    pool: pool_1,
                    direction: LegDirection {
                        swap_for_y: SwapForY::Y_TO_X,
                        input_mint: mid_a,
                        output_mint: loan,
                    },
                },
            ],
        );
        assert!(validate_candidate_route(&duplicate_pool).is_err());

        let open_cycle = make_candidate(
            loan,
            vec![
                RouteHop {
                    pool: pool_1,
                    direction: LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: loan,
                        output_mint: mid_a,
                    },
                },
                RouteHop {
                    pool: pool_2,
                    direction: LegDirection {
                        swap_for_y: SwapForY::Y_TO_X,
                        input_mint: mid_b,
                        output_mint: loan,
                    },
                },
            ],
        );
        assert!(validate_candidate_route(&open_cycle).is_err());

        let valid_three_hop = make_candidate(
            loan,
            vec![
                RouteHop {
                    pool: pool_1,
                    direction: LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: loan,
                        output_mint: mid_a,
                    },
                },
                RouteHop {
                    pool: pool_2,
                    direction: LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: mid_a,
                        output_mint: mid_b,
                    },
                },
                RouteHop {
                    pool: pool_3,
                    direction: LegDirection {
                        swap_for_y: SwapForY::Y_TO_X,
                        input_mint: mid_b,
                        output_mint: loan,
                    },
                },
            ],
        );
        assert!(validate_candidate_route(&valid_three_hop).is_ok());
    }
}

#[cfg(test)]
mod retry_classification_tests {
    use super::{drift_retry_should_continue, is_retryable_route_error, MAX_DRIFT_RETRIES};
    use arb_errors::{ArbError, ProviderError, StateError};
    use std::error::Error;

    #[test]
    fn provider_transport_errors_are_retryable() {
        let error: Box<dyn Error> = Box::new(ArbError::Provider(ProviderError::Transport(
            "timeout".into(),
        )));
        assert!(is_retryable_route_error(error.as_ref()));
    }

    #[test]
    fn protocol_rejections_are_not_retried() {
        let error: Box<dyn Error> = Box::new(ArbError::Protocol("unsupported pool state".into()));
        assert!(!is_retryable_route_error(error.as_ref()));
    }

    #[test]
    fn typed_pool_drift_error_is_retryable() {
        // Mirrors the producer in `snapshot::ensure_pool_unchanged`.
        let error: Box<dyn Error> = Box::new(ArbError::State(StateError::Incoherent(format!(
            "{} pool {} changed while discovering its quote account set; retry on the next WebSocket update",
            super::super::snapshot::DRIFT_ERROR_PREFIX,
            solana_pubkey::Pubkey::new_unique()
        ))));
        assert!(is_retryable_route_error(error.as_ref()));
    }

    #[test]
    fn string_reboxed_pool_drift_error_is_retryable_via_prefix() {
        let error: Box<dyn Error> = format!(
            "{} pool X changed while discovering its quote account set",
            super::super::snapshot::DRIFT_ERROR_PREFIX
        )
        .into();
        assert!(is_retryable_route_error(error.as_ref()));
    }

    #[test]
    fn drift_retry_budget_allows_two_drifts_then_success_and_exhausts_after_three_retries() {
        assert_eq!(MAX_DRIFT_RETRIES, 3);
        // Two consecutive drifts: both failures are retried, and the third
        // attempt (a fresh inner evaluation) may succeed.
        let mut retries_used = 0usize;
        for _drift in 0..2 {
            assert!(drift_retry_should_continue(true, retries_used));
            retries_used += 1;
        }
        // Third drift still within budget (last retry); a fourth failure
        // at retries_used == MAX_DRIFT_RETRIES is exhausted and rejected.
        assert!(drift_retry_should_continue(true, retries_used));
        retries_used += 1;
        assert_eq!(retries_used, MAX_DRIFT_RETRIES);
        assert!(!drift_retry_should_continue(true, retries_used));
        // Non-retryable errors never consume the loop, at any count.
        assert!(!drift_retry_should_continue(false, 0));
        assert!(!drift_retry_should_continue(false, MAX_DRIFT_RETRIES));
    }
}

#[cfg(test)]
mod report_audit_cost_tests {
    use super::report_audit_cost_fields;
    use solana_pubkey::Pubkey;

    #[test]
    fn audit_fields_project_ratio_and_ceiled_cost_with_net_identity() {
        let loan_mint = Pubkey::new_unique();
        // 101 lamports at 3/2 raw per lamport ceils to 152 raw units.
        let (num, den, cost) = report_audit_cost_fields(101, &loan_mint, Some((3, 2)));
        assert_eq!(num, Some(3));
        assert_eq!(den, Some(2));
        assert_eq!(cost.as_deref(), Some("152"));
        // Identity reconstructable from report fields: gross is
        // post-repayment, so net == gross - cost, and equivalently
        // net == (gross + flash_fee) - flash_fee - cost.
        let gross_profit_raw: i128 = 1_000;
        let flash_fee_raw: i128 = 30;
        let cost_in_loan_raw: i128 = cost.expect("valued cost").parse().expect("numeric cost");
        let net_profit_raw = gross_profit_raw - cost_in_loan_raw;
        assert_eq!(net_profit_raw, 848);
        assert_eq!(
            net_profit_raw,
            (gross_profit_raw + flash_fee_raw) - flash_fee_raw - cost_in_loan_raw
        );
    }

    #[test]
    fn audit_fields_wsol_identity_ratio_passes_lamports_through() {
        let (num, den, cost) = report_audit_cost_fields(1_234, &Pubkey::new_unique(), Some((1, 1)));
        assert_eq!((num, den), (Some(1), Some(1)));
        assert_eq!(cost.as_deref(), Some("1234"));
    }

    #[test]
    fn audit_fields_missing_valuation_is_null_not_fabricated() {
        let loan_mint = Pubkey::new_unique();
        let (num, den, cost) = report_audit_cost_fields(101, &loan_mint, None);
        assert_eq!(num, None);
        assert_eq!(den, None);
        assert_eq!(cost, None);
        // A zero cost needs no valuation and stays an explicit zero.
        let (num, den, cost) = report_audit_cost_fields(0, &loan_mint, None);
        assert_eq!((num, den), (None, None));
        assert_eq!(cost.as_deref(), Some("0"));
    }
}

#[cfg(test)]
mod u128_price_json_tests {
    #[test]
    fn route_price_x64_values_above_u64_max_serialize_without_json_panic() {
        let large_price_x64: Option<u128> = Some(u128::from(u64::MAX) + 987_654_321);
        let value = serde_json::json!({
            "route_execution_price_x64": large_price_x64.map(|v| v.to_string()),
            "route_spot_price_x64": large_price_x64.map(|v| v.to_string()),
        });
        assert_eq!(
            value["route_execution_price_x64"].as_str(),
            Some("18446744074697205936")
        );
    }
}
