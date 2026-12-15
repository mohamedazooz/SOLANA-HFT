//! One engine cycle: WebSocket clock and accounts, blockhash fetch, key
//! discovery, account derivation, and one `run_once` per configured loop.

use arb_errors::{ArbError, ArbResult, ProviderError, StateError};
use arb_executor::metrics::Metrics;
use arb_executor::{BlockhashContext, BlockhashSource, RunOnceResult};
use arb_ingestion::AccountUpdate;
use arb_protocol_interface::PoolMechanism;
use arb_provider::AccountFetcher;
use arb_strategy::graph::{MultiHopRoute, RouteGraph, MAX_ROUTE_HOPS};
use arb_strategy::ArbLoop;
use arb_tx::{FlashArbAccounts, MultiHopFlashArbAccounts};
use arb_types::ClockContext;
use arb_types::OpportunityStage;
use solana_pubkey::Pubkey;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use crate::bot::Bot;
use crate::pool_bundle::{loop_discovery_fingerprint, pool_bundle_cache_key};
use crate::route_identity::RouteIdentity;
use crate::transports::derive_ata;
use crate::universe::InventoryPool;
use crate::util::{is_fatal_state_error, is_incoherent_snapshot_error, log_cycle_report};

const MAX_MULTI_HOP_ROUTES_PER_LOOP: usize = 8;
const MAX_MULTI_HOP_CANDIDATES: usize = 2_048;
const MAX_MULTI_HOP_SCAN_PER_CYCLE: usize = 128;
const MAX_MULTI_HOP_READY_PER_CYCLE: usize = 24;
const MAX_MULTI_HOP_NEW_SUBSCRIPTIONS_PER_CYCLE: usize = 32;
const MAX_MULTI_HOP_DEPENDENCY_ROUNDS: usize = 8;
const MULTI_HOP_SUBSCRIPTION_LEASE_CYCLES: u64 = 32;

fn route_graph_from_inventory(pools: &[InventoryPool]) -> RouteGraph {
    let mut graph = RouteGraph::new();
    for pool in pools {
        graph.add_bidirectional_pool(
            pool.key,
            pool.mint_x,
            pool.mint_y,
            PoolMechanism::Unknown,
            None,
            None,
        );
    }
    graph
}

fn advance_route_cursor(start: usize, scanned_routes: usize, route_count: usize) -> usize {
    if route_count == 0 {
        0
    } else {
        start.saturating_add(scanned_routes) % route_count
    }
}

fn expired_multi_hop_subscription_candidates(
    protected: &std::collections::HashSet<Pubkey>,
    active: &std::collections::HashSet<Pubkey>,
    subscribed: &std::collections::HashSet<Pubkey>,
    last_used_cycle: &std::collections::HashMap<Pubkey, u64>,
    current_cycle: u64,
    lease_cycles: u64,
) -> Vec<(u64, Pubkey)> {
    let mut candidates: Vec<(u64, Pubkey)> = last_used_cycle
        .iter()
        .filter_map(|(key, last_used)| {
            (!protected.contains(key)
                && !active.contains(key)
                && subscribed.contains(key)
                && current_cycle.saturating_sub(*last_used) >= lease_cycles)
                .then_some((*last_used, *key))
        })
        .collect();
    candidates.sort_unstable();
    candidates
}

fn outcome_execution_details(
    outcome: &arb_executor::ExecutionOutcome,
) -> (
    Option<String>,
    Option<String>,
    Option<u64>,
    Option<String>,
    String,
) {
    match outcome {
        arb_executor::ExecutionOutcome::Submitted {
            signature,
            units_consumed,
        } => (
            Some(signature.clone()),
            None,
            Some(*units_consumed),
            None,
            "Submitted".to_string(),
        ),
        arb_executor::ExecutionOutcome::BundleSubmitted {
            bundle_id,
            signature,
            units_consumed,
        } => (
            Some(signature.clone()),
            Some(bundle_id.clone()),
            Some(*units_consumed),
            None,
            "BundleSubmitted".to_string(),
        ),
        arb_executor::ExecutionOutcome::SimulatedOnly {
            units_consumed,
            reason,
        } => (
            None,
            None,
            Some(*units_consumed),
            Some(reason.clone()),
            "SimulatedOnly".to_string(),
        ),
    }
}

#[derive(Debug, Clone, Default)]
struct LiveLoopMarketContext {
    other_mint: Option<String>,
    loan_decimals: Option<u8>,
    other_decimals: Option<u8>,
    pool_a_price: Option<f64>,
    pool_b_price: Option<f64>,
    price_unit: Option<String>,
    spread_bps: Option<f64>,
    probe_amount_in: Option<u64>,
    probe_swap1_out: Option<u64>,
    probe_swap2_out: Option<u64>,
}

fn known_mint_decimals_fallback(mint: &Pubkey) -> Option<u8> {
    match mint.to_string().as_str() {
        "So11111111111111111111111111111111111111112" => Some(9),
        "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"
        | "Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB" => Some(6),
        _ => None,
    }
}

impl Bot {
    fn live_loop_market_context(
        &self,
        loop_def: &ArbLoop,
        clock: ClockContext,
        with_probe: bool,
    ) -> LiveLoopMarketContext {
        let Ok(view) = self.engine.build_view(loop_def, clock) else {
            return LiveLoopMarketContext::default();
        };
        let (Ok(pair_a), Ok(pair_b)) = (
            self.engine.dex.pool_mints(&loop_def.pool_a, &view),
            self.engine.dex.pool_mints(&loop_def.pool_b, &view),
        ) else {
            return LiveLoopMarketContext::default();
        };
        let swap_for_y_a = arb_types::SwapForY(pair_a.x == loop_def.loan_mint);
        let swap_for_y_b = arb_types::SwapForY(pair_b.y == loop_def.loan_mint);
        let other_mint_pk = if pair_a.x == loop_def.loan_mint {
            Some(pair_a.y)
        } else if pair_a.y == loop_def.loan_mint {
            Some(pair_a.x)
        } else {
            None
        };
        let loan_decimals = self
            .engine
            .dex
            .mint_identity(&loop_def.pool_a, &view, &loop_def.loan_mint)
            .ok()
            .map(|id| id.decimals)
            .or_else(|| known_mint_decimals_fallback(&loop_def.loan_mint));
        let other_decimals = other_mint_pk.and_then(|om| {
            self.engine
                .dex
                .mint_identity(&loop_def.pool_a, &view, &om)
                .ok()
                .map(|id| id.decimals)
                .or_else(|| known_mint_decimals_fallback(&om))
        });

        let depth_a = self
            .engine
            .dex
            .depth_profile(&loop_def.pool_a, &view, swap_for_y_a);
        let depth_b = self
            .engine
            .dex
            .depth_profile(&loop_def.pool_b, &view, swap_for_y_b);

        let (pool_a_price, pool_b_price, spread_bps) = match (
            depth_a.and_then(|d| d.rate()),
            depth_b.and_then(|d| d.rate()),
        ) {
            (Some((na, da)), Some((nb, db))) => {
                let rate_a = (na as f64) / (da as f64);
                let rate_b = (nb as f64) / (db as f64);
                let inv_rate_b = (db as f64) / (nb as f64);
                let spread = ((rate_a * rate_b) - 1.0) * 10_000.0;
                let (pa, pb) = match (loan_decimals, other_decimals) {
                    (Some(ld), Some(od)) => {
                        let scale = 10f64.powi(i32::from(ld) - i32::from(od));
                        (Some(rate_a * scale), Some(inv_rate_b * scale))
                    }
                    _ => (Some(rate_a), Some(inv_rate_b)),
                };
                (pa, pb, Some(spread))
            }
            _ => (None, None, None),
        };

        let price_unit = other_mint_pk.map(|om| {
            format!(
                "{}/{}",
                crate::telegram_format::mint_label(&om.to_string()),
                crate::telegram_format::mint_label(&loop_def.loan_mint.to_string()),
            )
        });

        let (probe_amount_in, probe_swap1_out, probe_swap2_out) = if with_probe {
            let default_probe = 10u64
                .pow(u32::from(loan_decimals.unwrap_or(6).min(9)))
                .min(self.risk.max_notional_raw.max(2))
                .max(2);
            let probe_in = match depth_a.map(|d| d.absorbable_input) {
                Some(abs) if abs >= 2 => {
                    let cap = u64::try_from(abs).unwrap_or(u64::MAX);
                    default_probe.min(cap).max(2)
                }
                _ => default_probe,
            };
            if let Ok(q1) =
                self.engine
                    .dex
                    .quote_exact_in(&loop_def.pool_a, &view, probe_in, swap_for_y_a)
            {
                if q1.amount_out > 0 {
                    if let Ok(q2) = self.engine.dex.quote_exact_in(
                        &loop_def.pool_b,
                        &view,
                        q1.amount_out,
                        swap_for_y_b,
                    ) {
                        (Some(probe_in), Some(q1.amount_out), Some(q2.amount_out))
                    } else {
                        (Some(probe_in), Some(q1.amount_out), None)
                    }
                } else {
                    (None, None, None)
                }
            } else {
                (None, None, None)
            }
        } else {
            (None, None, None)
        };

        LiveLoopMarketContext {
            other_mint: other_mint_pk.map(|pk| pk.to_string()),
            loan_decimals,
            other_decimals,
            pool_a_price,
            pool_b_price,
            price_unit,
            spread_bps,
            probe_amount_in,
            probe_swap1_out,
            probe_swap2_out,
        }
    }

