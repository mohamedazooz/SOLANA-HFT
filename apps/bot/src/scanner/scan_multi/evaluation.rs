use super::*;

pub(super) fn evaluate_candidate(
    urls: &[String],
    candidate: &Candidate,
    dex: &dyn DexAdapter,
    flash: &KaminoKlendAdapter,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let mut monitored_keys = HashSet::new();
    let mut drift_retries = 0usize;
    loop {
        let mut attempt_keys = HashSet::new();
        match evaluate_candidate_inner(urls, candidate, dex, flash, &mut attempt_keys) {
            Ok(mut evaluation) => {
                monitored_keys.extend(attempt_keys);
                let mut keys = monitored_keys
                    .into_iter()
                    .map(|key| key.to_string())
                    .collect::<Vec<_>>();
                keys.sort_unstable();
                evaluation["monitored_account_keys"] = serde_json::json!(keys);
                return Ok(evaluation);
            }
            Err(error) => {
                monitored_keys.extend(attempt_keys);
                let reason = error.to_string();
                let snapshot_drift =
                    reason.contains("changed while discovering its quote account set");
                if snapshot_drift && drift_retries < 1 {
                    drift_retries += 1;
                    eprintln!(
                        "route snapshot drift detected; retrying account discovery ({drift_retries}/1)"
                    );
                    continue;
                }
                let reason = if snapshot_drift {
                    format!("snapshot drift retry exhausted: {reason}")
                } else {
                    reason
                };
                // Keep the discovered DLMM bin arrays / CLMM tick arrays even when
                // quote sizing fails. Otherwise the scanner subscribes only to the
                // pool state and silently misses the accounts that actually move.
                let mut keys = monitored_keys
                    .into_iter()
                    .map(|key| key.to_string())
                    .collect::<Vec<_>>();
                keys.sort_unstable();
                return Ok(serde_json::json!({
                    "status": "quote_rejected",
                    "loan_mint": candidate.loan_mint,
                    "pool_a": candidate.pool_a,
                    "pool_b": candidate.pool_b,
                    "reason": reason,
                    "monitored_account_keys": keys
                }));
            }
        }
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

fn evaluate_candidate_inner(
    urls: &[String],
    candidate: &Candidate,
    dex: &dyn DexAdapter,
    flash: &KaminoKlendAdapter,
    monitored_keys: &mut HashSet<Pubkey>,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let evaluation_started_at = Instant::now();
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
    let bootstrap_snapshot_started_at = Instant::now();
    let bootstrap = fetch_snapshot_view(urls, &base_keys)?;
    let bootstrap_snapshot_elapsed_us =
        u64::try_from(bootstrap_snapshot_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    bootstrap.coherent(0)?;

    // Validate the complete directed cycle against decoded on-chain mints and
    // hydrate both directions of each pool, so Bellman can compare alternative
    // orderings without silently missing the reverse bin/tick account set.
    let initial_discovery_started_at = Instant::now();
    let mut initial_sets = Vec::with_capacity(candidate.route_hops.len() * 2);
    for (index, hop) in candidate.route_hops.iter().enumerate() {
        let pair = dex.pool_mints(&hop.pool, &bootstrap)?;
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
        let reverse_input = hop.direction.output_mint;
        let reverse = swap_for_input(pair, reverse_input)?;
        initial_sets.push(dex.discover_account_keys(
            &hop.pool,
            &bootstrap,
            hop.direction.swap_for_y,
        )?);
        initial_sets.push(dex.discover_account_keys(&hop.pool, &bootstrap, reverse)?);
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
    let discovery_snapshot_started_at = Instant::now();
    let discovery_view = fetch_snapshot_view(urls, &first_keys)?;
    let discovery_snapshot_elapsed_us =
        u64::try_from(discovery_snapshot_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    for hop in &candidate.route_hops {
        ensure_pool_unchanged(&bootstrap, &discovery_view, &hop.pool)?;
    }

    // Re-discover after optional bitmap/tick extensions have been hydrated.
    let refined_discovery_started_at = Instant::now();
    let mut refined_sets = Vec::with_capacity(candidate.route_hops.len() * 2);
    for hop in &candidate.route_hops {
        let pair = dex.pool_mints(&hop.pool, &discovery_view)?;
        let reverse = swap_for_input(pair, hop.direction.output_mint)?;
        refined_sets.push(dex.discover_account_keys(
            &hop.pool,
            &discovery_view,
            hop.direction.swap_for_y,
        )?);
        refined_sets.push(dex.discover_account_keys(&hop.pool, &discovery_view, reverse)?);
    }
    let refined_all = combine_discovered_key_sets(&refined_sets);
    let refined_flash = flash.required_accounts(&candidate.flash_reserve, &discovery_view)?;
    let final_keys = merge_discovered_keys(&first_keys, &refined_all, &empty, &refined_flash);
    monitored_keys.extend(
        final_keys
            .iter()
            .copied()
            .filter(|key| *key != CLOCK_SYSVAR_ID),
    );
    let refined_account_discovery_elapsed_us =
        u64::try_from(refined_discovery_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    let final_snapshot_reused_discovery_view = final_keys == first_keys;
    let final_snapshot_started_at = Instant::now();
    let view = if final_snapshot_reused_discovery_view {
        discovery_view.clone()
    } else {
        fetch_snapshot_view(urls, &final_keys)?
    };
    let final_snapshot_elapsed_us = if final_snapshot_reused_discovery_view {
        0
    } else {
        u64::try_from(final_snapshot_started_at.elapsed().as_micros()).unwrap_or(u64::MAX)
    };
    let snapshot_fetch_calls = if final_snapshot_reused_discovery_view {
        2usize
    } else {
        3usize
    };
    for hop in &candidate.route_hops {
        ensure_pool_unchanged(&bootstrap, &view, &hop.pool)?;
    }
    view.coherent(0)?;

    for key in refined_all.required.iter().chain(refined_flash.iter()) {
        if view.get(key).is_none() {
            return Err(
                format!("required quote account missing from coherent snapshot: {key}").into(),
            );
        }
    }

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
    let flash_fee_fraction = flash.flash_fee_fraction(&candidate.flash_reserve, &view);

    let route_pool_keys = candidate
        .route_hops
        .iter()
        .map(|hop| hop.pool)
        .collect::<Vec<_>>();
    let external_costs_started_at = Instant::now();
    let cost_quote = external_costs(
        urls,
        dex,
        flash,
        &view,
        &loop_def,
        candidate.mid_mint,
        candidate.wsol_reserve,
        &route_pool_keys,
    )?;
    let external_costs_elapsed_us =
        u64::try_from(external_costs_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    let mut modeled_costs = cost_quote.costs;

    // Expose the graph search budget instead of hard-coding it. A zero
    // candidate value preserves the strategy crate's adaptive default.
    let max_candidates = std::env::var("SCAN_BELLMAN_MAX_CANDIDATES")
        .ok()
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(128);
    let max_candidates = if max_candidates == 0 {
        0
    } else {
        max_candidates.clamp(2, 512)
    };
    let max_states_per_candidate = std::env::var("SCAN_BELLMAN_MAX_STATES_PER_CANDIDATE")
        .ok()
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(128)
        .clamp(1, 4_096);

    // Build Bellman over every pool in the candidate cycle, using the same
    // coherent and dependency-complete snapshot for all exact quotes.
    let route_graph_build_started_at = Instant::now();
    let mut route_graph = RouteGraph::new();
    for pool in &route_pool_keys {
        route_graph.add_pool_from_view(*pool, dex, &view)?;
    }
    let route_graph_build_elapsed_us =
        u64::try_from(route_graph_build_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    let max_route_hops = candidate
        .route_hops
        .len()
        .clamp(2, arb_strategy::graph::MAX_ROUTE_HOPS);

    let run_bellman = |costs: &ExternalCosts| -> Result<_, Box<dyn Error>> {
        optimize_bellman_loan_amount(
            &route_graph,
            candidate.flash_reserve,
            candidate.loan_mint,
            flash,
            dex,
            &view,
            SizingBounds {
                min_loan_amount,
                max_loan_amount: reserve_available,
            },
            max_route_hops,
            max_candidates,
            max_states_per_candidate,
            64,
            costs,
        )
        .map_err(|error| -> Box<dyn Error> {
            format!(
                "{error}; Bellman candidate set was depth-aware; priority_fee_source={} priority_fee_samples={} priority_fee_percentile_bps={} jito_tip_source={} jito_tip_profit_bps={:?} valuation_source={} valuation_fallback_reason={:?} costs_incomplete_reasons={:?}",
                cost_quote.priority_fee_source,
                cost_quote.priority_fee_sample_count,
                cost_quote.priority_fee_percentile_bps,
                cost_quote.jito_tip_source,
                cost_quote.jito_tip_profit_bps,
                cost_quote.valuation_source,
                cost_quote.valuation_fallback_reason,
                cost_quote.incomplete_reasons()
            )
            .into()
        })
    };

    let optimizer_pipeline_started_at = Instant::now();
    let mut bellman = run_bellman(&modeled_costs)?;
    let mut dynamic_tip_converged = cost_quote.jito_tip_profit_bps.is_none();
    if let Some(tip_bps) = cost_quote.jito_tip_profit_bps {
        dynamic_tip_converged = false;
        if modeled_costs.raw_per_lamport.is_some() {
            for _ in 0..2 {
                let calculated_tip =
                    resolve_dynamic_tip(bellman.plan.gross_profit_raw, tip_bps, &cost_quote)?;
                if calculated_tip == modeled_costs.tip_lamports {
                    dynamic_tip_converged = true;
                    break;
                }
                modeled_costs.tip_lamports = calculated_tip;
                bellman = run_bellman(&modeled_costs)?;
            }

            if !dynamic_tip_converged {
                let expected_tip =
                    resolve_dynamic_tip(bellman.plan.gross_profit_raw, tip_bps, &cost_quote)?;
                dynamic_tip_converged = expected_tip == modeled_costs.tip_lamports;
            }
        }
    }
    let bellman_optimizer_pipeline_elapsed_us =
        u64::try_from(optimizer_pipeline_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    let costs = &modeled_costs;
    let costs_complete = cost_quote.costs_complete && dynamic_tip_converged;

    let candidate_set_fully_evaluated =
        bellman.candidate_set_fully_evaluated() && dynamic_tip_converged;
    let best_profitable_loan_amount = bellman.profitable_loan_amount();
    let optimal_loan_amount = if costs_complete && candidate_set_fully_evaluated {
        best_profitable_loan_amount
    } else {
        None
    };

    let selected_hop_a = bellman
        .plan
        .route
        .hops
        .first()
        .ok_or("Bellman returned an empty route")?;
    let selected_hop_b = bellman
        .plan
        .route
        .hops
        .last()
        .ok_or("Bellman returned an empty route")?;
    let selected_pool_a = selected_hop_a.pool;
    let selected_pool_b = selected_hop_b.pool;
    let selected_mid_mint = selected_hop_a.direction.output_mint;
    let loan_mint_decimals = dex
        .mint_identity(&selected_pool_a, &view, &candidate.loan_mint)?
        .decimals;
    let mid_mint_decimals = dex
        .mint_identity(&selected_pool_a, &view, &selected_mid_mint)?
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
    let selected_route_dexes = bellman
        .plan
        .route
        .hops
        .iter()
        .map(|hop| route_dex_for_pool(hop.pool))
        .collect::<Vec<_>>();
    let selected_route_hop_count = bellman.plan.route.hops.len();
    let selected_loop = ArbLoop {
        flash_reserve: candidate.flash_reserve,
        loan_mint: candidate.loan_mint,
        pool_a: selected_pool_a,
        pool_b: selected_pool_b,
    };
    let marginal_spread_verdict = if selected_route_hop_count == 2 {
        flash_fee_fraction
            .map(|fee| marginal_spread_filter(&selected_loop, dex, Some(fee), 0, &view))
            .unwrap_or(SpreadVerdict::Unknown)
    } else {
        SpreadVerdict::Unknown
    };
    let selected_route_steps = bellman
        .plan
        .route
        .hops
        .iter()
        .zip(bellman.plan.legs.iter())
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
    let selected_route_pool_depths = bellman
        .plan
        .route
        .hops
        .iter()
        .enumerate()
        .map(|(index, hop)| {
            let depth = dex.depth_profile(&hop.pool, &view, hop.direction.swap_for_y);
            let boundary_count = dex
                .depth_boundaries(&hop.pool, &view, hop.direction.swap_for_y)
                .map_or(0, |boundaries| boundaries.len());
            serde_json::json!({
                "hop_index": index,
                "pool": hop.pool,
                "dex": selected_route_dexes.get(index).copied().unwrap_or("Unknown"),
                "mechanism": format!("{:?}", dex.mechanism(&hop.pool, &view)),
                "absorbable_input_hint_raw": depth.map(|profile| profile.absorbable_input.to_string()),
                "first_step_depth_raw": depth.map(|profile| profile.first_step_depth),
                "step_bps": depth.map(|profile| profile.step_bps),
                "depth_boundary_count": boundary_count
            })
        })
        .collect::<Vec<_>>();
    let leg_a_marginal_rate = dex
        .depth_profile(&selected_pool_a, &view, selected_hop_a.direction.swap_for_y)
        .and_then(|depth| depth.rate());
    let leg_b_marginal_rate = dex
        .depth_profile(&selected_pool_b, &view, selected_hop_b.direction.swap_for_y)
        .and_then(|depth| depth.rate());
    // The shim is the executor's 2-pool tracking projection (admission,
    // observability, pending tracking); totals stay the exact multi-hop
    // values. Real N-hop composition happens in arb-tx
    // (`compose_multi_hop_flash_arb`) and is exercised end-to-end by
    // `simulate_multi_hop_plan` before any submission decision.
    let plan = bellman.plan.execution_shim();
    let optimizer_infeasible = bellman.infeasible_inputs;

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
    if plan.net_profit_raw > 0 && costs_complete && !candidate_set_fully_evaluated {
        status = "positive_estimate_optimizer_budget_incomplete";
    }
    let net_profit = if costs_complete {
        serde_json::Value::String(plan.net_profit_raw.to_string())
    } else {
        serde_json::Value::Null
    };
    let is_sol_loan = candidate.loan_mint == WSOL_MINT && loan_mint_decimals == 9;
    let sol_amount = |raw: i128| is_sol_loan.then(|| format_sol_from_lamports(raw));
    let simulation = if optimal_loan_amount.is_some() {
        if scan_simulate_enabled() {
            match std::env::var("SCAN_SIMULATION_PAYER") {
                Ok(payer) if !payer.trim().is_empty() => {
                    if selected_route_hop_count > 2 {
                        match ensure_multi_hop_simulation_prerequisites(
                            urls,
                            &payer,
                            &bellman.plan.route,
                            &view,
                        ) {
                            Err(error) => {
                                status = "positive_candidate_simulation_failed";
                                serde_json::json!({"status": "failed", "reason": error.to_string()})
                            }
                            Ok(accounts) => {
                                match simulate_multi_hop_plan(
                                    urls,
                                    &accounts,
                                    flash,
                                    dex,
                                    &view,
                                    &bellman.plan,
                                    costs,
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
                    } else if let Err(error) =
                        ensure_simulation_prerequisites(urls, &payer, &plan, &view)
                    {
                        status = "positive_candidate_simulation_failed";
                        serde_json::json!({"status": "failed", "reason": error.to_string()})
                    } else {
                        match simulate_flash_plan(urls, &payer, flash, dex, &view, &plan, costs) {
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
        } else if !cost_quote.costs_complete {
            "external_cost_inputs_are_incomplete"
        } else if !dynamic_tip_converged {
            "dynamic_jito_tip_did_not_converge_with_bellman_sizing"
        } else {
            "optimizer_candidate_budget_was_exhausted"
        };
        serde_json::json!({"status":"skipped","reason":reason})
    };

    let depth_search_diagnostics = serde_json::json!({
        "boundaries_seen": bellman.depth_boundaries_seen,
        "boundaries_sampled": bellman.depth_boundaries_sampled,
        "boundaries_mapped_to_loan_input": bellman.depth_boundaries_mapped,
        "boundary_mapping_rejections": bellman.depth_boundary_mapping_rejections,
        "path_states_visited": bellman.depth_path_states_visited,
        "search_truncated": bellman.depth_search_truncated,
        "selected_boundary_inputs_raw": bellman.depth_boundary_inputs
    });

    let fee_and_optimizer_diagnostics = serde_json::json!({
        "priority_fee_source": cost_quote.priority_fee_source,
        "priority_fee_sample_count": cost_quote.priority_fee_sample_count,
        "priority_fee_percentile_bps": cost_quote.priority_fee_percentile_bps,
        "jito_tip_source": cost_quote.jito_tip_source,
        "jito_tip_profit_bps": cost_quote.jito_tip_profit_bps,
        "jito_tip_converged_with_bellman": dynamic_tip_converged,
        "jito_tip_cap_lamports": cost_quote.max_tip_lamports,
        "jito_tip_minimum_lamports": cost_quote.min_jito_tip_lamports,
        "valuation_fallback_reason": cost_quote.valuation_fallback_reason,
        "min_loan_amount_raw": min_loan_amount,
        "bellman_max_candidates_configured": max_candidates,
        "bellman_max_states_per_candidate_configured": max_states_per_candidate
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
    put!("simulation", simulation);
    put!("loan_mint", candidate.loan_mint);
    put!(
        "profit_currency",
        if is_sol_loan { "SOL" } else { "loan_mint" }
    );
    put!(
        "optimal_loan_amount_sol",
        if is_sol_loan {
            optimal_loan_amount.map(|amount| format_sol_from_lamports(i128::from(amount)))
        } else {
            None
        }
    );
    put!(
        "best_evaluated_loan_amount_sol",
        sol_amount(i128::from(plan.loan_amount))
    );
    put!(
        "total_repayment_sol",
        sol_amount(i128::from(plan.total_repayment))
    );
    put!("gross_profit_sol", sol_amount(plan.gross_profit_raw));
    put!(
        "profit_after_modeled_costs_sol",
        sol_amount(plan.net_profit_raw)
    );
    put!(
        "net_profit_sol",
        if costs_complete {
            sol_amount(plan.net_profit_raw)
        } else {
            None
        }
    );
    put!(
        "flash_loan_fee_sol",
        sol_amount(i128::from(plan.flash_terms.origination_fee))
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
    put!("route_hops", selected_route_steps);
    put!("route_pool_depths", selected_route_pool_depths);
    put!(
        "route_executable_by_current_composer",
        (2..=arb_strategy::graph::MAX_ROUTE_HOPS).contains(&selected_route_hop_count)
    );
    put!(
        "route_execution_status",
        "composer_and_engine_support_2_to_6_hop_execution_live_multi_hop_stage_evaluates_3_to_6"
    );
    put!("quote_slot", view.clock.slot.0);
    put!("all_quote_accounts_same_slot", true);
    put!("snapshot_account_count", view.len());
    put!("loan_mint_decimals", loan_mint_decimals);
    put!("intermediate_mint_decimals", mid_mint_decimals);
    put!(
        "marginal_spread_verdict",
        format!("{marginal_spread_verdict:?}")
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
        "maximize_net_profit_sol_over_the_evaluated_loan_amounts_for_this_closed_route_after_exact_dex_flash_priority_and_jito_costs"
    );
    put!(
        "optimizer_search_scope",
        "bounded_memoized_bellman_exact_quotes_over_global_pool_graph_and_depth_boundary_aware_amount_candidates; not every integer amount or an unbounded proof of global optimum"
    );
    put!("optimizer_route_hop_limit", max_route_hops);
    put!("optimizer_route_pool_count", route_pool_keys.len());
    put!("optimizer_route_graph_pool_count", route_pool_keys.len());
    put!(
        "optimizer_candidate_set_fully_evaluated",
        candidate_set_fully_evaluated
    );
    put!("optimizer_algorithm", "memoized_bellman_exact_quote_search");
    put!(
        "bellman_value_function",
        "V(m,a)=max(final_net(a), V(next_mint, exact_quote(pool,a)))"
    );
    put!("bellman_states_visited", bellman.states_visited);
    put!("bellman_quotes_attempted", bellman.quotes_attempted);
    put!("bellman_quote_rejections", bellman.quote_rejections);
    put!("bellman_depth_rejections", bellman.depth_rejections);
    put!("bellman_memoized_state_hits", bellman.memoized_hits);
    put!("bellman_truncated_searches", bellman.truncated_searches);
    put!(
        "bellman_depth_boundary_candidates",
        bellman.depth_boundary_candidates
    );
    put!("bellman_depth_search", depth_search_diagnostics);
    put!("pool_depths", selected_route_pool_depths);
    put!(
        "optimizer_min_positive_input_raw",
        bellman.min_profitable_input
    );
    put!("optimizer_max_safe_input_raw", bellman.max_safe_input);
    put!("optimizer_elapsed_ns", bellman.elapsed_ns);
    put!("flash_reserve_available_raw", reserve_available);
    put!(
        "flash_loan_fee_sf",
        reserve_state.config.fees.flash_loan_fee_sf
    );
    put!("optimal_loan_amount_raw", optimal_loan_amount);
    put!("best_evaluated_loan_amount_raw", plan.loan_amount);
    put!(
        "best_evaluated_profit_after_modeled_costs_raw",
        plan.net_profit_raw.to_string()
    );
    put!(
        "profitable_loan_amount_available",
        optimal_loan_amount.is_some()
    );
    put!("leg_a_amount_out_raw", plan.leg_a.amount_out);
    put!("leg_b_amount_out_raw", plan.leg_b.amount_out);
    put!("multi_hop_total_legs", bellman.plan.legs.len());
    put!(
        "multi_hop_aggregate_fee_components",
        serde_json::json!({
            "dex_fee_raw_by_hop": bellman.plan.legs.iter().map(|leg| leg.fee).collect::<Vec<_>>(),
            "protocol_fee_raw_by_hop": bellman.plan.legs.iter().map(|leg| leg.protocol_fee).collect::<Vec<_>>(),
            "creator_fee_raw_by_hop": bellman.plan.legs.iter().map(|leg| leg.creator_fee).collect::<Vec<_>>(),
            "input_transfer_fee_raw_by_hop": bellman.plan.legs.iter().map(|leg| leg.input_transfer_fee).collect::<Vec<_>>(),
            "output_transfer_fee_raw_by_hop": bellman.plan.legs.iter().map(|leg| leg.output_transfer_fee).collect::<Vec<_>>()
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
    put!("network_fee_lamports", costs.network_fee_lamports);
    put!("priority_fee_lamports", costs.priority_fee_lamports);
    put!("jito_tip_lamports", costs.tip_lamports);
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
    put!("optimizer_evaluated", bellman.candidates_evaluated);
    put!("optimizer_infeasible", optimizer_infeasible);
    put!("optimizer_skipped_by_budget", bellman.skipped_by_budget);
    put!("optimizer_total_candidates", bellman.total_candidate_inputs);
    put!("depth_capped_max_raw", Value::Null);
    put!("analytic_estimate_raw", Value::Null);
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
            "route_graph_build": route_graph_build_elapsed_us,
            "bellman_optimizer_pipeline": bellman_optimizer_pipeline_elapsed_us,
            "optimizer_inner": bellman.elapsed_ns,
            "total": u64::try_from(evaluation_started_at.elapsed().as_micros()).unwrap_or(u64::MAX)
        })
    );

    Ok(Value::Object(report))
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
fn route_event_slot(slot: u64, evaluation: &Value) -> Option<u64> {
    (slot > 0)
        .then_some(slot)
        .or_else(|| evaluation.get("quote_slot").and_then(Value::as_u64))
        .filter(|observed| *observed > 0)
}

pub(super) fn log_route_event(event: &str, route_index: usize, slot: u64, evaluation: &Value) {
    println!(
        "{}",
        serde_json::json!({
            "event": event,
            "timestamp_unix_ns": now_unix_ns(),
            "route_index": route_index,
            "slot": route_event_slot(slot, evaluation),
            "status": evaluation.get("status").cloned().unwrap_or(Value::Null),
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
            "simulation": evaluation.get("simulation").cloned().unwrap_or(Value::Null)
        })
    );
}

#[cfg(test)]
mod event_slot_tests {
    use super::{combine_discovered_keys, route_event_slot};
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
        edge_bps, parse_scan_simulate_flag, resolve_dynamic_tip, validate_candidate_route,
    };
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
            priority_fee_sample_count: 1,
            priority_fee_percentile_bps: 7_500,
            jito_tip_source: "jito-dynamic-profit-share",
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
    fn edge_bps_guards_against_zero_loan_and_overflow() {
        assert_eq!(edge_bps(100, 10_000), Some(100));
        assert_eq!(edge_bps(-50, 10_000), Some(-50));
        assert_eq!(edge_bps(100, 0), None);
        assert_eq!(edge_bps(i128::MAX, 10_000), None);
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
