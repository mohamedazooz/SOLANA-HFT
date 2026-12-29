use super::{
    bounded_discovery_rounds, hop_quote_report, mix64, CycleReport, Engine,
    MAX_DYNAMIC_TIP_SIZING_PASSES, MULTI_HOP_PRESELECT_CANDIDATES,
};
use crate::loop_eval::landing_ev_score_parts;
use crate::tip_floor::clamp_tip_to_floor;
use crate::BlockhashContext;
use crate::ExecutionOutcome;
use arb_config::ComputeUnitLimitMode;
use arb_config::MIN_LOAN_AMOUNT;
use arb_errors::ArbError;
use arb_errors::ArbResult;
use arb_errors::SimulationError;
use arb_protocol_interface::DiscoveredKeys;
use arb_strategy::evaluation::dynamic_tip_lamports;
use arb_strategy::graph::converge_multi_hop_tip_with_sizing_scored_and_impact_limit;
use arb_strategy::graph::MultiHopRoute;
use arb_strategy::graph::MAX_ROUTE_HOPS;
use arb_strategy::risk::RiskGate;
use arb_strategy::risk::RiskLimits;
use arb_strategy::tx_limits::TxExecutionLimits;
use arb_strategy::ExternalCosts;
use arb_tx::compose_multi_hop_flash_arb;
use arb_tx::seal_message_v1;
use arb_tx::ComposeOptions;
use arb_tx::MultiHopFlashArbAccounts;
use arb_tx::TipTransfer;
use arb_tx::TxConstraints;
use arb_tx::V1Budget;
use arb_tx::MAX_COMPUTE_UNIT_LIMIT;
use arb_tx::MIN_BUNDLE_TIP_LAMPORTS;
use arb_tx::TX_V1_MAX_ADDRESSES;
use arb_tx::TX_V1_MAX_SIZE;
use arb_types::ClockContext;
use arb_types::SnapshotView;
use std::time::Instant;

impl Engine {
    /// Discover the full working set (required + optional accounts) for one
    /// multi-hop route from a bootstrapped view.
    pub fn discover_route_keys(
        &self,
        route: &MultiHopRoute,
        bootstrap: &SnapshotView,
    ) -> ArbResult<DiscoveredKeys> {
        let mut merged = DiscoveredKeys {
            required: self
                .flash
                .required_accounts(&route.flash_reserve, bootstrap)?,
            optional: Vec::new(),
        };
        for hop in &route.hops {
            let discovered =
                self.dex
                    .discover_account_keys(&hop.pool, bootstrap, hop.direction.swap_for_y)?;
            merged.required.extend(discovered.required);
            merged.optional.extend(discovered.optional);
        }
        merged.required.sort_unstable();
        merged.required.dedup();
        merged.optional.sort_unstable();
        merged.optional.dedup();
        Ok(merged)
    }

    /// Build a coherent view covering every account of one multi-hop route,
    /// converging discovery to a fixpoint exactly like [`Engine::build_view`].
    pub fn build_route_view(
        &self,
        route: &MultiHopRoute,
        clock: ClockContext,
    ) -> ArbResult<SnapshotView> {
        let mut bootstrap_keys = vec![route.flash_reserve, route.loan_mint];
        for hop in &route.hops {
            bootstrap_keys.push(hop.pool);
            bootstrap_keys.push(hop.direction.input_mint);
            bootstrap_keys.push(hop.direction.output_mint);
        }
        bootstrap_keys.sort_unstable();
        bootstrap_keys.dedup();
        let bootstrap = self.bundle_keys(&bootstrap_keys, &[], clock)?;

        let mut keys = self.discover_route_keys(route, &bootstrap)?;
        let mut view = self.bundle_with_optionals(&keys, &bootstrap, clock)?;

        let max_rounds = bounded_discovery_rounds(self.strategy.max_discovery_rounds);
        for _ in 0..max_rounds {
            let next_keys = self.discover_route_keys(route, &view)?;
            if next_keys == keys {
                return Ok(view);
            }
            keys = next_keys;
            view = self.bundle_with_optionals(&keys, &bootstrap, clock)?;
        }

        Err(ArbError::Protocol(format!(
            "account discovery did not converge within {max_rounds} rounds for a multi-hop \
             route of {} hops; refusing to build a view from partial pool state",
            route.hops.len()
        )))
    }