    fn refresh_live_prices(&self, loops: &[ArbLoop], clock: ClockContext) {
        let mut updated = Vec::with_capacity(loops.len().min(12));
        for loop_def in loops.iter().take(12) {
            let ctx = self.live_loop_market_context(loop_def, clock, false);
            if let (Some(pa), Some(pb), Some(spread)) =
                (ctx.pool_a_price, ctx.pool_b_price, ctx.spread_bps)
            {
                let loan_label =
                    crate::telegram_format::mint_label(&loop_def.loan_mint.to_string());
                let other_label = ctx
                    .other_mint
                    .as_deref()
                    .map(crate::telegram_format::mint_label)
                    .unwrap_or_else(|| "TOKEN".to_string());
                updated.push(crate::telegram_format::LiveLoopPrice {
                    dex_a: self.pool_dex_name(&loop_def.pool_a),
                    dex_b: self.pool_dex_name(&loop_def.pool_b),
                    pool_a: loop_def.pool_a.to_string(),
                    pool_b: loop_def.pool_b.to_string(),
                    pair_label: format!("{loan_label}/{other_label}"),
                    price_unit: ctx
                        .price_unit
                        .unwrap_or_else(|| format!("{other_label}/{loan_label}")),
                    price_a: pa,
                    price_b: pb,
                    spread_bps: spread,
                    slot: clock.slot.0,
                });
            }
        }
        if !updated.is_empty() {
            if let Ok(mut guard) = self.live_prices.lock() {
                *guard = updated;
            }
        }
    }
}

fn discovery_telegram_summary(
    loop_def: &ArbLoop,
    run: &RunOnceResult,
    dex_a: &str,
    dex_b: &str,
    market: LiveLoopMarketContext,
) -> crate::telegram::OpportunitySummary {
    let breakdown = &run.discovery.breakdown;
    let failure_reason = breakdown
        .rejection_reason
        .clone()
        .or_else(|| {
            if run.discovery.stage == OpportunityStage::MarginalRejected {
                Some(format!("marginal filter: {}", breakdown.decision))
            } else {
                None
            }
        })
        .or_else(|| {
            if run.discovery.prepared.is_none() {
                Some(format!(
                    "no execution: stage={:?} decision={}",
                    run.discovery.stage, breakdown.decision
                ))
            } else {
                None
            }
        });
    crate::telegram::OpportunitySummary {
        route_kind: "2-Leg".to_string(),
        dex_a: dex_a.to_string(),
        dex_b: dex_b.to_string(),
        pool_a: loop_def.pool_a.to_string(),
        pool_b: loop_def.pool_b.to_string(),
        hops_summary: None,
        loan_mint: loop_def.loan_mint.to_string(),
        other_mint: market.other_mint,
        loan_decimals: market.loan_decimals,
        other_decimals: market.other_decimals,
        pool_a_price: market.pool_a_price,
        pool_b_price: market.pool_b_price,
        price_unit: market.price_unit,
        spread_bps: market.spread_bps,
        probe_amount_in: market.probe_amount_in,
        probe_swap1_out: market.probe_swap1_out,
        probe_swap2_out: market.probe_swap2_out,
        borrow_amount: breakdown.flash_principal.max(breakdown.input_amount),
        flash_fee: breakdown.flash_fee,
        swap1_output: breakdown.swap1_output,
        swap1_fee: breakdown.swap1_fee,
        swap2_output: breakdown.swap2_output,
        swap2_fee: breakdown.swap2_fee,
        gross_profit_raw: breakdown.gross_profit_raw,
        net_profit_raw: breakdown.net_profit_raw,
        min_required_profit_raw: breakdown.min_required_profit_raw,
        network_fee_lamports: breakdown.network_fee_lamports,
        priority_fee_lamports: breakdown.priority_fee_lamports,
        tip_lamports: breakdown.tip_lamports,
        expected_p_land_bps: None,
        measured_cu_limit: None,
        units_consumed: None,
        quote_slot: Some(breakdown.quote_slot),
        signature: None,
        bundle_id: None,
        stage: format!("{:?}", run.discovery.stage),
        decision: breakdown.decision.clone(),
        outcome: format!("{:?}", run.discovery.stage),
        failure_reason,
    }
}

impl Bot {
    /// derivation, blockhash, and one `run_once` per configured loop.
    /// Returns whether any loop errored. Transport failures are soft (counted
    /// by the caller against the failure threshold); state uncertainty and
    /// fork regressions are fatal and propagate as `Err`.
    ///
    /// Pool and clock bytes come from the confirmed WebSocket store. This
    /// function does not read accounts over HTTP.
    pub(crate) fn run_cycle(
        &mut self,
        blockhash_source: &dyn BlockhashSource,
        wallet: &Pubkey,
    ) -> ArbResult<bool> {
        if !self.live_submit_budget.allows_execution() {
            info!("live submit budget exhausted; engine cycle skipped");
            return Ok(false);
        }
        if let Some(limit) = self.max_runtime {
            if self.search_started_at.elapsed() >= limit {
                info!(
                    limit_secs = limit.as_secs(),
                    "max runtime reached; engine cycle skipped"
                );
                return Ok(false);
            }
        }
        Metrics::inc(&self.metrics.cycles);
        if !self.feed.is_healthy() {
            self.store
                .mark_uncertain_external("WebSocket feed unhealthy before engine cycle");
            return Ok(true);
        }

        // Account state on this path comes from the WebSocket store. The
        // blockhash is still an RPC read because a transaction cannot be
        // sealed from account notifications alone.
        let (clock_result, clock_elapsed, blockhash_result) = std::thread::scope(|scope| {
            let clock_task = scope.spawn(|| {
                let started = Instant::now();
                let result = self.clock_from_store();
                (result, started.elapsed())
            });
            let blockhash_task = scope.spawn(|| {
                let started = Instant::now();
                let blockhash = blockhash_source.latest_blockhash()?;
                let block_height = blockhash_source.block_height()?;
                Ok::<_, ArbError>((blockhash, block_height, started.elapsed()))
            });

            let (clock_result, clock_elapsed) = clock_task.join().unwrap_or_else(|_| {
                (
                    Err(ArbError::Provider(ProviderError::Transport(
                        "clock/account fetch worker panicked".into(),
                    ))),
                    Duration::ZERO,
                )
            });
            let blockhash_result = blockhash_task.join().unwrap_or_else(|_| {
                Err(ArbError::Provider(ProviderError::Transport(
                    "blockhash fetch worker panicked".into(),
                )))
            });
            (clock_result, clock_elapsed, blockhash_result)
        });

        let clock = match clock_result {
            Ok(clock) => clock,
            Err(err) => return self.classify_cycle_error(err),
        };
        self.engine.observe_clock(clock);
        Metrics::set(&self.metrics.slot_cadence_us, self.engine.cadence_us());
        Metrics::observe(&self.metrics.rpc_bootstrap_latency, clock_elapsed);
        let (blockhash, block_height, blockhash_elapsed) = match blockhash_result {
            Ok(result) => result,
            Err(err) => return self.classify_cycle_error(err),
        };
        Metrics::observe(&self.metrics.blockhash_latency, blockhash_elapsed);

        self.refresh_live_prices(&self.loops, clock);
        if let Ok(mut tg) = self.telegram.lock() {
            tg.maybe_flush();
        }

        self.cycle_sweep_counter = self.cycle_sweep_counter.saturating_add(1);
        let full_sweep =
            self.all_loops_dirty || self.loops.len() <= 8 || self.cycle_sweep_counter % 16 == 1;
        let dirty_loop_set: Option<std::collections::HashSet<usize>> = if full_sweep {
            None
        } else {
            let mut affected = std::collections::HashSet::new();
            for key in &self.dirty_keys {
                if *key == solana_sdk::sysvar::clock::ID {
                    continue;
                }
                if let Some(indices) = self.loop_account_index.get(key) {
                    affected.extend(indices.iter().copied());
                }
            }
            Some(affected)
        };
        self.all_loops_dirty = false;
        self.dirty_keys.clear();

        let mut cycle_had_error = false;
        let loops = self.loops.clone();
        let mut ready_loops: Vec<(ArbLoop, FlashArbAccounts)> = Vec::with_capacity(loops.len());
        let mut pending_hydrate: Vec<Pubkey> = Vec::new();
        let mut deferred_loop_indices: Vec<usize> = Vec::new();
        self.relieve_feed_pressure();
        for (loop_idx, loop_def) in loops.iter().enumerate() {
            if let Some(ref dirty_set) = dirty_loop_set {
                if !dirty_set.contains(&loop_idx) {
                    continue;
                }
            }
            self.relieve_feed_pressure();
            if !self.feed.is_healthy() {
                self.store
                    .mark_uncertain_external("WebSocket feed disconnected during engine cycle");
                return Ok(true);
            }
            let bootstrap_keys = [
                loop_def.flash_reserve,
                loop_def.loan_mint,
                loop_def.pool_a,
                loop_def.pool_b,
            ];
            let bootstrap = match self.store.bundle(
                &bootstrap_keys,
                clock,
                self.risk.max_slot_skew,
                self.risk.max_staleness_slots,
            ) {
                Err(err) if is_incoherent_snapshot_error(&err) => {
                    Metrics::inc(&self.metrics.incoherent_refreshes_total);
                    for key in &bootstrap_keys {
                        if !pending_hydrate.contains(key) {
                            pending_hydrate.push(*key);
                        }
                    }
                    let cache_key = pool_bundle_cache_key(loop_def);
                    let fingerprint = loop_discovery_fingerprint(&self.store, loop_def);
                    if let Some(cached_keys) = self
                        .pool_bundle_cache
                        .keys_if_fresh(&cache_key, fingerprint)
                    {
                        for key in &cached_keys {
                            if !pending_hydrate.contains(key) {
                                pending_hydrate.push(*key);
                            }
                        }
                    }
                    deferred_loop_indices.push(loop_idx);
                    continue;
                }
                result => result,
            };
            let bootstrap = match bootstrap {
                Ok(bootstrap) => bootstrap,
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        warn!(error = %err, "state gap during discovery; aborting cycle for full snapshot recovery");
                        self.store.mark_uncertain_external(format!(
                            "state gap during discovery bootstrap: {err}"
                        ));
                        return Ok(true);
                    }
                    warn!(error = %err, "loop bootstrap incomplete");
                    cycle_had_error = true;
                    continue;
                }
            };

