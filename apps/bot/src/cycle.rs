//! One engine cycle: clock/account/blockhash fetch, key discovery, account
//! derivation, and one `run_once` per configured loop.

use arb_errors::{ArbError, ArbResult, ProviderError, StateError};
use arb_executor::metrics::Metrics;
use arb_executor::BlockhashSource;
use arb_ingestion::AccountUpdate;
use arb_provider::AccountFetcher;
use arb_strategy::ArbLoop;
use arb_tx::FlashArbAccounts;
use arb_types::ClockContext;
use solana_pubkey::Pubkey;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use crate::bot::Bot;
use crate::feed::{apply_fetch_round, apply_snapshots_round};
use crate::transports::derive_ata;
use crate::util::{is_fatal_state_error, is_incoherent_snapshot_error, log_cycle_report};

impl Bot {
    /// derivation, blockhash, and one `run_once` per configured loop.
    /// Returns whether any loop errored. Transport failures are soft (counted
    /// by the caller against the failure threshold); state uncertainty and
    /// fork regressions are fatal and propagate as `Err`.
    pub(crate) fn run_cycle(
        &mut self,
        blockhash_source: &dyn BlockhashSource,
        wallet: &Pubkey,
        refresh_accounts: bool,
    ) -> ArbResult<bool> {
        Metrics::inc(&self.metrics.cycles);
        if !self.feed.is_healthy() {
            self.store
                .mark_uncertain_external("WebSocket feed unhealthy before engine cycle");
            return Ok(true);
        }

        // Account state on this path comes from the WebSocket store. HTTP
        // account reads run only for the startup and post-reconnect rebuild
        // (`refresh_accounts`). The blockhash is still an RPC read because a
        // transaction cannot be sealed from account notifications alone.
        let (clock_result, clock_elapsed, blockhash_result) = std::thread::scope(|scope| {
            let clock_task = scope.spawn(|| {
                let started = Instant::now();
                let result = if refresh_accounts {
                    self.fetcher
                        .fetch_clock_and_accounts(&self.tracked_keys)
                        .map(|(clock, snapshots)| (clock, Some(snapshots)))
                } else {
                    self.clock_from_store().map(|clock| (clock, None))
                };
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

        let (clock, snapshots) = match clock_result {
            Ok(result) => result,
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

        if let Some(snapshots) = snapshots {
            self.discovery_cache.clear();
            let round_version = self.write_version_counter.fetch_add(1, Ordering::SeqCst) + 1;
            let missing = match apply_snapshots_round(
                snapshots,
                &self.store,
                &self.tracked_keys,
                round_version,
            ) {
                Ok(missing) => missing,
                Err(err) => return self.classify_cycle_error(err),
            };
            if !missing.is_empty() {
                debug!(count = missing.len(), "tracked accounts not present yet");
            }
        }

        if let Ok(mut tg) = self.telegram.lock() {
            tg.maybe_flush();
        }

        let mut cycle_had_error = false;
        let loops = self.loops.clone();
        let mut ready_loops: Vec<(ArbLoop, FlashArbAccounts)> = Vec::with_capacity(loops.len());
        self.relieve_feed_pressure();
        for loop_def in &loops {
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
                    if self.refresh_loop_keys(&bootstrap_keys).is_ok() {
                        self.store.bundle(
                            &bootstrap_keys,
                            clock,
                            self.risk.max_slot_skew,
                            self.risk.max_staleness_slots,
                        )
                    } else {
                        Err(err)
                    }
                }
                result => result,
            };
            let bootstrap = match bootstrap {
                Ok(bootstrap) => bootstrap,
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        warn!(error = %err, "state gap during discovery; continuing");
                        self.store.begin_rebuild();
                        cycle_had_error = true;
                        continue;
                    }
                    warn!(error = %err, "loop bootstrap incomplete");
                    cycle_had_error = true;
                    continue;
                }
            };

            let cache_key = (loop_def.flash_reserve, loop_def.pool_a, loop_def.pool_b);
            let discovered_keys_all: Vec<Pubkey> =
                if let Some(cached) = self.discovery_cache.get(&cache_key) {
                    cached.clone()
                } else {
                    let discovery_started = Instant::now();
                    let discovery_result = self.engine.discover_keys(loop_def, &bootstrap);
                    Metrics::observe(&self.metrics.discovery_latency, discovery_started.elapsed());
                    let discovered = match discovery_result {
                        Ok(discovered) => discovered,
                        Err(err) => {
                            if is_fatal_state_error(&err) {
                                warn!(error = %err, "state gap during key discovery; continuing");
                                self.store.begin_rebuild();
                                cycle_had_error = true;
                                continue;
                            }
                            warn!(error = %err, "loop key discovery failed");
                            cycle_had_error = true;
                            continue;
                        }
                    };
                    let mut all_keys = discovered.required;
                    all_keys.extend(discovered.optional);
                    self.discovery_cache.insert(cache_key, all_keys.clone());
                    all_keys
                };
            let fresh: Vec<Pubkey> = discovered_keys_all
                .iter()
                .filter(|key| !self.tracked_keys.contains(key))
                .copied()
                .collect();
            if !fresh.is_empty() {
                let fresh_version = self.write_version_counter.fetch_add(1, Ordering::SeqCst) + 1;
                let fetch_started = Instant::now();
                let fetch_result =
                    apply_fetch_round(&self.fetcher, &self.store, &fresh, fresh_version);
                Metrics::observe(&self.metrics.account_fetch_latency, fetch_started.elapsed());
                match fetch_result {
                    Ok(fresh_missing) => {
                        if !fresh_missing.is_empty() {
                            debug!(
                                count = fresh_missing.len(),
                                "discovered accounts not present yet"
                            );
                        }
                    }
                    Err(err) => {
                        if is_fatal_state_error(&err) {
                            warn!(error = %err, "state gap during account fetch; continuing");
                            self.store.begin_rebuild();
                            cycle_had_error = true;
                            continue;
                        }
                        warn!(error = %err, "fresh-key fetch failed");
                        cycle_had_error = true;
                        continue;
                    }
                }
                if let Err(err) = self.feed.subscribe(&fresh) {
                    warn!(error = %err, "failed to subscribe to newly discovered accounts");
                    cycle_had_error = true;
                    continue;
                }
                for key in fresh {
                    self.tracked_keys.push(key);
                }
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
                    let mut refresh: Vec<Pubkey> = bootstrap_keys.to_vec();
                    refresh.extend(discovered_keys_all.iter().copied());
                    if self.refresh_loop_keys(&refresh).is_ok() {
                        self.build_loop_accounts(loop_def, clock, wallet)
                    } else {
                        Err(err)
                    }
                }
                Err(err) => Err(err),
            };
            match accounts {
                Ok(accounts) => ready_loops.push((loop_def.clone(), accounts)),
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        warn!(error = %err, "state gap during account derivation; continuing");
                        self.store.begin_rebuild();
                        cycle_had_error = true;
                        continue;
                    }
                    warn!(error = %err, "loop account derivation failed");
                    cycle_had_error = true;
                }
            }
        }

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
        let eval_results: Vec<(
            ArbLoop,
            ArbResult<Option<arb_executor::engine::CycleReport>>,
            Duration,
        )> = if self.eval_parallelism > 1 && ready_loops.len() > 1 {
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
            let evaluation_result = match evaluation_result {
                Err(err) if is_incoherent_snapshot_error(&err) => {
                    Metrics::inc(&self.metrics.incoherent_refreshes_total);
                    let mut refresh = vec![
                        loop_def.flash_reserve,
                        loop_def.loan_mint,
                        loop_def.pool_a,
                        loop_def.pool_b,
                    ];
                    let cache_key = (loop_def.flash_reserve, loop_def.pool_a, loop_def.pool_b);
                    if let Some(cached) = self.discovery_cache.get(&cache_key) {
                        refresh.extend(cached.iter().copied());
                    }
                    if self.refresh_loop_keys(&refresh).is_ok() {
                        if let Ok(accounts) = self.build_loop_accounts(&loop_def, clock, wallet) {
                            let retry_started = Instant::now();
                            let retried = self.engine.run_once(
                                &loop_def,
                                clock,
                                &accounts,
                                &blockhash,
                                block_height,
                            );
                            Metrics::observe(
                                &self.metrics.evaluation_execution_latency,
                                retry_started.elapsed(),
                            );
                            retried
                        } else {
                            Err(err)
                        }
                    } else {
                        Err(err)
                    }
                }
                other => other,
            };
            match evaluation_result {
                Ok(Some(report)) => {
                    if let Ok(mut tg) = self.telegram.lock() {
                        tg.record(crate::telegram::OpportunitySummary {
                            dex_a: "DEX-A".to_string(),
                            dex_b: "DEX-B".to_string(),
                            pool_a: loop_def.pool_a.to_string(),
                            pool_b: loop_def.pool_b.to_string(),
                            loan_mint: loop_def.loan_mint.to_string(),
                            borrow_amount: report.loan_amount,
                            net_profit_raw: report.net_profit_raw,
                            outcome: format!("{:?}", report.outcome),
                            failure_reason: None,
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
                Ok(None) => {
                    debug!(
                        pool_a = %loop_def.pool_a,
                        pool_b = %loop_def.pool_b,
                        "no profitable size this cycle"
                    );
                }
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        warn!(error = %err, "state gap during evaluation; continuing");
                        self.store.begin_rebuild();
                        cycle_had_error = true;
                        continue;
                    }
                    match &err {
                        ArbError::Risk(_) => Metrics::inc(&self.metrics.risk_rejections),
                        ArbError::Simulation(_) => Metrics::inc(&self.metrics.simulations_failed),
                        _ => Metrics::inc(&self.metrics.plans_rejected),
                    }
                    if let Ok(mut tg) = self.telegram.lock() {
                        tg.record(crate::telegram::OpportunitySummary {
                            dex_a: "DEX-A".to_string(),
                            dex_b: "DEX-B".to_string(),
                            pool_a: loop_def.pool_a.to_string(),
                            pool_b: loop_def.pool_b.to_string(),
                            loan_mint: loop_def.loan_mint.to_string(),
                            borrow_amount: 0,
                            net_profit_raw: 0,
                            outcome: "Rejected".to_string(),
                            failure_reason: Some(err.to_string()),
                        });
                    }
                    warn!(error = %err, "loop cycle rejected");
                    cycle_had_error = true;
                }
            }
        }

        let (marginal_pass, exact_priced, above_min_profit) = self.engine.discovery_funnel();
        info!(
            loops = self.loops.len(),
            ready = ready_count,
            marginal_pass,
            exact_priced,
            above_min_profit,
            min_net_profit_raw = self.risk.min_net_profit_raw,
            "discovery funnel"
        );

        if let Ok(mut tg) = self.telegram.lock() {
            tg.maybe_flush();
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

        if let Ok(mut tg) = self.telegram.lock() {
            tg.maybe_flush();
        }

        Ok(cycle_had_error)
    }

    /// Discard queued feed events while a cycle is inside HTTP discovery.
    /// Applying them here races the HTTP snapshot and can mark a fork. Leaving
    /// them queued overflows the feed before the marginal filter runs.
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
            .filter(|key| !returned.contains(key))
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

    /// Builds the transaction-level account set for one loop from the stored
    /// view: the wallet plus its associated token accounts for the loan and
    /// mid mints, each derived under the mint's owning token program.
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
