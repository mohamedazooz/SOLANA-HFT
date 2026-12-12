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

fn combine_discovered_keys(first: &DiscoveredKeys, second: &DiscoveredKeys) -> DiscoveredKeys {
    let mut required = first
        .required
        .iter()
        .chain(second.required.iter())
        .copied()
        .collect::<Vec<_>>();
    required.sort_unstable();
    required.dedup();

    let required_set = required.iter().copied().collect::<HashSet<_>>();
    let mut optional = first
        .optional
        .iter()
        .chain(second.optional.iter())
        .copied()
        .filter(|key| !required_set.contains(key))
        .collect::<Vec<_>>();
    optional.sort_unstable();
    optional.dedup();

    DiscoveredKeys { required, optional }
}

fn evaluate_candidate_inner(
    urls: &[String],
    candidate: &Candidate,
    dex: &dyn DexAdapter,
    flash: &KaminoKlendAdapter,
    monitored_keys: &mut HashSet<Pubkey>,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let mut base_keys = vec![
        candidate.pool_a,
        candidate.pool_b,
        candidate.flash_reserve,
        candidate.loan_mint,
        candidate.mid_mint,
        CLOCK_SYSVAR_ID,
    ];
    if let Some(wsol_reserve) = candidate.wsol_reserve {
        base_keys.push(wsol_reserve);
    }
    monitored_keys.extend(
        base_keys
            .iter()
            .copied()
            .filter(|key| *key != CLOCK_SYSVAR_ID),
    );
    let bootstrap = fetch_snapshot_view(urls, &base_keys)?;
    bootstrap.coherent(0)?;

    let pair_a = dex.pool_mints(&candidate.pool_a, &bootstrap)?;
    let pair_b = dex.pool_mints(&candidate.pool_b, &bootstrap)?;
    if pair_a.other(&candidate.loan_mint) != Some(candidate.mid_mint)
        || pair_b.other(&candidate.mid_mint) != Some(candidate.loan_mint)
    {
        return Err("candidate pool mints do not form a closed two-pool cycle".into());
    }
    let direction_a = swap_for_input(pair_a, candidate.loan_mint)?;
    let direction_b = swap_for_input(pair_b, candidate.mid_mint)?;
    // Bellman may select either pool first. Hydrate quote dependencies for
    // both directions of both pools so the reverse ordering is just as
    // executable as the inventory's original A->B order.
    let reverse_direction_a = swap_for_input(pair_a, candidate.mid_mint)?;
    let reverse_direction_b = swap_for_input(pair_b, candidate.loan_mint)?;

    let initial_a = dex.discover_account_keys(&candidate.pool_a, &bootstrap, direction_a)?;
    let initial_a_reverse =
        dex.discover_account_keys(&candidate.pool_a, &bootstrap, reverse_direction_a)?;
    let initial_b = dex.discover_account_keys(&candidate.pool_b, &bootstrap, direction_b)?;
    let initial_b_reverse =
        dex.discover_account_keys(&candidate.pool_b, &bootstrap, reverse_direction_b)?;
    let initial_a_all = combine_discovered_keys(&initial_a, &initial_a_reverse);
    let initial_b_all = combine_discovered_keys(&initial_b, &initial_b_reverse);
    let initial_flash = flash.required_accounts(&candidate.flash_reserve, &bootstrap)?;
    let first_keys =
        merge_discovered_keys(&base_keys, &initial_a_all, &initial_b_all, &initial_flash);
    monitored_keys.extend(
        first_keys
            .iter()
            .copied()
            .filter(|key| *key != CLOCK_SYSVAR_ID),
    );
    let discovery_view = fetch_snapshot_view(urls, &first_keys)?;
    ensure_pool_unchanged(&bootstrap, &discovery_view, &candidate.pool_a)?;
    ensure_pool_unchanged(&bootstrap, &discovery_view, &candidate.pool_b)?;

    // Re-discover after loading optional bitmap extensions. CLMM/DLMM can
    // select a different auxiliary-account working set when the extension
    // exists, so the final account set is closed over this second pass.
    let refined_a = dex.discover_account_keys(&candidate.pool_a, &discovery_view, direction_a)?;
    let refined_a_reverse =
        dex.discover_account_keys(&candidate.pool_a, &discovery_view, reverse_direction_a)?;
    let refined_b = dex.discover_account_keys(&candidate.pool_b, &discovery_view, direction_b)?;
    let refined_b_reverse =
        dex.discover_account_keys(&candidate.pool_b, &discovery_view, reverse_direction_b)?;
    let refined_a_all = combine_discovered_keys(&refined_a, &refined_a_reverse);
    let refined_b_all = combine_discovered_keys(&refined_b, &refined_b_reverse);
    let refined_flash = flash.required_accounts(&candidate.flash_reserve, &discovery_view)?;
    let final_keys =
        merge_discovered_keys(&first_keys, &refined_a_all, &refined_b_all, &refined_flash);
    monitored_keys.extend(
        final_keys
            .iter()
            .copied()
            .filter(|key| *key != CLOCK_SYSVAR_ID),
    );
    // The refined dependency closure often matches the first hydrated set.
    // Reuse that immutable coherent snapshot instead of issuing an identical
    // third getMultipleAccounts round when no new bitmap/bin/tick key appeared.
    let view = if final_keys == first_keys {
        discovery_view.clone()
    } else {
        fetch_snapshot_view(urls, &final_keys)?
    };
    ensure_pool_unchanged(&bootstrap, &view, &candidate.pool_a)?;
    ensure_pool_unchanged(&bootstrap, &view, &candidate.pool_b)?;
    view.coherent(0)?;

    for key in refined_a_all
        .required
        .iter()
        .chain(refined_b_all.required.iter())
        .chain(refined_flash.iter())
    {
        if view.get(key).is_none() {
            return Err(
                format!("required quote account missing from coherent snapshot: {key}").into(),
            );
        }
    }

    let loop_def = ArbLoop {
        flash_reserve: candidate.flash_reserve,
        loan_mint: candidate.loan_mint,
        pool_a: candidate.pool_a,
        pool_b: candidate.pool_b,
    };
    let reserve_snapshot = view
        .get(&candidate.flash_reserve)
        .ok_or("Kamino reserve missing from coherent snapshot")?;
    let reserve_state = flash.decode_reserve(reserve_snapshot)?;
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
    let loan_mint_decimals = dex
        .mint_identity(&candidate.pool_a, &view, &candidate.loan_mint)?
        .decimals;
    let mid_mint_decimals = dex
        .mint_identity(&candidate.pool_a, &view, &candidate.mid_mint)?
        .decimals;

    let cost_quote = external_costs(
        urls,
        dex,
        flash,
        &view,
        &loop_def,
        candidate.mid_mint,
        candidate.wsol_reserve,
    )?;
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

    // Build Bellman over the same coherent, fully hydrated snapshot.
    let mut route_graph = RouteGraph::new();
    route_graph.add_pool_from_view(candidate.pool_a, dex, &view)?;
    route_graph.add_pool_from_view(candidate.pool_b, dex, &view)?;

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
            2,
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

    let mut bellman = run_bellman(&modeled_costs)?;
    let mut dynamic_tip_converged = cost_quote.jito_tip_profit_bps.is_none();
    if let Some(tip_bps) = cost_quote.jito_tip_profit_bps {
        dynamic_tip_converged = false;
        if modeled_costs.raw_per_lamport.is_some() {
            for _ in 0..2 {
                let calculated_tip = dynamic_tip_lamports(
                    bellman.plan.gross_profit_raw,
                    tip_bps,
                    modeled_costs.raw_per_lamport,
                    cost_quote.max_tip_lamports,
                )?;
                let calculated_tip = if calculated_tip > 0 {
                    if cost_quote.max_tip_lamports < cost_quote.min_jito_tip_lamports {
                        return Err(format!(
                            "MAX_TIP_LAMPORTS {} is below Jito minimum {}",
                            cost_quote.max_tip_lamports, cost_quote.min_jito_tip_lamports
                        )
                        .into());
                    }
                    calculated_tip.max(cost_quote.min_jito_tip_lamports)
                } else {
                    0
                };
                if calculated_tip == modeled_costs.tip_lamports {
                    dynamic_tip_converged = true;
                    break;
                }
                modeled_costs.tip_lamports = calculated_tip;
                bellman = run_bellman(&modeled_costs)?;
            }

            if !dynamic_tip_converged {
                let expected_tip = dynamic_tip_lamports(
                    bellman.plan.gross_profit_raw,
                    tip_bps,
                    modeled_costs.raw_per_lamport,
                    cost_quote.max_tip_lamports,
                )?;
                let expected_tip = if expected_tip > 0 {
                    expected_tip.max(cost_quote.min_jito_tip_lamports)
                } else {
                    0
                };
                dynamic_tip_converged = expected_tip == modeled_costs.tip_lamports;
            }
        }
    }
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

    if bellman.plan.route.hops.len() != 2 {
        return Err(format!(
            "scanner execution supports exactly two swap legs, Bellman returned {}",
            bellman.plan.route.hops.len()
        )
        .into());
    }
    let selected_hop_a = &bellman.plan.route.hops[0];
    let selected_hop_b = &bellman.plan.route.hops[1];
    let selected_pool_a = selected_hop_a.pool;
    let selected_pool_b = selected_hop_b.pool;
    let selected_pool_a_dex = if selected_pool_a == candidate.pool_a {
        candidate.pool_a_dex
    } else {
        candidate.pool_b_dex
    };
    let selected_pool_b_dex = if selected_pool_b == candidate.pool_a {
        candidate.pool_a_dex
    } else {
        candidate.pool_b_dex
    };
    let selected_loop = ArbLoop {
        flash_reserve: candidate.flash_reserve,
        loan_mint: candidate.loan_mint,
        pool_a: selected_pool_a,
        pool_b: selected_pool_b,
    };
    let marginal_spread_verdict = flash_fee_fraction
        .map(|fee| marginal_spread_filter(&selected_loop, dex, Some(fee), 0, &view))
        .unwrap_or(SpreadVerdict::Unknown);
    let leg_a_marginal_rate = dex
        .depth_profile(&selected_pool_a, &view, selected_hop_a.direction.swap_for_y)
        .and_then(|depth| depth.rate());
    let leg_b_marginal_rate = dex
        .depth_profile(&selected_pool_b, &view, selected_hop_b.direction.swap_for_y)
        .and_then(|depth| depth.rate());
    let selected_pool_a_depth =
        dex.depth_profile(&selected_pool_a, &view, selected_hop_a.direction.swap_for_y);
    let selected_pool_b_depth =
        dex.depth_profile(&selected_pool_b, &view, selected_hop_b.direction.swap_for_y);
    let selected_pool_a_boundary_count = dex
        .depth_boundaries(&selected_pool_a, &view, selected_hop_a.direction.swap_for_y)
        .map_or(0, |boundaries| boundaries.len());
    let selected_pool_b_boundary_count = dex
        .depth_boundaries(&selected_pool_b, &view, selected_hop_b.direction.swap_for_y)
        .map_or(0, |boundaries| boundaries.len());

    // The current executor composes two swap instructions. Keep the Bellman
    // output constrained to that verified surface until variable-hop
    // instruction composition has its own end-to-end parity tests.
    let plan = bellman.plan.execution_shim();
    let optimizer_infeasible = bellman.infeasible_inputs;

    let gross_edge_bps = plan
        .gross_profit_raw
        .checked_mul(10_000)
        .map(|scaled| scaled / i128::from(plan.loan_amount));
    let after_modeled_costs_edge_bps = plan
        .net_profit_raw
        .checked_mul(10_000)
        .map(|scaled| scaled / i128::from(plan.loan_amount));
    let actual_leg_a_rate = (
        u128::from(plan.leg_a.amount_out),
        u128::from(plan.loan_amount),
    );
    let actual_leg_b_rate = (
        u128::from(plan.leg_b.amount_out),
        u128::from(plan.leg_a.amount_out),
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
    let simulation = if optimal_loan_amount.is_some() {
        match std::env::var("SCAN_SIMULATE").as_deref() {
            Ok("1") | Ok("true") | Ok("yes") => match std::env::var("SCAN_SIMULATION_PAYER") {
                Ok(payer) if !payer.trim().is_empty() => {
                    ensure_simulation_prerequisites(urls, &payer, &plan, &view)?;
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
                _ => serde_json::json!({
                    "status":"not_configured",
                    "reason":"SCAN_SIMULATION_PAYER is required; use a funded Devnet test wallet with both token ATAs"
                }),
            },
            _ => serde_json::json!({"status":"not_requested"}),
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

    Ok(serde_json::json!({
        "status": status,
        "simulation": simulation,
        "loan_mint": candidate.loan_mint,
        "intermediate_mint": candidate.mid_mint,
        "flash_reserve": candidate.flash_reserve,
        "pool_a": selected_pool_a,
        "pool_a_dex": selected_pool_a_dex,
        "pool_b": selected_pool_b,
        "pool_b_dex": selected_pool_b_dex,
        "route_kind": route_kind(selected_pool_a_dex, selected_pool_b_dex),
        "quote_slot": view.clock.slot.0,
        "all_quote_accounts_same_slot": true,
        "snapshot_account_count": view.len(),
        "loan_mint_decimals": loan_mint_decimals,
        "intermediate_mint_decimals": mid_mint_decimals,
        "marginal_spread_verdict": format!("{marginal_spread_verdict:?}"),
        "marginal_spread_reject_reason": if marginal_spread_verdict == SpreadVerdict::Reject {
            Some("fee_free_marginal_prices_do_not_cover_the_flash_loan_fee")
        } else {
            None
        },
        "leg_a_marginal_rate_raw": leg_a_marginal_rate.map(|(num, den)| {
            serde_json::json!({"numerator": num.to_string(), "denominator": den.to_string()})
        }),
        "leg_b_marginal_rate_raw": leg_b_marginal_rate.map(|(num, den)| {
            serde_json::json!({"numerator": num.to_string(), "denominator": den.to_string()})
        }),
        "leg_a_actual_rate_raw": {
            "numerator": actual_leg_a_rate.0.to_string(),
            "denominator": actual_leg_a_rate.1.to_string()
        },
        "leg_b_actual_rate_raw": {
            "numerator": actual_leg_b_rate.0.to_string(),
            "denominator": actual_leg_b_rate.1.to_string()
        },
        "gross_edge_bps": gross_edge_bps,
        "after_modeled_costs_edge_bps": after_modeled_costs_edge_bps,
        "optimizer_objective": "bellman_max_net_profit_after_dex_flash_loan_base_priority_and_jito_costs",
        "optimizer_search_scope": "bounded_bellman_graph_search_over_generated_amounts_and_pool_depth_boundaries_not_every_integer_amount",
        "optimizer_candidate_set_fully_evaluated": candidate_set_fully_evaluated,
        "optimizer_algorithm": "memoized_bellman_exact_quote_search",
        "bellman_value_function": "V(m,a)=max(final_net(a), V(next_mint, exact_quote(pool,a)))",
        "bellman_states_visited": bellman.states_visited,
        "bellman_quotes_attempted": bellman.quotes_attempted,
        "bellman_quote_rejections": bellman.quote_rejections,
        "bellman_depth_rejections": bellman.depth_rejections,
        "bellman_memoized_state_hits": bellman.memoized_hits,
        "bellman_truncated_searches": bellman.truncated_searches,
        "bellman_depth_boundary_candidates": bellman.depth_boundary_candidates,
        "bellman_depth_search": depth_search_diagnostics,
        "pool_depths": [
            {
                "pool": selected_pool_a.to_string(),
                "dex": selected_pool_a_dex,
                "mechanism": format!("{:?}", dex.mechanism(&selected_pool_a, &view)),
                "absorbable_input_hint_raw": selected_pool_a_depth.map(|depth| depth.absorbable_input.to_string()),
                "first_step_depth_raw": selected_pool_a_depth.map(|depth| depth.first_step_depth),
                "step_bps": selected_pool_a_depth.map(|depth| depth.step_bps),
                "depth_boundary_count": selected_pool_a_boundary_count
            },
            {
                "pool": selected_pool_b.to_string(),
                "dex": selected_pool_b_dex,
                "mechanism": format!("{:?}", dex.mechanism(&selected_pool_b, &view)),
                "absorbable_input_hint_raw": selected_pool_b_depth.map(|depth| depth.absorbable_input.to_string()),
                "first_step_depth_raw": selected_pool_b_depth.map(|depth| depth.first_step_depth),
                "step_bps": selected_pool_b_depth.map(|depth| depth.step_bps),
                "depth_boundary_count": selected_pool_b_boundary_count
            }
        ],
        "optimizer_min_positive_input_raw": bellman.min_profitable_input,
        "optimizer_max_safe_input_raw": bellman.max_safe_input,
        "optimizer_elapsed_ns": bellman.elapsed_ns,
        "flash_reserve_available_raw": reserve_available,
        "flash_loan_fee_sf": reserve_state.config.fees.flash_loan_fee_sf,
        "optimal_loan_amount_raw": optimal_loan_amount,
        "best_evaluated_loan_amount_raw": plan.loan_amount,
        "best_evaluated_profit_after_modeled_costs_raw": plan.net_profit_raw.to_string(),
        "profitable_loan_amount_available": optimal_loan_amount.is_some(),
        "leg_a_amount_out_raw": plan.leg_a.amount_out,
        "leg_b_amount_out_raw": plan.leg_b.amount_out,
        "total_repayment_raw": plan.total_repayment,
        "flash_loan_fee_raw": plan.flash_terms.origination_fee,
        "gross_profit_raw": plan.gross_profit_raw.to_string(),
        "profit_after_modeled_costs_raw": plan.net_profit_raw.to_string(),
        "net_profit_raw": net_profit,
        "costs_complete": costs_complete,
        "fee_and_optimizer_diagnostics": fee_and_optimizer_diagnostics,
        "cost_inputs": {
            "base_fee_lamports_configured": cost_quote.base_fee_configured,
            "priority_fee_lamports_configured": cost_quote.priority_fee_configured,
            "jito_tip_lamports_configured": cost_quote.tip_configured,
            "lamport_conversion_complete": cost_quote.conversion_complete
        },
        "costs_incomplete_reasons": cost_quote.incomplete_reasons(),
        "network_cost_valuation_source": cost_quote.valuation_source,
        "wsol_price_reserve": candidate.wsol_reserve.map(|key| key.to_string()),
        "profit_semantics": if costs_complete {
            "after_dex_fees_flash_fee_base_priority_and_jito_costs; still requires transaction simulation"
        } else {
            "after_dex_fees_flash_fee_and modeled lamport costs; incomplete and not verified net profit"
        },
        "network_fee_lamports": costs.network_fee_lamports,
        "priority_fee_lamports": costs.priority_fee_lamports,
        "jito_tip_lamports": costs.tip_lamports,
        "leg_a_fee_raw": plan.leg_a.fee,
        "leg_a_protocol_fee_raw": plan.leg_a.protocol_fee,
        "leg_a_creator_fee_raw": plan.leg_a.creator_fee,
        "leg_a_input_transfer_fee_raw": plan.leg_a.input_transfer_fee,
        "leg_a_output_transfer_fee_raw": plan.leg_a.output_transfer_fee,
        "leg_b_fee_raw": plan.leg_b.fee,
        "leg_b_protocol_fee_raw": plan.leg_b.protocol_fee,
        "leg_b_creator_fee_raw": plan.leg_b.creator_fee,
        "leg_b_input_transfer_fee_raw": plan.leg_b.input_transfer_fee,
        "leg_b_output_transfer_fee_raw": plan.leg_b.output_transfer_fee,
        "optimizer_evaluated": bellman.candidates_evaluated,
        "optimizer_infeasible": optimizer_infeasible,
        "optimizer_skipped_by_budget": bellman.skipped_by_budget,
        "optimizer_total_candidates": bellman.total_candidate_inputs,
        "depth_capped_max_raw": serde_json::Value::Null,
        "analytic_estimate_raw": serde_json::Value::Null,
        "monitored_account_keys": monitored_keys.iter().map(ToString::to_string).collect::<Vec<_>>()
    }))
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