            let cache_key = pool_bundle_cache_key(loop_def);
            let fingerprint = loop_discovery_fingerprint(&self.store, loop_def);
            let discovered_keys_all: Vec<Pubkey> = match self
                .pool_bundle_cache
                .keys_if_fresh(&cache_key, fingerprint)
            {
                Some(keys) => keys,
                None => {
                    let discovery_started = Instant::now();
                    let discovered = match self.engine.discover_keys(loop_def, &bootstrap) {
                        Ok(discovered) => discovered,
                        Err(err) => {
                            if is_fatal_state_error(&err) {
                                warn!(error = %err, "state gap during key discovery; aborting cycle for full snapshot recovery");
                                self.store.mark_uncertain_external(format!(
                                    "state gap during account-key discovery: {err}"
                                ));
                                return Ok(true);
                            }
                            warn!(error = %err, "loop key discovery failed");
                            cycle_had_error = true;
                            continue;
                        }
                    };
                    Metrics::observe(&self.metrics.discovery_latency, discovery_started.elapsed());
                    for key in &discovered.required {
                        self.optional_keys.remove(key);
                    }
                    for key in &discovered.optional {
                        if !discovered.required.contains(key) {
                            self.optional_keys.insert(*key);
                        }
                    }
                    let mut all_keys = discovered.required;
                    all_keys.extend(discovered.optional);
                    self.pool_bundle_cache
                        .store(cache_key, all_keys.clone(), fingerprint);
                    self.register_loop_keys(loop_idx, &all_keys);
                    all_keys
                }
            };
            let fresh: Vec<Pubkey> = discovered_keys_all
                .iter()
                .filter(|key| !self.tracked_keys.contains(key))
                .copied()
                .collect();
            if !fresh.is_empty() {
                if let Err(err) = self.feed.subscribe(&fresh) {
                    warn!(error = %err, "failed to subscribe to newly discovered accounts");
                    cycle_had_error = true;
                    continue;
                }
                for key in &fresh {
                    self.tracked_keys.push(*key);
                    if !pending_hydrate.contains(key) {
                        pending_hydrate.push(*key);
                    }
                }
                if let Some(grpc_keys) = &self.grpc_tracked_keys {
                    if let Ok(mut guard) = grpc_keys.write() {
                        guard.extend(fresh.iter().copied());
                    }
                }
                deferred_loop_indices.push(loop_idx);
                continue;
            }