    /// Rank ready multi-hop routes using a bounded exact-quote principal
    /// search per route, including candidate-specific dynamic tips and the
    /// landing-EV score. The preselection budget is deliberately smaller than
    /// the full execution budget. The winning route is re-sized from the same
    /// coherent snapshot before transaction simulation and final risk gates.
    pub fn select_best_multi_hop_route(
        &self,
        routes: &[MultiHopRoute],
        clock: ClockContext,
    ) -> ArbResult<Option<MultiHopRoute>> {
        let selection_started = Instant::now();
        self.funnel.multi_hop_routes_seen.fetch_add(
            u64::try_from(routes.len()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );

        let mut best: Option<((i128, i128), &MultiHopRoute)> = None;
        // Measured-CU sizing happens after route selection. Until that CU limit is
        // measured, price selection with the maximum configured v1 fee at the
        // protocol CU ceiling. This avoids treating priority fees as free while
        // remaining conservative without adding one fee RPC request per route.
        let priority_fee_preselection_bound_lamports =
            if self.risk.compute_unit_limit_mode == ComputeUnitLimitMode::Measured {
                // Route-independent preselection bound: global-pool estimate.
                self.priority_fee_for_compute_unit_limit(MAX_COMPUTE_UNIT_LIMIT, &[], 0)?
            } else {
                0
            };
        self.funnel
            .multi_hop_priority_fee_preselection_bound_lamports
            .store(
                priority_fee_preselection_bound_lamports,
                std::sync::atomic::Ordering::Relaxed,
            );
        let min_loan_amount = self.strategy.min_loan_amount.max(MIN_LOAN_AMOUNT);
        if min_loan_amount > self.risk.max_notional_raw {
            self.funnel.multi_hop_sizing_reject.fetch_add(
                u64::try_from(routes.len()).unwrap_or(u64::MAX),
                std::sync::atomic::Ordering::Relaxed,
            );
            self.funnel.multi_hop_selection_elapsed_us.store(
                u64::try_from(selection_started.elapsed().as_micros()).unwrap_or(u64::MAX),
                std::sync::atomic::Ordering::Relaxed,
            );
            return Ok(None);
        }

        for route in routes {
            if route.hops.len() < 2 || route.hops.len() > MAX_ROUTE_HOPS {
                self.funnel
                    .multi_hop_invalid_route
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                continue;
            }
            let view = match self.build_route_view(route, clock) {
                Ok(view) => view,
                Err(_) => {
                    self.funnel
                        .multi_hop_view_reject
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    continue;
                }
            };
            // Use the same freshness-validated reserve oracle and priority-fee
            // source as the execution path; normalized notional caps require it.
            let now_ms = arb_types::now_unix_ns().0 / 1_000_000;
            let oracle_result = self.resolve_oracle_quote(
                &route.loan_mint,
                &route.flash_reserve,
                clock.slot.0,
                now_ms,
                view.clock.unix_timestamp,
            );
            let raw_per_lamport = match &oracle_result {
                Ok(resolved) => resolved.raw_per_lamport,
                Err(err) => {
                    tracing::debug!(
                        loan_mint = %route.loan_mint,
                        flash_reserve = %route.flash_reserve,
                        hops = route.hops.len(),
                        slot = clock.slot.0,
                        error = %err,
                        "multi-hop route rejected during oracle valuation"
                    );
                    None
                }
            };
            let Some(raw_per_lamport) = raw_per_lamport else {
                if oracle_result.is_ok() {
                    tracing::debug!(
                        loan_mint = %route.loan_mint,
                        flash_reserve = %route.flash_reserve,
                        hops = route.hops.len(),
                        slot = clock.slot.0,
                        "multi-hop route rejected during oracle valuation: no raw-per-lamport quote resolved"
                    );
                }
                self.funnel
                    .multi_hop_oracle_reject
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                continue;
            };
            let bounds = match self.resolve_sizing_bounds(
                &route.flash_reserve,
                &view,
                min_loan_amount,
                Some(raw_per_lamport),
            ) {
                Ok(bounds) => bounds,
                Err(err) => {
                    let classified = arb_errors::classify_rejection_text(&err.to_string());
                    tracing::debug!(
                        loan_mint = %route.loan_mint,
                        flash_reserve = %route.flash_reserve,
                        hops = route.hops.len(),
                        stage = classified.stage.as_str(),
                        code = classified.code,
                        error = %err,
                        "multi-hop route rejected during sizing-bounds resolution"
                    );
                    self.funnel
                        .multi_hop_sizing_reject
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    continue;
                }
            };
            let min_required_profit_raw = match arb_strategy::effective_min_net_profit_raw(
                self.risk.min_net_profit_raw,
                self.risk.min_net_profit_lamports,
                &route.loan_mint,
                Some(raw_per_lamport),
            ) {
                Ok(value) => value,
                Err(err) => {
                    let classified = arb_errors::classify_rejection_text(&err.to_string());
                    tracing::debug!(
                        loan_mint = %route.loan_mint,
                        flash_reserve = %route.flash_reserve,
                        hops = route.hops.len(),
                        stage = classified.stage.as_str(),
                        code = classified.code,
                        error = %err,
                        "multi-hop route rejected during min-profit conversion"
                    );
                    self.funnel
                        .multi_hop_oracle_reject
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    continue;
                }
            };

            let mut unique_pools = Vec::with_capacity(route.hops.len());
            for hop in &route.hops {
                if !unique_pools.contains(&hop.pool) {
                    unique_pools.push(hop.pool);
                }
            }
            let priority_fee_lamports =
                if self.risk.compute_unit_limit_mode == ComputeUnitLimitMode::Measured {
                    priority_fee_preselection_bound_lamports
                } else {
                    match self.resolve_priority_fee_lamports(&unique_pools, 0) {
                        Ok(fee) => fee,
                        Err(err) => {
                            let classified = arb_errors::classify_rejection_text(&err.to_string());
                            tracing::debug!(
                                loan_mint = %route.loan_mint,
                                flash_reserve = %route.flash_reserve,
                                hops = route.hops.len(),
                                stage = classified.stage.as_str(),
                                code = classified.code,
                                error = %err,
                                "multi-hop route rejected during priority-fee resolution"
                            );
                            self.funnel
                                .multi_hop_priority_fee_reject
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            continue;
                        }
                    }
                };

            let mut costs = ExternalCosts {
                network_fee_lamports: self.lamports_per_signature,
                priority_fee_lamports,
                tip_lamports: 0,
                raw_per_lamport: Some(raw_per_lamport),
            };
            let tip_cap = self.risk.max_tip_lamports;
            let tip_profit_bps = self.strategy.jito_tip_profit_bps.unwrap_or(0);
            let compute_tip = |gross_profit_raw: i128| -> ArbResult<u64> {
                let mut tip = dynamic_tip_lamports(
                    gross_profit_raw,
                    tip_profit_bps,
                    Some(raw_per_lamport),
                    tip_cap,
                )?;
                if tip > 0 {
                    if MIN_BUNDLE_TIP_LAMPORTS > tip_cap {
                        tip = 0;
                    } else {
                        tip = tip.max(MIN_BUNDLE_TIP_LAMPORTS);
                    }
                }
                Ok(tip)
            };

            let convergence = match converge_multi_hop_tip_with_sizing_scored_and_impact_limit(
                route,
                self.flash.as_ref(),
                self.dex.as_ref(),
                &view,
                bounds,
                MULTI_HOP_PRESELECT_CANDIDATES,
                &mut costs,
                compute_tip,
                MAX_DYNAMIC_TIP_SIZING_PASSES,
                Some(self.risk.max_price_impact_bps),
                |candidate, modeled_tip_lamports| {
                    landing_ev_score_parts(
                        candidate.gross_profit_raw,
                        candidate.net_profit_raw,
                        &route.loan_mint,
                        priority_fee_lamports,
                        tip_profit_bps,
                        Some(raw_per_lamport),
                        tip_cap,
                        self.strategy.landing_prior_bps,
                        self.landing_tracker.as_deref(),
                        modeled_tip_lamports,
                    )
                },
            ) {
                Ok(convergence) => convergence,
                Err(err) => {
                    let classified = arb_errors::classify_rejection_text(&err.to_string());
                    tracing::debug!(
                        loan_mint = %route.loan_mint,
                        flash_reserve = %route.flash_reserve,
                        hops = route.hops.len(),
                        stage = classified.stage.as_str(),
                        code = classified.code,
                        error = %err,
                        "multi-hop route rejected during tip-convergence sizing"
                    );
                    self.funnel
                        .multi_hop_sizing_reject
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    continue;
                }
            };

            self.funnel.multi_hop_sizing_candidates_evaluated.fetch_add(
                u64::try_from(convergence.candidates_evaluated).unwrap_or(u64::MAX),
                std::sync::atomic::Ordering::Relaxed,
            );
            self.funnel
                .multi_hop_sizing_candidates_infeasible
                .fetch_add(
                    u64::try_from(convergence.candidates_infeasible).unwrap_or(u64::MAX),
                    std::sync::atomic::Ordering::Relaxed,
                );
            self.funnel.multi_hop_tip_convergence_passes.fetch_add(
                u64::try_from(convergence.passes).unwrap_or(u64::MAX),
                std::sync::atomic::Ordering::Relaxed,
            );
            let plan = convergence.plan;
            let landing_tracker = self.landing_tracker.as_deref();
            let score = landing_ev_score_parts(
                plan.gross_profit_raw,
                plan.net_profit_raw,
                &route.loan_mint,
                priority_fee_lamports,
                tip_profit_bps,
                Some(raw_per_lamport),
                tip_cap,
                self.strategy.landing_prior_bps,
                landing_tracker,
                convergence.tip_lamports,
            );

            // Route selection is only a ranking stage. The full execution
            // sizing pass and independent RiskGate remain authoritative.
            if plan.net_profit_raw > 0 && score.1 > 0 && score.1 >= min_required_profit_raw {
                if best.as_ref().is_none_or(|(current, _)| score > *current) {
                    best = Some((score, route));
                }
            } else {
                self.funnel
                    .multi_hop_profit_reject
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }

        let selected = best.map(|(_, route)| route.clone());
        if selected.is_some() {
            self.funnel
                .multi_hop_selected
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.funnel.multi_hop_selection_elapsed_us.store(
            u64::try_from(selection_started.elapsed().as_micros()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
        Ok(selected)
    }

    /// Run one full cycle for a multi-hop route: coherent route view ->
    /// bounded exact-quote sizing -> dynamic tip repricing -> per-hop min-out floors ->
    /// exposure and multi-hop risk admission -> composition -> V1 sealing ->
    /// execution through the 2-pool shim. Returns `Ok(None)` when no
    /// profitable size exists.
    pub fn run_once_multi_hop(
        &self,
        route: &MultiHopRoute,
        clock: ClockContext,
        accounts: &MultiHopFlashArbAccounts,
        blockhash: &BlockhashContext,
        block_height: u64,
    ) -> ArbResult<Option<CycleReport>> {
        if self.executor.kill_switch.is_engaged() {
            return Err(ArbError::Risk(arb_errors::RiskRejection::KillSwitch(
                "kill switch engaged before cycle".into(),
            )));
        }
        if route.hops.len() < 2 || route.hops.len() > MAX_ROUTE_HOPS {
            return Err(ArbError::Routing(format!(
                "live multi-hop route requires 2..={MAX_ROUTE_HOPS} hops, got {}",
                route.hops.len()
            )));
        }

        let view = self.build_route_view(route, clock)?;
        let now_ms = arb_types::now_unix_ns().0 / 1_000_000;
        let resolved = self.resolve_oracle_quote(
            &route.loan_mint,
            &route.flash_reserve,
            clock.slot.0,
            now_ms,
            view.clock.unix_timestamp,
        )?;
        let oracle_quote = resolved.quote;
        let raw_per_lamport = resolved.raw_per_lamport;
        let min_required_profit_raw = arb_strategy::effective_min_net_profit_raw(
            self.risk.min_net_profit_raw,
            self.risk.min_net_profit_lamports,
            &route.loan_mint,
            raw_per_lamport,
        )?;
        let mut effective_risk = self.risk.clone();
        effective_risk.min_net_profit_raw = min_required_profit_raw;

        let constraints = TxConstraints {
            max_priority_fee_lamports: self.risk.max_priority_fee_lamports,
            max_tip_lamports: self.risk.max_tip_lamports,
            max_message_size: self.risk.max_message_size.min(TX_V1_MAX_SIZE),
        };
        if self.lamports_per_signature == 0
            || self.lamports_per_signature > self.max_lamports_per_signature
        {
            return Err(ArbError::Risk(arb_errors::RiskRejection::UnknownFeeInput(
                format!(
                    "lamports_per_signature {} outside 1..={}",
                    self.lamports_per_signature, self.max_lamports_per_signature
                ),
            )));
        }

        let mut unique_pools = Vec::with_capacity(route.hops.len());
        for hop in &route.hops {
            if !unique_pools.contains(&hop.pool) {
                unique_pools.push(hop.pool);
            }
        }
        let (quoted_priority_fee_lamports, priority_fee_source, priority_fallback_flags) = self
            .resolve_priority_fee_quote_detailed(
                &unique_pools,
                self.risk.compute_unit_limit,
                clock.slot.0,
            )?;
        // V1 fee is CU-independent: the quoted fee is final in both modes
        // (no provisional zero during measured-mode sizing).
        let mut priority_fee_lamports = quoted_priority_fee_lamports;
        let mut costs = ExternalCosts {
            network_fee_lamports: self.lamports_per_signature,
            priority_fee_lamports,
            tip_lamports: 0,
            raw_per_lamport,
        };

        let sizing_started = std::time::Instant::now();
        let bounds = self.resolve_sizing_bounds(
            &route.flash_reserve,
            &view,
            self.strategy.min_loan_amount.max(MIN_LOAN_AMOUNT),
            raw_per_lamport,
        )?;
        let tip_cap = self.risk.max_tip_lamports;
        let tip_bps = self.strategy.jito_tip_profit_bps.unwrap_or(0);
        let tip_floor = self.resolve_fresh_tip_floor_lamports(now_ms);
        let compute_tip = |gross_profit_raw: i128| -> ArbResult<u64> {
            let tip = dynamic_tip_lamports(
                gross_profit_raw,
                self.strategy.jito_tip_profit_bps.unwrap_or(0),
                raw_per_lamport,
                tip_cap,
            )?;
            Ok(clamp_tip_to_floor(tip, tip_floor, tip_cap))
        };
        let convergence = converge_multi_hop_tip_with_sizing_scored_and_impact_limit(
            route,
            self.flash.as_ref(),
            self.dex.as_ref(),
            &view,
            bounds,
            self.strategy.optimizer_candidates,
            &mut costs,
            compute_tip,
            MAX_DYNAMIC_TIP_SIZING_PASSES,
            Some(self.risk.max_price_impact_bps),
            |candidate, modeled_tip_lamports| {
                landing_ev_score_parts(
                    candidate.gross_profit_raw,
                    candidate.net_profit_raw,
                    &route.loan_mint,
                    priority_fee_lamports,
                    tip_bps,
                    raw_per_lamport,
                    tip_cap,
                    self.strategy.landing_prior_bps,
                    self.landing_tracker.as_deref(),
                    modeled_tip_lamports,
                )
            },
        )?;
        let mut plan = convergence.plan;
        let tip_lamports = convergence.tip_lamports;
        let optimization_elapsed_ns =
            u64::try_from(sizing_started.elapsed().as_nanos()).unwrap_or(u64::MAX);

        let limits = TxExecutionLimits::from(&effective_risk);

        // Immutable fee snapshot for this route evaluation, built from the
        // converged priority/tip. Gated-tip and measured-CU reprices below
        // construct new snapshots (never mutate) and re-verify the route.
        let mut fee_snapshot = arb_strategy::FeeSnapshot::v1(arb_strategy::V1FeeSnapshotParams {
            lamports_per_signature: self.lamports_per_signature,
            billed_signature_count: 1,
            priority_fee_lamports,
            jito_tip_lamports: tip_lamports,
            // Tip transfers here are either Jito bundle tips (dispatcher
            // present) or send-transaction validator tips; the source
            // label distinguishes them. Zero tip is always authorized.
            bundle_enabled: true,
            compute_unit_limit: Some(self.risk.compute_unit_limit),
            priority_fee_source,
            jito_tip_source: if tip_lamports > 0 {
                "multi-hop-dynamic-tip-convergence".to_string()
            } else {
                "none".to_string()
            },
            observation_timestamp_ms: now_ms,
            fallback_flags: priority_fallback_flags,
            base_fee_defaulted: self.lamports_per_signature
                == arb_tx::BASE_FEE_LAMPORTS_PER_SIGNATURE,
        })?;

        for pool in &unique_pools {
            if let Some(exposure) = &self.pool_exposure {
                exposure.check(pool, plan.loan_amount, self.risk.max_pool_exposure_raw)?;
            }
        }
        RiskGate::new(&effective_risk, &self.executor.kill_switch).admit_multi_hop(
            &plan,
            &view,
            clock.slot.0,
        )?;
        if let Some(ledger) = &self.risk_ledger {
            ledger.check(now_ms, RiskLimits::from(&self.risk))?;
        }

        let gated_tip_lamports = self.gate_jito_tip(
            tip_lamports,
            plan.gross_profit_raw,
            raw_per_lamport,
            limits.compute_unit_limit,
            now_ms,
        )?;
        // `gate_jito_tip` may raise the tip to the market floor after
        // convergence sizing; always reprice net profit, re-run risk
        // admission, and recompute min outputs before composing.
        if gated_tip_lamports != tip_lamports {
            fee_snapshot = fee_snapshot.with_jito_tip(gated_tip_lamports, "jito-tip-floor-gated");
            let gated_costs = fee_snapshot.to_external_costs(raw_per_lamport);
            plan.reprice_external_costs(&gated_costs)?;
            if plan.net_profit_raw <= 0 || plan.net_profit_raw < min_required_profit_raw {
                self.funnel
                    .multi_hop_post_measured_profit_reject
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!(
                    route_hops = route.hops.len(),
                    loan_amount = plan.loan_amount,
                    gross_profit_raw = plan.gross_profit_raw,
                    net_profit_after_gated_tip_raw = plan.net_profit_raw,
                    priority_fee_lamports,
                    previous_tip_lamports = tip_lamports,
                    gated_tip_lamports,
                    min_net_profit_raw = min_required_profit_raw,
                    "multi-hop route rejected after gated Jito tip repricing; no transaction submitted"
                );
                return Ok(None);
            }
            RiskGate::new(&effective_risk, &self.executor.kill_switch).admit_multi_hop(
                &plan,
                &view,
                clock.slot.0,
            )?;
        }
        let tip_lamports = gated_tip_lamports;

        // The final auction gate may replace the sizing-time tip with a
        // fresher market-floor quote. Reprice before composing the transaction
        // so the admission decision and on-chain closing min-out use the exact
        // tip that will actually be transferred.
        costs.tip_lamports = tip_lamports;
        plan.reprice_external_costs(&costs)?;
        RiskGate::new(&effective_risk, &self.executor.kill_switch).admit_multi_hop(
            &plan,
            &view,
            clock.slot.0,
        )?;
        let mut min_amounts_out = limits.multi_hop_min_outputs(&plan)?;

        let tip = if tip_lamports > 0 {
            if self.tip_accounts.is_empty() {
                return Err(ArbError::Risk(
                    arb_errors::RiskRejection::TransactionConstraints(
                        "dynamic tip configured but no jito tip accounts are set".into(),
                    ),
                ));
            }
            let len = u64::try_from(self.tip_accounts.len()).unwrap_or(1);
            let index =
                usize::try_from(mix64(clock.slot.0 ^ arb_types::now_unix_ns().0) % len.max(1))
                    .unwrap_or(0);
            let tip_account = self.tip_accounts[index];
            Some(TipTransfer {
                tip_account,
                lamports: tip_lamports,
            })
        } else {
            None
        };

        let compose_sim_started = std::time::Instant::now();
        let mut composed = compose_multi_hop_flash_arb(
            self.flash.as_ref(),
            self.dex.as_ref(),
            &view,
            &plan,
            accounts,
            &constraints,
            priority_fee_lamports,
            tip,
            &min_amounts_out,
            ComposeOptions {
                lamports_per_signature: self.lamports_per_signature,
                max_lamports_per_signature: self.max_lamports_per_signature,
                dont_front_account: self.dont_front_account,
            },
        )?;
        arb_tx::validate_fee_snapshot(
            &fee_snapshot,
            &composed,
            &accounts.user,
            self.lamports_per_signature,
            self.max_lamports_per_signature,
        )?;
        if plan.total_required_accounts > TX_V1_MAX_ADDRESSES {
            return Err(ArbError::Transaction(
                arb_errors::TransactionError::TooManyAccounts {
                    max: TX_V1_MAX_ADDRESSES,
                },
            ));
        }

        let mut budget = V1Budget {
            compute_unit_limit: limits.compute_unit_limit,
            loaded_accounts_data_size_limit: limits.loaded_accounts_data_size_limit,
            priority_fee_lamports,
            heap_size: None,
        };
        let (mut sealed, mut execution_risk, mut measured_simulation) = self.seal_for_execution(
            &accounts.user,
            &composed,
            &mut budget,
            blockhash.hash,
            &constraints,
            self.effective_max_staleness_slots(),
        )?;
        execution_risk.min_net_profit_raw = min_required_profit_raw;

        if self.risk.compute_unit_limit_mode == ComputeUnitLimitMode::Measured
            && measured_simulation.is_some()
        {
            let route_writable: Vec<solana_pubkey::Pubkey> =
                plan.route.hops.iter().map(|hop| hop.pool).collect();
            let measured_priority_fee = self.priority_fee_for_compute_unit_limit(
                budget.compute_unit_limit,
                &route_writable,
                clock.slot.0,
            )?;
            let priority_fee_changed = measured_priority_fee != priority_fee_lamports;
            priority_fee_lamports = measured_priority_fee;
            fee_snapshot =
                fee_snapshot.with_priority_fee(priority_fee_lamports, "measured-cu-reprice");
            let measured_costs = fee_snapshot.to_external_costs(raw_per_lamport);
            plan.reprice_external_costs(&measured_costs)?;

            if plan.net_profit_raw < min_required_profit_raw {
                self.funnel
                    .multi_hop_post_measured_profit_reject
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!(
                    route_hops = route.hops.len(),
                    loan_amount = plan.loan_amount,
                    gross_profit_raw = plan.gross_profit_raw,
                    net_profit_after_measured_fee_raw = plan.net_profit_raw,
                    measured_priority_fee_lamports = priority_fee_lamports,
                    tip_lamports,
                    min_net_profit_raw = min_required_profit_raw,
                    "multi-hop route rejected after measured-CU priority-fee repricing; no transaction submitted"
                );
                return Ok(None);
            }

            RiskGate::new(&effective_risk, &self.executor.kill_switch).admit_multi_hop(
                &plan,
                &view,
                clock.slot.0,
            )?;
            min_amounts_out = limits.multi_hop_min_outputs(&plan)?;

            if priority_fee_changed {
                budget.priority_fee_lamports = priority_fee_lamports;
                composed = compose_multi_hop_flash_arb(
                    self.flash.as_ref(),
                    self.dex.as_ref(),
                    &view,
                    &plan,
                    accounts,
                    &constraints,
                    priority_fee_lamports,
                    tip,
                    &min_amounts_out,
                    ComposeOptions {
                        lamports_per_signature: self.lamports_per_signature,
                        max_lamports_per_signature: self.max_lamports_per_signature,
                        dont_front_account: self.dont_front_account,
                    },
                )?;
                arb_tx::validate_fee_snapshot(
                    &fee_snapshot,
                    &composed,
                    &accounts.user,
                    self.lamports_per_signature,
                    self.max_lamports_per_signature,
                )?;
                sealed = seal_message_v1(
                    &accounts.user,
                    &composed.instructions,
                    &budget,
                    blockhash.hash,
                    &constraints,
                )?;
                let final_simulation = self.executor.simulator.simulate(&sealed)?;
                if final_simulation.units_consumed > u64::from(budget.compute_unit_limit) {
                    return Err(ArbError::Simulation(SimulationError::ComputeUnits {
                        units: final_simulation.units_consumed,
                        max: u64::from(budget.compute_unit_limit),
                    }));
                }
                measured_simulation = Some(final_simulation);
            }
        }

        let compose_simulate_elapsed_ns =
            u64::try_from(compose_sim_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let sign_send_started = std::time::Instant::now();
        let shim = plan.execution_shim();
        let outcome = self.executor.execute(
            &shim,
            &view,
            clock.slot.0,
            &composed,
            &sealed,
            blockhash,
            block_height,
            &execution_risk,
            measured_simulation,
        )?;
        let sign_send_elapsed_ns =
            u64::try_from(sign_send_started.elapsed().as_nanos()).unwrap_or(u64::MAX);

        if matches!(
            &outcome,
            ExecutionOutcome::Submitted { .. } | ExecutionOutcome::BundleSubmitted { .. }
        ) {
            if let Some(exposure) = &self.pool_exposure {
                for pool in &unique_pools {
                    exposure.record(*pool, plan.loan_amount);
                }
            }
            if self.executor.submission_intent_sink.is_none() {
                if let Some(ledger) = &self.risk_ledger {
                    ledger.record_trade(arb_types::now_unix_ns().0 / 1_000_000);
                }
            }
        }

        let expected_p_land_bps = self
            .landing_tracker
            .as_deref()
            .and_then(|t| t.probability(priority_fee_lamports.saturating_add(tip_lamports)))
            .map(|(n, d)| u16::try_from((n * 10_000) / d.max(1)).unwrap_or(10_000))
            .unwrap_or(self.strategy.landing_prior_bps);

        Ok(Some(CycleReport {
            loop_def: shim.loop_def,
            outcome,
            loan_amount: plan.loan_amount,
            flash_fee_raw: plan.flash_terms.origination_fee,
            total_repayment_raw: plan.total_repayment,
            hop_quotes: plan
                .route
                .hops
                .iter()
                .zip(&plan.legs)
                .map(|(hop, quote)| {
                    hop_quote_report(
                        hop.pool,
                        hop.direction.input_mint,
                        hop.direction.output_mint,
                        quote,
                    )
                })
                .collect(),
            net_profit_raw: plan.net_profit_raw,
            gross_profit_raw: plan.gross_profit_raw,
            min_required_profit_raw,
            cost_lamports: plan.cost_lamports,
            priority_fee_lamports,
            tip_lamports: tip.map(|t| t.lamports).unwrap_or(0),
            candidates_evaluated: convergence.candidates_evaluated,
            candidates_infeasible: convergence.candidates_infeasible,
            optimization_elapsed_ns,
            compose_simulate_elapsed_ns,
            sign_send_elapsed_ns,
            expected_p_land_bps,
            measured_cu_limit: budget.compute_unit_limit,
            expected_fee_entries: plan.fee_ledger.entries().to_vec(),
            oracle_quote,
            hop_count: plan.route.hops.len(),
        }))
    }
}
