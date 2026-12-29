use super::*;

/// Phase 3 measurement probe: re-quotes live candidates through the exact
/// scan path, then builds the full flash-arb v1 transaction for the best plan
/// (positive or not) and simulates it via `simulateTransaction` with
/// `sigVerify:false, replaceRecentBlockhash:true`. Read-only by construction:
/// only a public payer key is consumed, nothing is ever signed or submitted,
/// and `units_consumed` plus the raw simulation failure are reported as-is.
pub fn run_cu_probe() -> Result<(), Box<dyn Error>> {
    load_dotenv()?;
    let cluster = std::env::var("SOLANA_CLUSTER").unwrap_or_else(|_| "devnet".into());
    if cluster != "mainnet-beta" && cluster != "devnet" {
        return Err(
            format!("unsupported SOLANA_CLUSTER={cluster}; use mainnet-beta or devnet").into(),
        );
    }
    let rpc_urls = if cluster == "devnet" {
        env_urls_or_default(
            "DEVNET_RPC_HTTP_URL",
            &["DEVNET_RPC_HTTP_FALLBACK_URLS"],
            "https://api.devnet.solana.com",
        )
    } else {
        env_urls(
            "RPC_HTTP_URL",
            &[
                "RPC_HTTP_FALLBACK_URLS",
                "SOLANA_RPC_PRIMARY",
                "SOLANA_RPC_URL",
                "SOLANA_MAINNET_RPC_FALLBACK",
                "ALCHEMY_RPC_URL",
                "HELIUS_RPC_URL",
                "SOLANA_RPC_FALLBACK_URLS",
                "ONFINALITY_RPC_URL",
            ],
        )?
    };

    let (bin_take, max_bins, slot_skew) = execution_quote_depth();
    let dlmm = MeteoraDlmmAdapter::new(
        MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID,
        bin_take,
        max_bins,
        slot_skew,
    )?;
    let minimum_kamino_flash_fee_sf = configured_minimum_kamino_flash_fee_sf()?;
    let (clmm, cpmm, flash_source) = if cluster == "devnet" {
        (
            RaydiumClmmAdapter::devnet(slot_skew)?,
            RaydiumCpmmAdapter::devnet(slot_skew)?,
            KaminoKlendAdapter::devnet(slot_skew)
                .with_minimum_flash_loan_fee_sf(minimum_kamino_flash_fee_sf)?,
        )
    } else {
        (
            RaydiumClmmAdapter::new(
                RaydiumClmmAdapter::DEFAULT_PROGRAM_ID,
                configured_clmm_tick_arrays(),
                slot_skew,
            )?,
            RaydiumCpmmAdapter::mainnet(slot_skew)?,
            KaminoKlendAdapter::mainnet(slot_skew)
                .with_minimum_flash_loan_fee_sf(minimum_kamino_flash_fee_sf)?,
        )
    };
    let damm = if cluster == "devnet" {
        None
    } else {
        Some(DammV2Adapter::new(
            arb_config::pins::damm_program_id(),
            slot_skew,
            25,
        )?)
    };

    let (pools, reserves) = if cluster == "devnet" {
        let (pools, reserves, _funnel) =
            discover_devnet_inventory(&rpc_urls, &dlmm, &clmm, &cpmm, &flash_source)?;
        (pools, reserves)
    } else {
        load_inventory()?
    };
    let (best_reserve, _kamino_flash_fee_sf_distribution) =
        select_active_kamino_reserves(&rpc_urls, &reserves, &flash_source)?;
    let wsol_reserve = best_reserve
        .values()
        .filter(|reserve| reserve.mint == WSOL_MINT)
        .max_by_key(|reserve| reserve.available_liquidity)
        .map(|reserve| reserve.key);
    let candidates = build_candidates(&pools, &best_reserve, wsol_reserve);
    eprintln!(
        "cu_probe: {} two-pool candidates available",
        candidates.len()
    );

    let mut adapters: Vec<Arc<dyn DexAdapter>> = vec![
        Arc::new(dlmm.clone()),
        Arc::new(clmm.clone()),
        Arc::new(cpmm.clone()),
    ];
    if let Some(damm) = &damm {
        adapters.push(Arc::new(damm.clone()));
    }
    adapters.push(Arc::new(PumpFunAdapter::new(slot_skew)));
    let dex_router = MultiDexRouter::new(adapters)?;

    // Devnet DLMM pools are mostly empty, so probe Raydium-legged routes
    // first: pairs are ordered by how many DLMM legs they contain, then by
    // keys, keeping the walk deterministic.
    let mut probe_order: Vec<&Candidate> = candidates.iter().collect();
    probe_order.sort_by_key(|candidate| {
        let dlmm_legs = usize::from(candidate.pool_a_dex == "Meteora-DLMM")
            + usize::from(candidate.pool_b_dex == "Meteora-DLMM");
        (dlmm_legs, candidate.pool_a_dex, candidate.pool_b_dex)
    });
    let probe_limit = std::env::var("CUPROBE_MAX_CANDIDATES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(probe_order.len().min(64));
    let payer_raw =
        std::env::var("CUPROBE_PAYER").or_else(|_| std::env::var("SCAN_SIMULATION_PAYER"))?;
    if payer_raw.trim().is_empty() {
        return Err("CUPROBE_PAYER (public key only) is required".into());
    }

    let mut results = Vec::new();
    for (index, candidate) in probe_order.into_iter().take(probe_limit).enumerate() {
        eprintln!(
            "cu_probe: candidate {}/{} pool_a={} pool_b={}",
            index + 1,
            probe_limit,
            candidate.pool_a,
            candidate.pool_b
        );
        let outcome = probe_candidate_cu(
            &rpc_urls,
            candidate,
            &dex_router,
            &flash_source,
            payer_raw.trim(),
        );
        match outcome {
            Ok(report) => {
                eprintln!("cu_probe: candidate {} done", index + 1);
                results.push(report)
            }
            Err(error) => {
                eprintln!("cu_probe: candidate {} failed: {error}", index + 1);
                results.push(serde_json::json!({
                    "event": "cu_probe_candidate_error",
                    "pool_a": candidate.pool_a.to_string(),
                    "pool_b": candidate.pool_b.to_string(),
                    "loan_mint": candidate.loan_mint.to_string(),
                    "error": error.to_string(),
                }));
            }
        }
    }

    let best = results
        .iter()
        .filter_map(|report| {
            let profit = report["net_profit_raw"].as_i64()? as i128;
            Some((profit, report))
        })
        .max_by_key(|(profit, _)| *profit);
    let summary = serde_json::json!({
        "event": "cu_probe_summary",
        "cluster": cluster,
        "candidates_probed": results.len(),
        "results": results,
        "best": best.map(|(_, report)| report.clone()).unwrap_or(Value::Null),
        "transaction_submitted": false,
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

/// Quote one live candidate, size its loan, build the flash-arb v1 message
/// from a public payer key, and simulate it. The simulation result is
/// reported verbatim: `units_consumed` even when the run fails (missing ATAs
/// and liquidity failures are expected and must not be hidden).
fn probe_candidate_cu(
    urls: &[String],
    candidate: &Candidate,
    dex: &dyn DexAdapter,
    flash: &KaminoKlendAdapter,
    payer_raw: &str,
) -> Result<Value, Box<dyn Error>> {
    let mut drift_retries = 0usize;
    loop {
        match probe_candidate_cu_once(urls, candidate, dex, flash, payer_raw) {
            Ok(mut report) => {
                report["snapshot_drift_retries"] = serde_json::json!(drift_retries);
                return Ok(report);
            }
            Err(error) => {
                let reason = error.to_string();
                let snapshot_drift =
                    reason.contains("changed while discovering its quote account set");
                if snapshot_drift && drift_retries < 1 {
                    drift_retries += 1;
                    eprintln!(
                        "cu_probe snapshot drift detected; retrying account discovery ({drift_retries}/1)"
                    );
                    continue;
                }
                if snapshot_drift {
                    return Err(format!("snapshot drift retry exhausted: {reason}").into());
                }
                return Err(error);
            }
        }
    }
}

fn probe_candidate_cu_once(
    urls: &[String],
    candidate: &Candidate,
    dex: &dyn DexAdapter,
    flash: &KaminoKlendAdapter,
    payer_raw: &str,
) -> Result<Value, Box<dyn Error>> {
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

    let initial_a = dex.discover_account_keys(&candidate.pool_a, &bootstrap, direction_a)?;
    let initial_b = dex.discover_account_keys(&candidate.pool_b, &bootstrap, direction_b)?;
    let initial_flash = flash.required_accounts(&candidate.flash_reserve, &bootstrap)?;
    let first_keys = merge_discovered_keys(&base_keys, &initial_a, &initial_b, &initial_flash);
    let discovery_view = fetch_snapshot_view(urls, &first_keys)?;
    ensure_pool_unchanged(&bootstrap, &discovery_view, &candidate.pool_a)?;
    ensure_pool_unchanged(&bootstrap, &discovery_view, &candidate.pool_b)?;

    let refined_a = dex.discover_account_keys(&candidate.pool_a, &discovery_view, direction_a)?;
    let refined_b = dex.discover_account_keys(&candidate.pool_b, &discovery_view, direction_b)?;
    let refined_flash = flash.required_accounts(&candidate.flash_reserve, &discovery_view)?;
    let final_keys = merge_discovered_keys(&first_keys, &refined_a, &refined_b, &refined_flash);
    let view = fetch_snapshot_view(urls, &final_keys)?;
    ensure_pool_unchanged(&bootstrap, &view, &candidate.pool_a)?;
    ensure_pool_unchanged(&bootstrap, &view, &candidate.pool_b)?;
    view.coherent(0)?;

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
    let cost_quote = external_costs(
        urls,
        dex,
        flash,
        &view,
        &loop_def,
        candidate.mid_mint,
        candidate.wsol_reserve,
        &[candidate.pool_a, candidate.pool_b],
    )?;
    let mut costs = cost_quote.costs;
    let tip_policy = cost_quote
        .jito_tip_profit_bps
        .map(|profit_bps| {
            let raw_per_lamport = costs
                .raw_per_lamport
                .ok_or("dynamic Jito tip requires a complete loan-mint lamport valuation")?;
            Ok::<_, Box<dyn Error>>(arb_strategy::analytical::ProfitSharePolicy {
                profit_bps,
                raw_per_lamport,
                min_tip_lamports: cost_quote.min_jito_tip_lamports,
                max_tip_lamports: cost_quote.max_tip_lamports,
            })
        })
        .transpose()?;
    let sizing = optimize_loan_amount_fast(
        &loop_def,
        flash,
        dex,
        &view,
        SizingBounds {
            min_loan_amount: configured_min_loan_amount()?,
            max_loan_amount: reserve_available,
        },
        0,
        5_000,
        10_000,
        &costs,
        tip_policy,
    )
    .map_err(|error| -> Box<dyn Error> {
        format!(
            "{error}; network_cost_valuation_source={}; costs_incomplete_reasons={:?}",
            cost_quote.valuation_source,
            cost_quote.incomplete_reasons()
        )
        .into()
    })?;
    let mut plan = sizing.plan;
    let mut selected_tip_lamports = costs.tip_lamports;
    if let Some(policy) = tip_policy {
        let calculated = dynamic_tip_lamports(
            plan.gross_profit_raw,
            policy.profit_bps,
            Some(policy.raw_per_lamport),
            policy.max_tip_lamports,
        )?;
        selected_tip_lamports = if calculated == 0 {
            0
        } else {
            calculated
                .max(policy.min_tip_lamports)
                .min(policy.max_tip_lamports)
        };
        costs.tip_lamports = selected_tip_lamports;
        plan.reprice_external_costs(&costs)?;
    }

    // This dedicated CU probe intentionally excludes ATA admission/setup
    // and cleanup. It measures the raw account-load path and never signs or submits.
    let probe_payer = Pubkey::from_str(payer_raw)?;
    let probe_loan_ata = associated_token_address(&probe_payer, &plan.loop_def.loan_mint, &view)?;
    let probe_mid_ata =
        associated_token_address(&probe_payer, &plan.leg_a_direction.output_mint, &view)?;
    let probe_accounts = FlashArbAccounts {
        user: probe_payer,
        user_loan_ata: probe_loan_ata,
        user_mid_ata: probe_mid_ata,
        ata_setup_instructions: Vec::new(),
        temporary_token_accounts: Vec::new(),
    };
    let limits = simulation_limits(&plan.loop_def.loan_mint, costs.raw_per_lamport)?;
    let (min_out_a, min_out_b) = limits.closing_min_outputs(&plan)?;
    let execution_eligible = cost_quote.costs_complete
        && plan.net_profit_raw > 0
        && plan.net_profit_raw >= limits.min_net_profit_raw;
    let simulation =
        match simulate_flash_plan(urls, flash, dex, &view, &plan, &costs, &probe_accounts) {
            Ok(result) => result,
            Err(error) => serde_json::json!({
                "status": "failed",
                "reason": error.to_string(),
                "transaction_submitted": false,
            }),
        };
    Ok(serde_json::json!({
        "event": "cu_probe_candidate",
        "pool_a": candidate.pool_a.to_string(),
        "pool_a_dex": candidate.pool_a_dex,
        "pool_b": candidate.pool_b.to_string(),
        "pool_b_dex": candidate.pool_b_dex,
        "loan_mint": candidate.loan_mint.to_string(),
        "mid_mint": candidate.mid_mint.to_string(),
        "reserve_available": reserve_available.to_string(),
        "loan_amount": plan.loan_amount.to_string(),
        "quote_leg_a_consumed_input": plan.leg_a.consumed_input.to_string(),
        "quote_leg_a_amount_out": plan.leg_a.amount_out.to_string(),
        "quote_leg_b_consumed_input": plan.leg_b.consumed_input.to_string(),
        "quote_leg_b_amount_out": plan.leg_b.amount_out.to_string(),
        "min_out_a": min_out_a.to_string(),
        "min_out_b": min_out_b.to_string(),
        "gross_profit_raw": plan.gross_profit_raw,
        "snapshot_slot": view.clock.slot.0,
        "execution_eligible": execution_eligible,
        "sizing_algorithm": "bounded_exact_quotes_max_net_profit_after_fees",
        "loan_amount_quote_evaluations": sizing.evaluated,
        "loan_amount_candidate_set": sizing.total_candidates,
        "loan_amount_infeasible_candidates": sizing.infeasible,
        "loan_amount_skipped_by_budget": sizing.skipped_by_budget,
        "loan_amount_analytic_seed": sizing.analytic_estimate.map(|amount| amount.to_string()),
        "min_profitable_input": sizing.min_profitable_input.map(|amount| amount.to_string()),
        "max_profitable_input": sizing.max_profitable_input.map(|amount| amount.to_string()),
        "best_net_after_fees": sizing.best_net_after_fees.to_string(),
        "total_repayment": plan.total_repayment.to_string(),
        "net_profit_raw": plan.net_profit_raw,
        "jito_tip_lamports": selected_tip_lamports,
        "cost_lamports_total": plan.cost_lamports,
        "costs_complete": cost_quote.costs_complete,
        "cost_inputs": {
            "base_fee_lamports_configured": cost_quote.base_fee_configured,
            "priority_fee_lamports_configured": cost_quote.priority_fee_configured,
            "jito_tip_lamports_configured": cost_quote.tip_configured,
            "lamport_conversion_complete": cost_quote.conversion_complete
        },
        "costs_incomplete_reasons": cost_quote.incomplete_reasons(),
        "network_cost_valuation_source": cost_quote.valuation_source,
        "wsol_price_reserve": candidate.wsol_reserve.map(|key| key.to_string()),
        "status": classify_profit(
            plan.net_profit_raw.min(sizing.best_net_after_fees),
            cost_quote.costs_complete,
        ),
        "simulation": simulation,
    }))
}