            let account_derivation_started = Instant::now();
            let account_derivation_result = self.build_loop_accounts(loop_def, clock, wallet);
            Metrics::observe(
                &self.metrics.account_derivation_latency,
                account_derivation_started.elapsed(),
            );
            let accounts = match account_derivation_result {
                Ok(accounts) => Ok(accounts),
                Err(err) if is_incoherent_snapshot_error(&err) => {
                    Metrics::inc(&self.metrics.incoherent_refreshes_total);
                    for key in bootstrap_keys.iter().chain(discovered_keys_all.iter()) {
                        if !pending_hydrate.contains(key) {
                            pending_hydrate.push(*key);
                        }
                    }
                    deferred_loop_indices.push(loop_idx);
                    continue;
                }
                Err(err) => Err(err),
            };
            match accounts {
                Ok(accounts) => ready_loops.push((loop_def.clone(), accounts)),
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        warn!(error = %err, "state gap during account derivation; aborting cycle for full snapshot recovery");
                        self.store.mark_uncertain_external(format!(
                            "state gap during account derivation: {err}"
                        ));
                        return Ok(true);
                    }
                    warn!(error = %err, "loop account derivation failed");
                    cycle_had_error = true;
                }
            }
        }

        if !pending_hydrate.is_empty() {
            match self.fetcher.fetch_accounts(&pending_hydrate) {
                Ok(snapshots) => {
                    let mut hydrated_count = 0usize;
                    for snapshot in snapshots {
                        let update = AccountUpdate {
                            pubkey: snapshot.pubkey,
                            owner: snapshot.owner,
                            data: snapshot.data,
                            slot: snapshot.slot.0,
                            write_version: self
                                .write_version_counter
                                .fetch_add(1, Ordering::SeqCst)
                                + 1,
                            provider: snapshot.provider,
                            received_at_ns: snapshot.received_at_ns,
                        };
                        if self.store.apply(update).is_ok() {
                            hydrated_count += 1;
                        }
                    }
                    debug!(
                        requested = pending_hydrate.len(),
                        hydrated = hydrated_count,
                        "batch-hydrated newly discovered loop dependencies"
                    );
                    for loop_idx in deferred_loop_indices {
                        let loop_def = &loops[loop_idx];
                        match self.build_loop_accounts(loop_def, clock, wallet) {
                            Ok(accounts) => ready_loops.push((loop_def.clone(), accounts)),
                            Err(err) if is_incoherent_snapshot_error(&err) => {
                                warn!(error = %err, "incoherent WebSocket snapshot persisted after targeted refresh");
                                self.store.mark_uncertain_external(
                                    "incoherent WebSocket snapshot after targeted refresh",
                                );
                                return Ok(true);
                            }
                            Err(err) => {
                                warn!(error = %err, "deferred loop hydration incomplete");
                                cycle_had_error = true;
                            }
                        }
                    }
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        requested = pending_hydrate.len(),
                        "batch HTTP hydration of newly discovered accounts failed"
                    );
                    cycle_had_error = true;
                }
            }
        }

        self.refresh_live_prices(&self.loops, clock);
        if let Ok(mut tg) = self.telegram.lock() {
            tg.maybe_flush();
        }

        if !self.feed.is_healthy() {
            self.store
                .mark_uncertain_external("WebSocket feed disconnected before evaluation");
            return Ok(true);
        }

        let ready_count = ready_loops.len();
        self.engine.reset_discovery_funnel();
        self.engine.funnel.loops_ready.store(
            u64::try_from(ready_count).unwrap_or(0),
            std::sync::atomic::Ordering::Relaxed,
        );
        let eval_results: Vec<(ArbLoop, ArbResult<RunOnceResult>, Duration)> = if self
            .live_submit_budget
            .is_bounded()
        {
            // A finite budget must not evaluate loops in parallel: each
            // worker could sign before the first result is observed.
            self.execute_loops_until_budget(ready_loops, clock, &blockhash, block_height)
        } else if self.eval_parallelism > 1 && ready_loops.len() > 1 {
            let mut collected = Vec::with_capacity(ready_loops.len());
            for chunk in ready_loops.chunks(self.eval_parallelism) {
                let chunk_out = std::thread::scope(|scope| {
                    let handles: Vec<_> = chunk
                        .iter()
                        .map(|(loop_def, accounts)| {
                            scope.spawn(|| {
                                let started = Instant::now();
                                let res = self.engine.run_once(
                                    loop_def,
                                    clock,
                                    accounts,
                                    &blockhash,
                                    block_height,
                                );
                                (loop_def.clone(), res, started.elapsed())
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| {
                            h.join().unwrap_or_else(|_| {
                                (
                                    chunk[0].0.clone(),
                                    Err(ArbError::Executor("parallel eval worker panicked".into())),
                                    Duration::ZERO,
                                )
                            })
                        })
                        .collect::<Vec<_>>()
                });
                collected.extend(chunk_out);
            }
            collected
        } else {
            ready_loops
                .into_iter()
                .map(|(loop_def, accounts)| {
                    let started = Instant::now();
                    let res =
                        self.engine
                            .run_once(&loop_def, clock, &accounts, &blockhash, block_height);
                    (loop_def, res, started.elapsed())
                })
                .collect()
        };

        for (loop_def, evaluation_result, elapsed) in eval_results {
            Metrics::observe(&self.metrics.evaluation_execution_latency, elapsed);
            Metrics::observe(&self.metrics.quote_size_latency, elapsed);
            if let Err(err) = &evaluation_result {
                if is_incoherent_snapshot_error(err) {
                    Metrics::inc(&self.metrics.incoherent_refreshes_total);
                    warn!(error = %err, "incoherent WebSocket snapshot during evaluation");
                    self.store
                        .mark_uncertain_external("incoherent WebSocket snapshot during evaluation");
                    return Ok(true);
                }
            }
            match evaluation_result {
                Ok(run) => {
                    let dex_a = self.pool_dex_name(&loop_def.pool_a);
                    let dex_b = self.pool_dex_name(&loop_def.pool_b);
                    let bd = &run.discovery.breakdown;
                    if bd.priority_fee_lamports > 0 {
                        Metrics::set(
                            &self.metrics.priority_fee_lamports,
                            bd.priority_fee_lamports.saturating_add(bd.tip_lamports),
                        );
                    }
                    if bd.net_profit_raw != 0 {
                        Metrics::set_i64(
                            &self.metrics.net_profit_raw,
                            i64::try_from(bd.net_profit_raw).unwrap_or(if bd.net_profit_raw < 0 {
                                i64::MIN
                            } else {
                                i64::MAX
                            }),
                        );
                    }
                    let need_probe =
                        run.report.is_none() && bd.flash_principal == 0 && bd.input_amount == 0;
                    let market = self.live_loop_market_context(&loop_def, clock, need_probe);
                    if let Ok(mut tg) = self.telegram.lock() {
                        if let Some(report) = &run.report {
                            let (signature, bundle_id, units_consumed, failure_reason, outcome_str) =
                                outcome_execution_details(&report.outcome);
                            tg.record(crate::telegram::OpportunitySummary {
                                route_kind: "2-Leg".to_string(),
                                dex_a,
                                dex_b,
                                pool_a: loop_def.pool_a.to_string(),
                                pool_b: loop_def.pool_b.to_string(),
                                hops_summary: None,
                                loan_mint: loop_def.loan_mint.to_string(),
                                other_mint: market.other_mint,
                                loan_decimals: market.loan_decimals,
                                other_decimals: market.other_decimals,
                                pool_a_price: market.pool_a_price,
                                pool_b_price: market.pool_b_price,
                                price_unit: market.price_unit,
                                spread_bps: market.spread_bps,
                                probe_amount_in: market.probe_amount_in,
                                probe_swap1_out: market.probe_swap1_out,
                                probe_swap2_out: market.probe_swap2_out,
                                borrow_amount: report.loan_amount,
                                flash_fee: bd.flash_fee,
                                swap1_output: bd.swap1_output,
                                swap1_fee: bd.swap1_fee,
                                swap2_output: bd.swap2_output,
                                swap2_fee: bd.swap2_fee,
                                gross_profit_raw: report.gross_profit_raw,
                                net_profit_raw: report.net_profit_raw,
                                min_required_profit_raw: self.risk.min_net_profit_raw,
                                network_fee_lamports: bd.network_fee_lamports,
                                priority_fee_lamports: report.priority_fee_lamports,
                                tip_lamports: report.tip_lamports,
                                expected_p_land_bps: Some(report.expected_p_land_bps),
                                measured_cu_limit: Some(report.measured_cu_limit),
                                units_consumed,
                                quote_slot: Some(bd.quote_slot),
                                signature,
                                bundle_id,
                                stage: format!("{:?}", run.discovery.stage),
                                decision: bd.decision.clone(),
                                outcome: outcome_str,
                                failure_reason,
                            });
                        } else {
                            tg.record(discovery_telegram_summary(
                                &loop_def, &run, &dex_a, &dex_b, market,
                            ));
                        }
                    }
                    let Some(report) = run.report else {
                        debug!(
                            pool_a = %loop_def.pool_a,
                            pool_b = %loop_def.pool_b,
                            stage = ?run.discovery.stage,
                            decision = %run.discovery.breakdown.decision,
                            "loop evaluated without execution"
                        );
                        continue;
                    };
                    log_cycle_report(&report, &self.audit);
                    Metrics::inc(&self.metrics.opportunities);
                    Metrics::inc(&self.metrics.simulations_ok);
                    Metrics::set(
                        &self.metrics.priority_fee_lamports,
                        report
                            .priority_fee_lamports
                            .saturating_add(report.tip_lamports),
                    );
                    Metrics::set_i64(
                        &self.metrics.net_profit_raw,
                        i64::try_from(report.net_profit_raw).unwrap_or(
                            if report.net_profit_raw < 0 {
                                i64::MIN
                            } else {
                                i64::MAX
                            },
                        ),
                    );
                    Metrics::observe(
                        &self.metrics.compose_simulate_latency,
                        std::time::Duration::from_nanos(report.compose_simulate_elapsed_ns),
                    );
                    if matches!(
                        &report.outcome,
                        arb_executor::ExecutionOutcome::Submitted { .. }
                            | arb_executor::ExecutionOutcome::BundleSubmitted { .. }
                    ) {
                        Metrics::observe(
                            &self.metrics.sign_send_latency,
                            std::time::Duration::from_nanos(report.sign_send_elapsed_ns),
                        );
                    }
                    self.queue_pending(&report)?;
                }
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        warn!(error = %err, "state gap during evaluation; aborting cycle for full snapshot recovery");
                        self.store.mark_uncertain_external(format!(
                            "state gap during opportunity evaluation: {err}"
                        ));
                        return Ok(true);
                    }
                    match &err {
                        ArbError::Risk(_) => Metrics::inc(&self.metrics.risk_rejections),
                        ArbError::Simulation(_) => Metrics::inc(&self.metrics.simulations_failed),
                        _ => Metrics::inc(&self.metrics.plans_rejected),
                    }
                    let dex_a = self.pool_dex_name(&loop_def.pool_a);
                    let dex_b = self.pool_dex_name(&loop_def.pool_b);
                    let market = self.live_loop_market_context(&loop_def, clock, true);
                    if let Ok(mut tg) = self.telegram.lock() {
                        tg.record(crate::telegram::OpportunitySummary {
                            route_kind: "2-Leg".to_string(),
                            dex_a,
                            dex_b,
                            pool_a: loop_def.pool_a.to_string(),
                            pool_b: loop_def.pool_b.to_string(),
                            hops_summary: None,
                            loan_mint: loop_def.loan_mint.to_string(),
                            other_mint: market.other_mint,
                            loan_decimals: market.loan_decimals,
                            other_decimals: market.other_decimals,
                            pool_a_price: market.pool_a_price,
                            pool_b_price: market.pool_b_price,
                            price_unit: market.price_unit,
                            spread_bps: market.spread_bps,
                            probe_amount_in: market.probe_amount_in,
                            probe_swap1_out: market.probe_swap1_out,
                            probe_swap2_out: market.probe_swap2_out,
                            borrow_amount: 0,
                            flash_fee: 0,
                            swap1_output: 0,
                            swap1_fee: 0,
                            swap2_output: 0,
                            swap2_fee: 0,
                            gross_profit_raw: 0,
                            net_profit_raw: 0,
                            min_required_profit_raw: self.risk.min_net_profit_raw,
                            network_fee_lamports: 0,
                            priority_fee_lamports: 0,
                            tip_lamports: 0,
                            expected_p_land_bps: None,
                            measured_cu_limit: None,
                            units_consumed: None,
                            quote_slot: Some(clock.slot.0),
                            signature: None,
                            bundle_id: None,
                            stage: "ExecutionRejected".to_string(),
                            decision: "error".to_string(),
                            outcome: "Rejected".to_string(),
                            failure_reason: Some(err.to_string()),
                        });
                    }
                    warn!(error = %err, "loop cycle rejected");
                    cycle_had_error = true;
                }
            }
        }

        let funnel = self.engine.funnel_snapshot();
        let (marginal_pass, exact_priced, above_min_profit) = self.engine.discovery_funnel();
        info!(
            loops = self.loops.len(),
            ready = funnel.loops_ready,
            state_valid = funnel.state_valid,
            marginal_pass,
            marginal_reject = funnel.marginal_reject,
            exact_priced,
            quote_failed = funnel.quote_failed,
            profit_calculated = funnel.profit_calculated,
            above_min_profit,
            risk_pass = funnel.risk_pass,
            risk_reject = funnel.risk_reject,
            execution_eligible = funnel.execution_eligible,
            execution_unavailable = funnel.execution_unavailable,
            min_net_profit_raw = self.risk.min_net_profit_raw,
            "discovery funnel"
        );

        self.refresh_live_prices(&self.loops, clock);
        if let Ok(mut tg) = self.telegram.lock() {
            tg.maybe_flush();
        }

        if !self.feed.is_healthy() {
            self.store
                .mark_uncertain_external("WebSocket feed disconnected before multi-hop evaluation");
            return Ok(true);
        }

        if !self.live_submit_budget.allows_execution() {
            info!("skipping multi-hop execution because the live submit budget is exhausted");
        } else {
            match self.run_multi_hop_stage(&loops, clock, wallet, &blockhash, block_height) {
                Ok(false) => {}
                Ok(true) => cycle_had_error = true,
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        self.kill_switch
                            .engage("state uncertainty or fork detected");
                        return Err(err);
                    }
                    match &err {
                        ArbError::Risk(_) => Metrics::inc(&self.metrics.risk_rejections),
                        ArbError::Simulation(_) => Metrics::inc(&self.metrics.simulations_failed),
                        _ => Metrics::inc(&self.metrics.plans_rejected),
                    }
                    if let Ok(mut tg) = self.telegram.lock() {
                        tg.record(crate::telegram::OpportunitySummary {
                            route_kind: "Multi-Hop".to_string(),
                            dex_a: "Multi-Hop".to_string(),
                            dex_b: "Route".to_string(),
                            pool_a: "multi-hop".to_string(),
                            pool_b: "multi-hop".to_string(),
                            hops_summary: None,
                            loan_mint: String::new(),
                            other_mint: None,
                            loan_decimals: None,
                            other_decimals: None,
                            pool_a_price: None,
                            pool_b_price: None,
                            price_unit: None,
                            spread_bps: None,
                            probe_amount_in: None,
                            probe_swap1_out: None,
                            probe_swap2_out: None,
                            borrow_amount: 0,
                            flash_fee: 0,
                            swap1_output: 0,
                            swap1_fee: 0,
                            swap2_output: 0,
                            swap2_fee: 0,
                            gross_profit_raw: 0,
                            net_profit_raw: 0,
                            min_required_profit_raw: self.risk.min_net_profit_raw,
                            network_fee_lamports: 0,
                            priority_fee_lamports: 0,
                            tip_lamports: 0,
                            expected_p_land_bps: None,
                            measured_cu_limit: None,
                            units_consumed: None,
                            quote_slot: Some(clock.slot.0),
                            signature: None,
                            bundle_id: None,
                            stage: "MultiHopRejected".to_string(),
                            decision: "error".to_string(),
                            outcome: "Rejected".to_string(),
                            failure_reason: Some(err.to_string()),
                        });
                    }
                    warn!(error = %err, "multi-hop cycle rejected");
                    cycle_had_error = true;
                }
            }
        }

        if self.engine.strategy.reconcile_every_n_cycles > 0 {
            self.cycles_since_reconcile = self.cycles_since_reconcile.saturating_add(1);
            if self.cycles_since_reconcile >= self.engine.strategy.reconcile_every_n_cycles {
                self.cycles_since_reconcile = 0;
                let reconciliation_started = Instant::now();
                let reconciliation_result = self.reconcile_once();
                Metrics::observe(
                    &self.metrics.reconciliation_latency,
                    reconciliation_started.elapsed(),
                );
                match reconciliation_result {
                    Ok(true) => {
                        self.consecutive_reconcile_divergences = 0;
                    }
                    Ok(false) => {
                        self.consecutive_reconcile_divergences =
                            self.consecutive_reconcile_divergences.saturating_add(1);
                        if self.consecutive_reconcile_divergences >= 3 {
                            warn!(
                                "repeated finalized state reconciliation divergence; cycle continues"
                            );
                        }
                        cycle_had_error = true;
                    }
                    Err(err) => {
                        warn!(error = %err, "finalized reconciliation failed; cycle continues");
                        cycle_had_error = true;
                    }
                }
            }
        }

        self.refresh_live_prices(&self.loops, clock);
        if let Ok(mut tg) = self.telegram.lock() {
            tg.maybe_flush();
        }

        Ok(cycle_had_error)
    }

    /// Discard queued feed events while a cycle is quoting. Applying them
    /// mid-cycle can mark a fork. Leaving them queued overflows the feed
    /// before the marginal filter runs.
    fn relieve_feed_pressure(&mut self) {
        loop {
            match self
                .feed
                .next_events(Duration::ZERO, self.max_feed_events_per_tick.max(1))
            {
                Ok(events) if events.is_empty() => break,
                Ok(_) => {}
                Err(err) => {
                    debug!(error = %err, "feed pressure drain stopped");
                    break;
                }
            }
        }
    }

    /// Fetches every retained subscription through confirmed HTTP RPC and
    /// atomically replaces the store before live quoting resumes.
    pub(crate) fn rebuild_snapshot(&mut self) -> ArbResult<()> {
        // Keep clock and all recovery accounts on one selected HTTP provider;
        // the registry fails over the whole bundle rather than mixing providers.
        let (_clock, snapshots) = self.fetcher.fetch_clock_and_accounts(&self.tracked_keys)?;
        let returned: std::collections::HashSet<Pubkey> =
            snapshots.iter().map(|snapshot| snapshot.pubkey).collect();
        let missing: Vec<Pubkey> = self
            .tracked_keys
            .iter()
            .filter(|key| !returned.contains(key) && !self.optional_keys.contains(key))
            .copied()
            .collect();
        if !missing.is_empty() {
            return Err(ArbError::Provider(ProviderError::Transport(format!(
                "recovery snapshot missing {} tracked account(s): {}",
                missing.len(),
                missing
                    .iter()
                    .take(8)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ))));
        }

        let updates = snapshots
            .into_iter()
            .map(|snapshot| AccountUpdate {
                pubkey: snapshot.pubkey,
                owner: snapshot.owner,
                data: snapshot.data,
                slot: snapshot.slot.0,
                write_version: self.write_version_counter.fetch_add(1, Ordering::SeqCst) + 1,
                provider: snapshot.provider,
                received_at_ns: snapshot.received_at_ns,
            })
            .collect();
        self.store.replace_all(updates)?;
        Ok(())
    }

    /// Every cycle-step failure is reported and the process keeps running.
    fn classify_cycle_error(&self, err: ArbError) -> ArbResult<bool> {
        warn!(error = %err, "cycle step failed; continuing");
        Ok(true)
    }

    /// Build candidate topology from the full ranked inventory when available.
    /// Inventory metadata only contributes edges; every candidate is later
    /// checked against actual account state before dependency discovery/quoting.
    fn build_route_graph(&self, loops: &[ArbLoop], clock: ClockContext) -> ArbResult<RouteGraph> {
        if !self.pool_universe.is_empty() {
            return Ok(route_graph_from_inventory(&self.pool_universe));
        }

        let mut graph = RouteGraph::new();
        // Backward-compatible path for hand-written loop configurations that
        // do not provide a discovery inventory.
        let mut pools: Vec<Pubkey> = Vec::new();
        for loop_def in loops {
            pools.push(loop_def.pool_a);
            pools.push(loop_def.pool_b);
        }
        pools.sort_unstable();
        pools.dedup();
        for pool in pools {
            let view = self.engine.store.bundle(
                &[pool],
                clock,
                self.engine.risk.max_slot_skew,
                self.engine.effective_max_staleness_slots(),
            )?;
            if let Err(err) = graph.add_pool_from_view(pool, self.engine.dex.as_ref(), &view) {
                warn!(error = %err, pool = %pool, "pool excluded from multi-hop graph");
            }
        }
        Ok(graph)
    }

    fn multi_hop_bootstrap_keys(route: &MultiHopRoute) -> Vec<Pubkey> {
        let mut keys = vec![route.flash_reserve, route.loan_mint];
        for hop in &route.hops {
            keys.push(hop.pool);
            keys.push(hop.direction.input_mint);
            keys.push(hop.direction.output_mint);
        }
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    /// Resolve one metadata route against the actual pool state. The inventory
    /// cannot override the adapter's decoded mint pair or swap direction.
    fn route_matches_snapshot(
        &self,
        route: &MultiHopRoute,
        view: &arb_types::SnapshotView,
    ) -> bool {
        route.hops.iter().all(|hop| {
            let pair = match self.engine.dex.pool_mints(&hop.pool, view) {
                Ok(pair) => pair,
                Err(_) => return false,
            };
            let (input, output) = match hop.direction.swap_for_y {
                arb_types::SwapForY::X_TO_Y => (pair.x, pair.y),
                arb_types::SwapForY::Y_TO_X => (pair.y, pair.x),
            };
            input == hop.direction.input_mint && output == hop.direction.output_mint
        })
    }

    /// Evict only temporary subscriptions that have not been used for a full
    /// route-scan window. Configured loops, Clock, and primary oracle reserves
    /// are protected from eviction.
    fn admit_multi_hop_subscriptions(
        &mut self,
        requested: Vec<Pubkey>,
        active_route_keys: &std::collections::HashSet<Pubkey>,
        cycle: u64,
    ) -> Vec<Pubkey> {
        let maximum = self.feed.max_account_subscriptions();
        let current = self.feed.account_subscription_count();
        let new_requested = requested
            .iter()
            .filter(|key| !self.feed.is_subscribed(key))
            .count();
        let projected = current.saturating_add(new_requested);
        let needed = projected.saturating_sub(maximum);

        if needed > 0 {
            let subscribed_keys: std::collections::HashSet<Pubkey> = self
                .subscription_last_used_cycle
                .keys()
                .filter(|key| self.feed.is_subscribed(key))
                .copied()
                .collect();
            let candidates = expired_multi_hop_subscription_candidates(
                &self.protected_subscription_keys,
                active_route_keys,
                &subscribed_keys,
                &self.subscription_last_used_cycle,
                cycle,
                MULTI_HOP_SUBSCRIPTION_LEASE_CYCLES,
            );

            let evictions: Vec<Pubkey> = candidates
                .into_iter()
                .take(needed)
                .map(|(_, key)| key)
                .collect();
            if !evictions.is_empty() {
                let requested_evictions = evictions.len();
                let unsubscribe_result = self.feed.unsubscribe(&evictions);
                let actually_evicted: Vec<Pubkey> = evictions
                    .into_iter()
                    .filter(|key| !self.feed.is_subscribed(key))
                    .collect();
                if !actually_evicted.is_empty() {
                    let evicted_set: std::collections::HashSet<Pubkey> =
                        actually_evicted.iter().copied().collect();
                    self.tracked_keys.retain(|key| !evicted_set.contains(key));
                    self.subscription_last_used_cycle
                        .retain(|key, _| !evicted_set.contains(key));
                    self.store.remove_many(&actually_evicted);
                    if let Some(grpc_keys) = &self.grpc_tracked_keys {
                        if let Ok(mut guard) = grpc_keys.write() {
                            for key in &actually_evicted {
                                guard.remove(key);
                            }
                        }
                    }
                    debug!(
                        evicted = actually_evicted.len(),
                        active_route_keys = active_route_keys.len(),
                        tracked_accounts = self.tracked_keys.len(),
                        "expired multi-hop account subscriptions recycled"
                    );
                }
                if let Err(err) = unsubscribe_result {
                    warn!(
                        error = %err,
                        requested_evictions,
                        "some expired WebSocket subscriptions could not be released"
                    );
                }
            }
        }

        let available = maximum.saturating_sub(self.feed.account_subscription_count());
        let mut accepted = Vec::with_capacity(requested.len().min(available));
        let mut new_count = 0usize;
        let mut deferred = 0usize;
        for key in requested {
            if self.feed.is_subscribed(&key) {
                accepted.push(key);
            } else if new_count < available {
                accepted.push(key);
                new_count += 1;
            } else {
                deferred += 1;
            }
        }
        if deferred > 0 {
            warn!(
                deferred,
                available,
                tracked_accounts = self.feed.account_subscription_count(),
                maximum,
                "multi-hop hydration deferred keys until a temporary subscription lease expires"
            );
        }
        accepted
    }

    /// Hydrate candidate route dependencies over bounded WebSocket batches.
    /// A route becomes quote-ready only after every required account exists,
    /// the complete bundle is slot-coherent, and dependency discovery reaches
    /// a fixpoint. Missing optional accounts are subscribed when capacity
    /// allows, but never turn into fabricated required state.
    fn hydrate_multi_hop_routes(
        &mut self,
        routes: &[MultiHopRoute],
        clock: ClockContext,
    ) -> Vec<MultiHopRoute> {
        if routes.is_empty() {
            return Vec::new();
        }

        self.multi_hop_cycle_count = self.multi_hop_cycle_count.saturating_add(1);
        let cycle = self.multi_hop_cycle_count;
        let mut active_route_keys = std::collections::HashSet::new();
        let scan_count = routes.len().min(MAX_MULTI_HOP_SCAN_PER_CYCLE);
        let start = self.multi_hop_route_cursor % routes.len();
        let mut scanned_routes = 0usize;
        let mut required_subscriptions = std::collections::BTreeSet::new();
        let mut optional_subscriptions = std::collections::BTreeSet::new();
        let mut ready = Vec::with_capacity(MAX_MULTI_HOP_READY_PER_CYCLE);

        for offset in 0..scan_count {
            if ready.len() >= MAX_MULTI_HOP_READY_PER_CYCLE
                || required_subscriptions.len() >= MAX_MULTI_HOP_NEW_SUBSCRIPTIONS_PER_CYCLE
            {
                break;
            }
            let route = &routes[(start + offset) % routes.len()];
            scanned_routes += 1;
            let bootstrap_keys = Self::multi_hop_bootstrap_keys(route);
            for key in &bootstrap_keys {
                if self.feed.is_subscribed(key) {
                    active_route_keys.insert(*key);
                    self.subscription_last_used_cycle.insert(*key, cycle);
                }
            }
            let missing_base: Vec<Pubkey> = bootstrap_keys
                .iter()
                .filter(|key| self.store.get(key).is_none())
                .copied()
                .collect();
            for key in &missing_base {
                if !self.tracked_keys.contains(key)
                    && required_subscriptions.len() < MAX_MULTI_HOP_NEW_SUBSCRIPTIONS_PER_CYCLE
                {
                    required_subscriptions.insert(*key);
                }
            }
            if !missing_base.is_empty() {
                continue;
            }

            let mut view = match self.store.bundle(
                &bootstrap_keys,
                clock,
                self.engine.risk.max_slot_skew,
                self.engine.effective_max_staleness_slots(),
            ) {
                Ok(view) => view,
                Err(_) => continue,
            };
            if !self.route_matches_snapshot(route, &view) {
                continue;
            }

            let mut discovered = match self.engine.discover_route_keys(route, &view) {
                Ok(keys) => keys,
                Err(_) => continue,
            };
            for key in discovered.required.iter().chain(discovered.optional.iter()) {
                if self.feed.is_subscribed(key) {
                    active_route_keys.insert(*key);
                    self.subscription_last_used_cycle.insert(*key, cycle);
                }
            }
            let max_rounds = self
                .engine
                .strategy
                .max_discovery_rounds
                .clamp(1, MAX_MULTI_HOP_DEPENDENCY_ROUNDS);
            let mut converged = false;

            for _ in 0..max_rounds {
                let missing_required: Vec<Pubkey> = discovered
                    .required
                    .iter()
                    .filter(|key| self.store.get(key).is_none())
                    .copied()
                    .collect();
                for key in &missing_required {
                    if !self.tracked_keys.contains(key)
                        && required_subscriptions.len() < MAX_MULTI_HOP_NEW_SUBSCRIPTIONS_PER_CYCLE
                    {
                        required_subscriptions.insert(*key);
                    }
                }
                for key in &discovered.optional {
                    if self.store.get(key).is_none()
                        && !self.tracked_keys.contains(key)
                        && optional_subscriptions.len() < MAX_MULTI_HOP_NEW_SUBSCRIPTIONS_PER_CYCLE
                    {
                        optional_subscriptions.insert(*key);
                    }
                }
                if !missing_required.is_empty() {
                    break;
                }

                for key in discovered.required.iter().chain(discovered.optional.iter()) {
                    if self.feed.is_subscribed(key) {
                        active_route_keys.insert(*key);
                        self.subscription_last_used_cycle.insert(*key, cycle);
                    }
                }
                let mut view_keys = bootstrap_keys.clone();
                view_keys.extend(discovered.required.iter().copied());
                view_keys.extend(
                    discovered
                        .optional
                        .iter()
                        .filter(|key| self.store.get(key).is_some())
                        .copied(),
                );
                view_keys.sort_unstable();
                view_keys.dedup();
                let next_view = match self.store.bundle(
                    &view_keys,
                    clock,
                    self.engine.risk.max_slot_skew,
                    self.engine.effective_max_staleness_slots(),
                ) {
                    Ok(view) => view,
                    Err(_) => break,
                };
                let next_discovered = match self.engine.discover_route_keys(route, &next_view) {
                    Ok(keys) => keys,
                    Err(_) => break,
                };
                if next_discovered == discovered {
                    converged = true;
                    view = next_view;
                    break;
                }
                discovered = next_discovered;
                view = next_view;
            }

            if converged && self.route_matches_snapshot(route, &view) {
                ready.push(route.clone());
            }
        }

        self.multi_hop_route_cursor = advance_route_cursor(start, scanned_routes, routes.len());

        let required_subscription_count = required_subscriptions.len();
        let optional_subscription_count = optional_subscriptions.len();
        let mut fresh: Vec<Pubkey> = required_subscriptions
            .into_iter()
            .take(MAX_MULTI_HOP_NEW_SUBSCRIPTIONS_PER_CYCLE)
            .collect();
        for key in optional_subscriptions {
            if fresh.len() >= MAX_MULTI_HOP_NEW_SUBSCRIPTIONS_PER_CYCLE {
                break;
            }
            if !fresh.contains(&key) {
                fresh.push(key);
            }
        }
        fresh.retain(|key| !self.tracked_keys.contains(key));
        fresh = self.admit_multi_hop_subscriptions(fresh, &active_route_keys, cycle);
        if !fresh.is_empty() {
            match self.feed.subscribe(&fresh) {
                Ok(()) => {
                    self.tracked_keys.extend(fresh.iter().copied());
                    for key in &fresh {
                        self.subscription_last_used_cycle.insert(*key, cycle);
                    }
                    if let Some(grpc_keys) = &self.grpc_tracked_keys {
                        if let Ok(mut guard) = grpc_keys.write() {
                            guard.extend(fresh.iter().copied());
                        }
                    }
                    debug!(
                        count = fresh.len(),
                        required_candidates = required_subscription_count,
                        optional_candidates = optional_subscription_count,
                        ready_routes = ready.len(),
                        scanned_routes,
                        route_cursor = self.multi_hop_route_cursor,
                        tracked_accounts = self.tracked_keys.len(),
                        ws_subscriptions = self.feed.account_subscription_count(),
                        ws_subscription_limit = self.feed.max_account_subscriptions(),
                        "multi-hop dependency subscriptions installed; awaiting WebSocket account notifications"
                    );
                }
                Err(err) => warn!(
                    error = %err,
                    requested = fresh.len(),
                    ready_routes = ready.len(),
                    "multi-hop dependency subscription batch rejected"
                ),
            }
        } else {
            debug!(
                required_candidates = required_subscription_count,
                optional_candidates = optional_subscription_count,
                ready_routes = ready.len(),
                scanned_routes,
                route_cursor = self.multi_hop_route_cursor,
                tracked_accounts = self.tracked_keys.len(),
                ws_subscriptions = self.feed.account_subscription_count(),
                ws_subscription_limit = self.feed.max_account_subscriptions(),
                "multi-hop dependency hydration scan complete"
            );
        }
        ready
    }

    /// Derives the wallet ATAs for one multi-hop route: the loan ATA plus one
    /// intermediate ATA per non-closing hop output mint, each under the
    /// mint's owning token program.
    fn build_multi_hop_accounts(
        &self,
        route: &MultiHopRoute,
        clock: ClockContext,
        wallet: &Pubkey,
    ) -> ArbResult<MultiHopFlashArbAccounts> {
        let view = self.engine.build_route_view(route, clock)?;
        let owner_of = |mint: &Pubkey| -> ArbResult<Pubkey> {
            view.get(mint)
                .map(|snapshot| snapshot.owner)
                .ok_or_else(|| ArbError::State(StateError::MissingSnapshot(mint.to_string())))
        };
        let loan_program = owner_of(&route.loan_mint)?;
        let mut intermediate_atas = Vec::with_capacity(route.hops.len().saturating_sub(1));
        for hop in &route.hops[..route.hops.len().saturating_sub(1)] {
            let program = owner_of(&hop.direction.output_mint)?;
            intermediate_atas.push(derive_ata(wallet, &hop.direction.output_mint, &program));
        }
        Ok(MultiHopFlashArbAccounts {
            user: *wallet,
            user_loan_ata: derive_ata(wallet, &route.loan_mint, &loan_program),
            intermediate_atas,
        })
    }

    /// Discovers and evaluates live multi-hop routes across all configured
    /// loop pools. Returns whether the stage produced a soft error. Routes of
    /// 2 hops are skipped: they duplicate the configured 2-pool loops.
    /// Routes of 3 to 6 hops are evaluated and may be submitted on this cycle.
    fn run_multi_hop_stage(
        &mut self,
        loops: &[ArbLoop],
        clock: ClockContext,
        wallet: &Pubkey,
        blockhash: &BlockhashContext,
        block_height: u64,
    ) -> ArbResult<bool> {
        let graph = match self.build_route_graph(loops, clock) {
            Ok(graph) => graph,
            Err(err) => {
                warn!(error = %err, "multi-hop graph build failed");
                return Ok(true);
            }
        };
        if graph.pool_count() < 3 {
            return Ok(false);
        }
        let mut starts: Vec<(Pubkey, Pubkey)> = if !self.flash_reserves.is_empty() {
            self.flash_reserves
                .iter()
                .map(|reserve| (reserve.key, reserve.mint))
                .collect()
        } else {
            loops
                .iter()
                .map(|loop_def| (loop_def.flash_reserve, loop_def.loan_mint))
                .collect()
        };
        starts.sort_unstable();
        starts.dedup();
        let reserve_start_count = starts.len();
        let mut routes: Vec<MultiHopRoute> = Vec::new();
        let mut seen_routes: std::collections::HashSet<RouteIdentity> =
            std::collections::HashSet::new();
        for (flash_reserve, loan_mint) in starts {
            for route in graph.discover_cycles(
                flash_reserve,
                loan_mint,
                MAX_ROUTE_HOPS,
                MAX_MULTI_HOP_ROUTES_PER_LOOP,
            ) {
                if route.hops.len() < 3 {
                    continue;
                }
                // Route identity is directional and ordered. The reserve is
                // part of identity because two Kamino reserves for the same
                // mint may have different fees or available liquidity.
                if seen_routes.insert(RouteIdentity::from_route(&route)) {
                    routes.push(route);
                    if routes.len() >= MAX_MULTI_HOP_CANDIDATES {
                        break;
                    }
                }
            }
            if routes.len() >= MAX_MULTI_HOP_CANDIDATES {
                break;
            }
        }
        if routes.is_empty() {
            debug!(
                graph_pools = graph.pool_count(),
                reserve_starts = reserve_start_count,
                "route graph contained no supported 3..=6 hop cycles"
            );
            return Ok(false);
        }

        debug!(
            inventory_pools = self.pool_universe.len(),
            graph_pools = graph.pool_count(),
            reserve_starts = reserve_start_count,
            candidate_routes = routes.len(),
            candidate_cap = MAX_MULTI_HOP_CANDIDATES,
            "route universe projected into multi-hop graph"
        );
        let ready_routes = self.hydrate_multi_hop_routes(&routes, clock);
        if ready_routes.is_empty() {
            return Ok(false);
        }

        let selection_result = self
            .engine
            .select_best_multi_hop_route(&ready_routes, clock);
        let selection_funnel = self.engine.funnel_snapshot();
        info!(
            ready_routes = ready_routes.len(),
            selection_routes_seen = selection_funnel.multi_hop_routes_seen,
            invalid_routes = selection_funnel.multi_hop_invalid_route,
            snapshot_rejects = selection_funnel.multi_hop_view_reject,
            valuation_rejects = selection_funnel.multi_hop_oracle_reject,
            priority_fee_rejects = selection_funnel.multi_hop_priority_fee_reject,
            priority_fee_preselection_bound_lamports =
                selection_funnel.multi_hop_priority_fee_preselection_bound_lamports,
            sizing_rejects = selection_funnel.multi_hop_sizing_reject,
            sizing_candidates_evaluated = selection_funnel.multi_hop_sizing_candidates_evaluated,
            sizing_candidates_infeasible = selection_funnel.multi_hop_sizing_candidates_infeasible,
            tip_convergence_passes = selection_funnel.multi_hop_tip_convergence_passes,
            profit_rejects = selection_funnel.multi_hop_profit_reject,
            selected = selection_funnel.multi_hop_selected,
            selection_elapsed_us = selection_funnel.multi_hop_selection_elapsed_us,
            min_net_profit_raw = self.risk.min_net_profit_raw,
            "multi-hop route selection funnel"
        );
        let selected = match selection_result {
            Ok(Some(route)) => route,
            Ok(None) => return Ok(false),
            Err(err) => return Err(err),
        };

        let mut route_keys: Vec<Pubkey> = vec![selected.flash_reserve, selected.loan_mint];
        for hop in &selected.hops {
            route_keys.push(hop.pool);
            route_keys.push(hop.direction.input_mint);
            route_keys.push(hop.direction.output_mint);
        }
        route_keys.sort_unstable();
        route_keys.dedup();

        let active_route_keys: std::collections::HashSet<Pubkey> =
            route_keys.iter().copied().collect();
        let cycle = self.multi_hop_cycle_count;
        let mut newly_tracked = Vec::new();
        for key in &route_keys {
            if self.feed.is_subscribed(key) {
                self.subscription_last_used_cycle.insert(*key, cycle);
                if !self.tracked_keys.contains(key) {
                    self.tracked_keys.push(*key);
                    newly_tracked.push(*key);
                }
            }
        }
        if !newly_tracked.is_empty() {
            if let Some(grpc_keys) = &self.grpc_tracked_keys {
                if let Ok(mut guard) = grpc_keys.write() {
                    guard.extend(newly_tracked);
                }
            }
        }

        let requested: Vec<Pubkey> = route_keys
            .iter()
            .filter(|key| !self.feed.is_subscribed(key))
            .copied()
            .collect();
        let fresh =
            self.admit_multi_hop_subscriptions(requested.clone(), &active_route_keys, cycle);
        if fresh.len() != requested.len() {
            warn!(
                requested = requested.len(),
                admitted = fresh.len(),
                "selected multi-hop route deferred because required account subscriptions are at capacity"
            );
            return Ok(false);
        }
        if !fresh.is_empty() {
            if let Err(err) = self.feed.subscribe(&fresh) {
                warn!(error = %err, "failed to subscribe to multi-hop accounts");
                return Ok(true);
            }
            self.tracked_keys.extend(fresh.iter().copied());
            for key in &fresh {
                self.subscription_last_used_cycle.insert(*key, cycle);
            }
            if let Some(grpc_keys) = &self.grpc_tracked_keys {
                if let Ok(mut guard) = grpc_keys.write() {
                    guard.extend(fresh.iter().copied());
                }
            }
            debug!(
                count = fresh.len(),
                "subscribed multi-hop accounts; waiting for WebSocket notifications before quoting"
            );
            return Ok(true);
        }

        let accounts = match self.build_multi_hop_accounts(&selected, clock, wallet) {
            Ok(accounts) => accounts,
            Err(err) => {
                if is_fatal_state_error(&err) {
                    self.kill_switch
                        .engage("state uncertainty or fork detected");
                    return Err(err);
                }
                warn!(error = %err, "multi-hop account derivation failed");
                return Ok(true);
            }
        };

        let started = Instant::now();
        let result =
            self.engine
                .run_once_multi_hop(&selected, clock, &accounts, blockhash, block_height);
        Metrics::observe(
            &self.metrics.evaluation_execution_latency,
            started.elapsed(),
        );
        match result {
            Ok(Some(report)) => {
                let dex_a = self.pool_dex_name(&report.loop_def.pool_a);
                let dex_b = self.pool_dex_name(&report.loop_def.pool_b);
                let hops_summary = selected
                    .hops
                    .iter()
                    .map(|h| {
                        let d = self.pool_dex_name(&h.pool);
                        let p = h.pool.to_string();
                        let short_p = if p.len() > 8 {
                            format!("{}..{}", &p[..4], &p[p.len() - 4..])
                        } else {
                            p
                        };
                        format!("{d}({short_p})")
                    })
                    .collect::<Vec<_>>()
                    .join(" → ");
                let (signature, bundle_id, units_consumed, failure_reason, outcome_str) =
                    outcome_execution_details(&report.outcome);
                if let Ok(mut tg) = self.telegram.lock() {
                    tg.record(crate::telegram::OpportunitySummary {
                        route_kind: format!("Multi-Hop ({} hops)", report.hop_count),
                        dex_a,
                        dex_b,
                        pool_a: report.loop_def.pool_a.to_string(),
                        pool_b: report.loop_def.pool_b.to_string(),
                        hops_summary: Some(hops_summary),
                        loan_mint: report.loop_def.loan_mint.to_string(),
                        other_mint: None,
                        loan_decimals: known_mint_decimals_fallback(&report.loop_def.loan_mint),
                        other_decimals: None,
                        pool_a_price: None,
                        pool_b_price: None,
                        price_unit: None,
                        spread_bps: None,
                        probe_amount_in: None,
                        probe_swap1_out: None,
                        probe_swap2_out: None,
                        borrow_amount: report.loan_amount,
                        flash_fee: 0,
                        swap1_output: 0,
                        swap1_fee: 0,
                        swap2_output: 0,
                        swap2_fee: 0,
                        gross_profit_raw: report.gross_profit_raw,
                        net_profit_raw: report.net_profit_raw,
                        min_required_profit_raw: self.risk.min_net_profit_raw,
                        network_fee_lamports: report
                            .cost_lamports
                            .saturating_sub(report.priority_fee_lamports)
                            .saturating_sub(report.tip_lamports),
                        priority_fee_lamports: report.priority_fee_lamports,
                        tip_lamports: report.tip_lamports,
                        expected_p_land_bps: Some(report.expected_p_land_bps),
                        measured_cu_limit: Some(report.measured_cu_limit),
                        units_consumed,
                        quote_slot: Some(clock.slot.0),
                        signature,
                        bundle_id,
                        stage: "MultiHop".to_string(),
                        decision: "executed".to_string(),
                        outcome: outcome_str,
                        failure_reason,
                    });
                }
                log_cycle_report(&report, &self.audit);
                Metrics::inc(&self.metrics.opportunities);
                Metrics::inc(&self.metrics.simulations_ok);
                Metrics::set(
                    &self.metrics.priority_fee_lamports,
                    report
                        .priority_fee_lamports
                        .saturating_add(report.tip_lamports),
                );
                Metrics::set_i64(
                    &self.metrics.net_profit_raw,
                    i64::try_from(report.net_profit_raw).unwrap_or(if report.net_profit_raw < 0 {
                        i64::MIN
                    } else {
                        i64::MAX
                    }),
                );
                Metrics::observe(
                    &self.metrics.compose_simulate_latency,
                    std::time::Duration::from_nanos(report.compose_simulate_elapsed_ns),
                );
                if matches!(
                    &report.outcome,
                    arb_executor::ExecutionOutcome::Submitted { .. }
                        | arb_executor::ExecutionOutcome::BundleSubmitted { .. }
                ) {
                    Metrics::observe(
                        &self.metrics.sign_send_latency,
                        std::time::Duration::from_nanos(report.sign_send_elapsed_ns),
                    );
                }
                self.queue_pending(&report)?;
                self.note_live_submit(&report.outcome);
            }
            Ok(None) => {
                let execution_funnel = self.engine.funnel_snapshot();
                if execution_funnel.multi_hop_post_measured_profit_reject > 0 {
                    warn!(
                        measured_profit_floor_rejects =
                            execution_funnel.multi_hop_post_measured_profit_reject,
                        "multi-hop route failed final measured-CU profitability admission"
                    );
                } else {
                    debug!("no profitable multi-hop route this cycle");
                }
            }
            Err(err) => return Err(err),
        }
        Ok(false)
    }

    /// Builds the transaction-level account set for one loop from the stored
    /// view: the wallet plus its associated token accounts for the loan and
    /// mid mints, each derived under the mint's owning token program.
    /// Runs ready loops one at a time and stops after the live-submit budget is spent.
    fn execute_loops_until_budget(
        &mut self,
        ready_loops: Vec<(ArbLoop, FlashArbAccounts)>,
        clock: ClockContext,
        blockhash: &BlockhashContext,
        block_height: u64,
    ) -> Vec<(ArbLoop, ArbResult<RunOnceResult>, Duration)> {
        let mut collected = Vec::with_capacity(ready_loops.len());
        for (loop_def, accounts) in ready_loops {
            if !self.live_submit_budget.allows_execution() {
                info!("live submit budget exhausted; remaining loops will not execute");
                break;
            }
            let started = Instant::now();
            let res = self
                .engine
                .run_once(&loop_def, clock, &accounts, blockhash, block_height);
            let outcome = match res.as_ref() {
                Ok(run) => run.report.as_ref().map(|report| report.outcome.clone()),
                Err(_) => None,
            };
            let exhausted = outcome.is_some_and(|outcome| self.note_live_submit(&outcome));
            collected.push((loop_def, res, started.elapsed()));
            if exhausted {
                break;
            }
        }
        collected
    }

    /// Counts a live signature and engages the kill switch when the budget is spent.
    /// Returns true only for the submission that exhausts a finite budget.
    fn note_live_submit(&mut self, outcome: &arb_executor::ExecutionOutcome) -> bool {
        let exhausted = self.live_submit_budget.observe(outcome);
        if exhausted {
            if let Some(signature) = crate::live_submit::live_submit_signature(outcome) {
                info!(
                    signature,
                    used = self.live_submit_budget.used(),
                    "live submit budget exhausted; kill switch engaged"
                );
            }
            self.kill_switch.engage("max live submits reached");
            self.budget_exhausted_at.get_or_insert_with(Instant::now);
        }
        exhausted
    }

    fn build_loop_accounts(
        &self,
        loop_def: &ArbLoop,
        clock: ClockContext,
        wallet: &Pubkey,
    ) -> ArbResult<FlashArbAccounts> {
        let view = self.engine.build_view(loop_def, clock)?;
        let pair_a = self.engine.dex.pool_mints(&loop_def.pool_a, &view)?;
        let mid_mint = pair_a.other(&loop_def.loan_mint).ok_or_else(|| {
            ArbError::Routing(format!(
                "pool {}: loan mint {} is not a pool side",
                loop_def.pool_a, loop_def.loan_mint
            ))
        })?;
        let loan_program = view
            .get(&loop_def.loan_mint)
            .map(|snapshot| snapshot.owner)
            .ok_or_else(|| {
                ArbError::State(StateError::MissingSnapshot(loop_def.loan_mint.to_string()))
            })?;
        let mid_program = view
            .get(&mid_mint)
            .map(|snapshot| snapshot.owner)
            .ok_or_else(|| ArbError::State(StateError::MissingSnapshot(mid_mint.to_string())))?;
        Ok(FlashArbAccounts {
            user: *wallet,
            user_loan_ata: derive_ata(wallet, &loop_def.loan_mint, &loan_program),
            user_mid_ata: derive_ata(wallet, &mid_mint, &mid_program),
        })
    }
}

#[cfg(test)]
mod route_universe_graph_tests {
    use super::*;

    #[test]
    fn every_selected_pool_is_registered_once_in_the_route_graph() {
        let mut inventory = Vec::new();
        for dex_index in 0..4 {
            for rank in 0..600u128 {
                inventory.push(InventoryPool {
                    key: Pubkey::new_unique(),
                    mint_x: Pubkey::new_unique(),
                    mint_y: Pubkey::new_unique(),
                    dex: format!("dex-{dex_index}"),
                    rank,
                });
            }
        }
        // Inventory files can contain duplicate pool rows; selection must
        // eliminate them before graph construction.
        inventory.push(inventory[0].clone());

        let selected = crate::universe::select_route_universe(inventory, 500);
        assert_eq!(selected.len(), 2_000);
        for dex_index in 0..4 {
            assert_eq!(
                selected
                    .iter()
                    .filter(|pool| pool.dex == format!("dex-{dex_index}"))
                    .count(),
                500
            );
        }

        let graph = route_graph_from_inventory(&selected);
        assert_eq!(
            graph.pool_count(),
            selected.len(),
            "every selected inventory pool must contribute exactly one graph pool"
        );
        for pool in &selected {
            assert!(
                graph.edges_from(&pool.mint_x).iter().any(|edge| {
                    edge.pool == pool.key
                        && edge.input_mint == pool.mint_x
                        && edge.output_mint == pool.mint_y
                }),
                "missing X-to-Y graph edge for {}",
                pool.key
            );
            assert!(
                graph.edges_from(&pool.mint_y).iter().any(|edge| {
                    edge.pool == pool.key
                        && edge.input_mint == pool.mint_y
                        && edge.output_mint == pool.mint_x
                }),
                "missing Y-to-X graph edge for {}",
                pool.key
            );
        }
    }

    #[test]
    fn hydration_cursor_advances_only_by_routes_actually_scanned() {
        let route_count = 2_048;
        let mut cursor = 0usize;
        let mut visited = vec![false; route_count];

        for _ in 0..(route_count / 32) {
            let start = cursor;
            let processed = 32; // Simulates the required-subscription budget stopping early.
            for offset in 0..processed {
                visited[(start + offset) % route_count] = true;
            }
            cursor = advance_route_cursor(start, processed, route_count);
        }

        assert!(visited.into_iter().all(|was_visited| was_visited));
        assert_eq!(cursor, 0);
        assert_eq!(advance_route_cursor(17, 0, route_count), 17);
        assert_eq!(advance_route_cursor(17, 32, route_count), 49);
        assert_eq!(advance_route_cursor(17, 128, 64), 17);
        assert_eq!(advance_route_cursor(17, 128, 0), 0);
    }

    #[test]
    fn expired_subscription_lease_candidates_are_lru_and_never_include_protected_or_active_keys() {
        let old_a = Pubkey::new_unique();
        let old_b = Pubkey::new_unique();
        let protected = Pubkey::new_unique();
        let active = Pubkey::new_unique();
        let recently_used = Pubkey::new_unique();
        let already_unsubscribed = Pubkey::new_unique();

        let protected_keys = [protected].into_iter().collect();
        let active_keys = [active].into_iter().collect();
        let subscribed_keys = [old_a, old_b, protected, active, recently_used]
            .into_iter()
            .collect();
        let last_used = [
            (old_a, 2),
            (old_b, 10),
            (protected, 1),
            (active, 3),
            (recently_used, 90),
            (already_unsubscribed, 1),
        ]
        .into_iter()
        .collect();

        let candidates = expired_multi_hop_subscription_candidates(
            &protected_keys,
            &active_keys,
            &subscribed_keys,
            &last_used,
            100,
            MULTI_HOP_SUBSCRIPTION_LEASE_CYCLES,
        );

        assert_eq!(candidates, vec![(2, old_a), (10, old_b)]);
    }
}
