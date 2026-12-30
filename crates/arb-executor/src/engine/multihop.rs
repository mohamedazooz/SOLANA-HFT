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
use arb_math::{mul_div_ceil, U1024, U512};
use arb_protocol_interface::{DexAdapter, DiscoveredKeys, PoolMechanism};
use arb_strategy::evaluation::dynamic_tip_lamports;
use arb_strategy::evaluation::SpreadVerdict;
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

const SPL_TOKEN_PROGRAM_ID: solana_pubkey::Pubkey =
    solana_pubkey::Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
const TOKEN_2022_PROGRAM_ID: solana_pubkey::Pubkey =
    solana_pubkey::Pubkey::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
const TOKEN_2022_BASE_MINT_LEN: usize = 82;
const TOKEN_2022_TLV_START: usize = 166;
const TOKEN_2022_MINT_ACCOUNT_TYPE: u8 = 1;
const TOKEN_2022_EXT_TRANSFER_FEE_CONFIG: u16 = 1;
const TRANSFER_FEE_CONFIG_LEN: usize = 108;

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

/// Read `(transfer_fee_basis_points, maximum_fee)` for `mint` at `view.clock.epoch`
/// without allocating. Returns `None` when the mint's fee state cannot be proved
/// (e.g. missing from `view` or malformed Token-2022 TLV), so callers fail open
/// to exact quotes instead of falsely rejecting.
fn token2022_transfer_fee_schedule(
    mint: &solana_pubkey::Pubkey,
    view: &SnapshotView,
    dex: &dyn DexAdapter,
    pool: &solana_pubkey::Pubkey,
) -> Option<(u16, u64)> {
    let Some(snap) = view.get(mint) else {
        return dex
            .mint_identity(pool, view, mint)
            .ok()
            .filter(|id| id.token_program == SPL_TOKEN_PROGRAM_ID)
            .map(|_| (0, 0));
    };
    if snap.owner == SPL_TOKEN_PROGRAM_ID {
        return Some((0, 0));
    }
    if snap.owner != TOKEN_2022_PROGRAM_ID {
        return None;
    }
    let data = &snap.data;
    if data.len() == TOKEN_2022_BASE_MINT_LEN {
        return Some((0, 0));
    }
    if data.len() < TOKEN_2022_TLV_START
        || *data.get(TOKEN_2022_TLV_START - 1)? != TOKEN_2022_MINT_ACCOUNT_TYPE
    {
        return None;
    }
    let mut pos = TOKEN_2022_TLV_START;
    while pos + 4 <= data.len() {
        let ext_type = u16::from_le_bytes([data[pos], data[pos + 1]]);
        let ext_len = usize::from(u16::from_le_bytes([data[pos + 2], data[pos + 3]]));
        pos += 4;
        if ext_type == 0 {
            break;
        }
        let end = pos.checked_add(ext_len)?;
        if end > data.len() {
            return None;
        }
        if ext_type == TOKEN_2022_EXT_TRANSFER_FEE_CONFIG {
            if ext_len != TRANSFER_FEE_CONFIG_LEN {
                return None;
            }
            let cfg = &data[pos..end];
            let older_max = u64::from_le_bytes(cfg[80..88].try_into().ok()?);
            let older_bps = u16::from_le_bytes(cfg[88..90].try_into().ok()?);
            let newer_epoch = u64::from_le_bytes(cfg[90..98].try_into().ok()?);
            let newer_max = u64::from_le_bytes(cfg[98..106].try_into().ok()?);
            let newer_bps = u16::from_le_bytes(cfg[106..108].try_into().ok()?);
            return Some(if view.clock.epoch >= newer_epoch {
                (newer_bps, newer_max)
            } else {
                (older_bps, older_max)
            });
        }
        pos = end;
    }
    Some((0, 0))
}

fn apply_transfer_fee_upper_bound(
    num: &mut U512,
    den: &mut U512,
    mint: &solana_pubkey::Pubkey,
    max_amt_upper: Option<u128>,
    view: &SnapshotView,
    dex: &dyn DexAdapter,
    pool: &solana_pubkey::Pubkey,
) -> Option<SpreadVerdict> {
    let Some((bps, max_fee)) = token2022_transfer_fee_schedule(mint, view, dex, pool) else {
        return Some(SpreadVerdict::Unknown);
    };
    if bps == 0 || max_fee == 0 {
        return None;
    }
    let Some(amt) = max_amt_upper else {
        // Upper bound overflowed u128; avoid discounting by bps when max_fee
        // might cap the fee below bps.
        return None;
    };
    if amt == 0 {
        return Some(SpreadVerdict::Reject);
    }
    let max_fee_u128 = u128::from(max_fee);
    let Ok(uncapped_fee) = mul_div_ceil(amt, u128::from(bps), 10_000) else {
        return Some(SpreadVerdict::Unknown);
    };
    let (keep_num, keep_den) = if uncapped_fee <= max_fee_u128 {
        if bps >= 10_000 {
            return Some(SpreadVerdict::Reject);
        }
        (10_000u128 - u128::from(bps), 10_000u128)
    } else if max_fee_u128 >= amt {
        return Some(SpreadVerdict::Reject);
    } else {
        (amt - max_fee_u128, amt)
    };
    let g = gcd_u128(keep_num, keep_den);
    let Some(next_num) = num.checked_mul_u128(keep_num / g) else {
        return Some(SpreadVerdict::Unknown);
    };
    let Some(next_den) = den.checked_mul_u128(keep_den / g) else {
        return Some(SpreadVerdict::Unknown);
    };
    *num = next_num;
    *den = next_den;
    None
}

impl Engine {
    /// Fast checked integer spot-rate marginal filter for multi-hop routes
    /// (after Kamino borrow fee, pool spot/first-step rates, and Token-2022
    /// transfer fees). Returns `Reject` only when even the upper-bound marginal
    /// product cannot clear `1 + f_flash`.
    fn multi_hop_spot_marginal_verdict(
        &self,
        route: &MultiHopRoute,
        view: &SnapshotView,
        max_loan_amount: u64,
    ) -> SpreadVerdict {
        if route.hops.len() < 2 || route.hops.len() > MAX_ROUTE_HOPS || max_loan_amount == 0 {
            return SpreadVerdict::Unknown;
        }
        let (ffn, ffd) = match self.flash.flash_fee_fraction(&route.flash_reserve, view) {
            Some((n, d)) if d > 0 => (u128::from(n), u128::from(d)),
            _ => return SpreadVerdict::Unknown,
        };
        if ffn >= ffd {
            return SpreadVerdict::Reject;
        }

        let mut num = U512::ONE;
        let mut den = U512::ONE;
        let mut max_amt_upper = Some(u128::from(max_loan_amount));

        for hop in &route.hops {
            if let Some(early) = apply_transfer_fee_upper_bound(
                &mut num,
                &mut den,
                &hop.direction.input_mint,
                max_amt_upper,
                view,
                self.dex.as_ref(),
                &hop.pool,
            ) {
                return early;
            }
            let Some(depth) = self
                .dex
                .depth_profile(&hop.pool, view, hop.direction.swap_for_y)
            else {
                return SpreadVerdict::Unknown;
            };
            let Some((rate_num, rate_den)) = depth.rate() else {
                return SpreadVerdict::Unknown;
            };
            let g = gcd_u128(rate_num, rate_den);
            let Some(scaled_num) = num.checked_mul_u128(rate_num / g) else {
                return SpreadVerdict::Unknown;
            };
            let Some(scaled_den) = den.checked_mul_u128(rate_den / g) else {
                return SpreadVerdict::Unknown;
            };
            num = scaled_num;
            den = scaled_den;

            if self.dex.mechanism(&hop.pool, view) == PoolMechanism::ConcentratedTick {
                let Some(up) = 10_000u128
                    .checked_add(u128::from(depth.step_bps))
                    .and_then(|v| v.checked_add(1))
                else {
                    return SpreadVerdict::Unknown;
                };
                let g_up = gcd_u128(up, 10_000);
                let Some(w_num) = num.checked_mul_u128(up / g_up) else {
                    return SpreadVerdict::Unknown;
                };
                let Some(w_den) = den.checked_mul_u128(10_000 / g_up) else {
                    return SpreadVerdict::Unknown;
                };
                num = w_num;
                den = w_den;
            }

            max_amt_upper = num
                .checked_mul_u128(u128::from(max_loan_amount))
                .and_then(|prod| U1024::from_u512(prod).div_floor_u512(den))
                .and_then(|q| q.try_to_u128())
                .and_then(|v| v.checked_add(1));

            if let Some(early) = apply_transfer_fee_upper_bound(
                &mut num,
                &mut den,
                &hop.direction.output_mint,
                max_amt_upper,
                view,
                self.dex.as_ref(),
                &hop.pool,
            ) {
                return early;
            }
        }

        let Some(fee_sum) = ffd.checked_add(ffn) else {
            return SpreadVerdict::Unknown;
        };
        let lhs = num.checked_mul_u128(ffd);
        let rhs = den.checked_mul_u128(fee_sum);
        match (lhs, rhs) {
            (Some(l), Some(r)) if l > r => SpreadVerdict::Pass,
            (Some(_), Some(_)) => SpreadVerdict::Reject,
            _ => SpreadVerdict::Unknown,
        }
    }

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
            if self.multi_hop_spot_marginal_verdict(route, &view, bounds.max_loan_amount)
                == SpreadVerdict::Reject
            {
                self.funnel
                    .multi_hop_marginal_reject
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::debug!(
                    loan_mint = %route.loan_mint,
                    flash_reserve = %route.flash_reserve,
                    hops = route.hops.len(),
                    slot = clock.slot.0,
                    "multi-hop route rejected by fast marginal prefilter before sizing"
                );
                continue;
            }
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
        let traversed_aux_counts: Vec<usize> = plan
            .legs
            .iter()
            .map(|leg| leg.traversed_aux_accounts.len())
            .collect();
        let (mut sealed, mut execution_risk, mut measured_simulation) = self.seal_for_execution(
            &accounts.user,
            &composed,
            &mut budget,
            blockhash.hash,
            &constraints,
            self.effective_max_staleness_slots(),
            &traversed_aux_counts,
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

        let fallback_built = if self.executor.bundle_dispatcher.is_some() && tip.is_some() {
            let fallback_fee_snapshot = fee_snapshot.with_jito_tip(0, "tip-free-rpc-fallback");
            let fallback_costs = fallback_fee_snapshot.to_external_costs(raw_per_lamport);
            let mut fallback_plan = plan.clone();
            fallback_plan.reprice_external_costs(&fallback_costs)?;
            let fb_min_amounts_out = limits.multi_hop_min_outputs(&fallback_plan)?;
            let fb_composed = compose_multi_hop_flash_arb(
                self.flash.as_ref(),
                self.dex.as_ref(),
                &view,
                &fallback_plan,
                accounts,
                &constraints,
                priority_fee_lamports,
                None,
                &fb_min_amounts_out,
                ComposeOptions {
                    lamports_per_signature: self.lamports_per_signature,
                    max_lamports_per_signature: self.max_lamports_per_signature,
                    dont_front_account: None,
                },
            )?;
            arb_tx::validate_fee_snapshot(
                &fallback_fee_snapshot,
                &fb_composed,
                &accounts.user,
                self.lamports_per_signature,
                self.max_lamports_per_signature,
            )?;
            let fb_sealed = seal_message_v1(
                &accounts.user,
                &fb_composed.instructions,
                &budget,
                blockhash.hash,
                &constraints,
            )?;
            Some((fb_composed, fb_sealed))
        } else {
            None
        };
        let fallback_envelope = fallback_built
            .as_ref()
            .map(|(c, s)| crate::FallbackEnvelope {
                composed: c,
                sealed: s,
            });
        let pool_statuses = self.pool_verification_statuses(&unique_pools, &view);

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
            fallback_envelope,
            &pool_statuses,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExecutionPolicy, Executor, SimulationReport, Simulator};
    use arb_config::{AppMode, RiskConfig, StrategyConfig};
    use arb_ingestion::AccountUpdate;
    use arb_protocol_interface::{
        FlashLoanSource, FlashLoanTerms, MintIdentity, PoolDepth, ProtocolQuote,
    };
    use arb_state::AccountStore;
    use arb_strategy::graph::RouteHop;
    use arb_strategy::risk::KillSwitch;
    use arb_strategy::LegDirection;
    use arb_types::{ProviderId, QuoteProvenance, Slot, SwapForY, TokenPair, UnixTimestampNs};
    use solana_instruction::Instruction;
    use solana_pubkey::Pubkey;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const SLOT: u64 = 200;

    fn clock() -> ClockContext {
        ClockContext {
            slot: Slot(SLOT),
            epoch: 5,
            unix_timestamp: 1_800_000_000,
        }
    }

    fn classic_mint_bytes() -> Vec<u8> {
        let mut data = vec![0u8; 82];
        data[36..44].copy_from_slice(&1_000_000_000_000u64.to_le_bytes());
        data[44] = 6;
        data[45] = 1;
        data
    }

    fn token2022_mint_with_fee_bytes(bps: u16, max_fee: u64) -> Vec<u8> {
        let mut data = classic_mint_bytes();
        data.resize(165, 0);
        data.push(1); // AccountType::Mint
        data.extend_from_slice(&1u16.to_le_bytes()); // TransferFeeConfig
        data.extend_from_slice(&108u16.to_le_bytes());
        let mut cfg = vec![0u8; 90];
        cfg.extend_from_slice(&0u64.to_le_bytes()); // newer_transfer_fee.epoch
        cfg.extend_from_slice(&max_fee.to_le_bytes());
        cfg.extend_from_slice(&bps.to_le_bytes());
        data.extend_from_slice(&cfg);
        data
    }

    struct MockMultiHopDex {
        program: Pubkey,
        pools: HashMap<Pubkey, (TokenPair, (u128, u128))>,
        quote_calls: Arc<AtomicUsize>,
    }

    impl DexAdapter for MockMultiHopDex {
        fn program_id(&self) -> Pubkey {
            self.program
        }

        fn mechanism(&self, _pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
            PoolMechanism::ConstantProduct
        }

        fn pool_mints(&self, pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
            self.pools
                .get(pool)
                .map(|(pair, _)| *pair)
                .ok_or_else(|| ArbError::Routing("unknown pool".into()))
        }

        fn mint_identity(
            &self,
            _pool: &Pubkey,
            view: &SnapshotView,
            mint: &Pubkey,
        ) -> ArbResult<MintIdentity> {
            let token_program = view
                .get(mint)
                .map(|s| s.owner)
                .unwrap_or(SPL_TOKEN_PROGRAM_ID);
            Ok(MintIdentity {
                token_program,
                decimals: 6,
            })
        }

        fn discover_account_keys(
            &self,
            pool: &Pubkey,
            _bootstrap: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> ArbResult<DiscoveredKeys> {
            let (pair, _) = self
                .pools
                .get(pool)
                .ok_or_else(|| ArbError::Routing("unknown pool".into()))?;
            Ok(DiscoveredKeys {
                required: vec![*pool, pair.x, pair.y],
                optional: Vec::new(),
            })
        }

        fn quote_exact_in(
            &self,
            pool: &Pubkey,
            view: &SnapshotView,
            amount_in: u64,
            swap_for_y: SwapForY,
        ) -> ArbResult<ProtocolQuote> {
            self.quote_calls.fetch_add(1, Ordering::SeqCst);
            let (_, (rn, rd)) = self
                .pools
                .get(pool)
                .ok_or_else(|| ArbError::Routing("unknown pool".into()))?;
            let out = u64::try_from(u128::from(amount_in) * *rn / *rd).unwrap_or(0);
            Ok(ProtocolQuote {
                amount_out: out.max(1),
                consumed_input: amount_in,
                fee: 0,
                fee_mint: Pubkey::default(),
                protocol_fee: 0,
                creator_fee: 0,
                creator_fee_mint: Pubkey::default(),
                creator_fee_on_output: false,
                input_transfer_fee: 0,
                output_transfer_fee: 0,
                execution_price_x64: None,
                spot_price_x64: None,
                price_impact_bps: Some(0),
                next_initialized_tick: None,
                swap_for_y,
                end_bin: None,
                traversed_aux_accounts: Vec::new(),
                required_accounts: Vec::new(),
                provenance: QuoteProvenance {
                    slot: view.clock.slot,
                    provider: ProviderId::new("mock"),
                    account_digests: Vec::new(),
                    computed_at_ns: UnixTimestampNs(0),
                },
            })
        }

        fn depth_profile(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> Option<PoolDepth> {
            self.pools.get(pool).map(|(_, rate)| PoolDepth {
                absorbable_input: 1_000_000_000,
                marginal_rate: *rate,
                first_step_depth: 1_000_000,
                step_bps: 10,
            })
        }

        fn build_swap_instruction(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _quote: &ProtocolQuote,
            _min_amount_out: u64,
            _user: &Pubkey,
            _user_token_in: &Pubkey,
            _user_token_out: &Pubkey,
        ) -> ArbResult<Instruction> {
            unimplemented!("prefilter test never builds instructions")
        }
    }

    struct MockFlash {
        program: Pubkey,
        mint: Pubkey,
        fee_fraction: (u64, u64),
        max_amount: u64,
    }

    impl FlashLoanSource for MockFlash {
        fn program_id(&self) -> Pubkey {
            self.program
        }

        fn flash_loan_terms(
            &self,
            reserve: &Pubkey,
            view: &SnapshotView,
            amount: u64,
        ) -> ArbResult<FlashLoanTerms> {
            let fee = u64::try_from(
                u128::from(amount) * u128::from(self.fee_fraction.0)
                    / u128::from(self.fee_fraction.1),
            )
            .unwrap_or(0);
            Ok(FlashLoanTerms {
                principal: amount,
                repay_amount: amount,
                origination_fee: fee,
                mint: self.mint,
                required_accounts: vec![*reserve],
                provenance: QuoteProvenance {
                    slot: view.clock.slot,
                    provider: ProviderId::new("mock-flash"),
                    account_digests: Vec::new(),
                    computed_at_ns: UnixTimestampNs(0),
                },
            })
        }

        fn build_flash_instructions(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
            _terms: &FlashLoanTerms,
            _user: &Pubkey,
            _user_destination_liquidity: &Pubkey,
            _repay_source_liquidity: &Pubkey,
            _borrow_instruction_index: u8,
        ) -> ArbResult<(Instruction, Instruction)> {
            unimplemented!("prefilter test never builds instructions")
        }

        fn required_accounts(
            &self,
            reserve: &Pubkey,
            _view: &SnapshotView,
        ) -> ArbResult<Vec<Pubkey>> {
            Ok(vec![*reserve])
        }

        fn flash_fee_fraction(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
        ) -> Option<(u64, u64)> {
            Some(self.fee_fraction)
        }

        fn flash_loan_max_amount(&self, _reserve: &Pubkey, _view: &SnapshotView) -> Option<u64> {
            Some(self.max_amount)
        }
    }

    struct NoopSimulator;
    impl Simulator for NoopSimulator {
        fn simulate(&self, _sealed: &arb_tx::SealedV1) -> ArbResult<SimulationReport> {
            Ok(SimulationReport {
                units_consumed: 100_000,
                logs: Vec::new(),
            })
        }
    }

    #[test]
    fn select_best_multi_hop_route_prefilter_rejects_losing_3hop_before_sizing() {
        let dex_program = Pubkey::new_unique();
        let flash_program = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let loan_mint = Pubkey::new_unique();
        let mid_a = Pubkey::new_unique();
        let mid_b_taxed = Pubkey::new_unique();
        let mid_c_clean = Pubkey::new_unique();

        // Losing 3-hop route #1: raw spot product = (101/100) * (100/100) * (100/100) = 1.01,
        // but mid_b_taxed carries a 200 bps Token-2022 transfer fee on BOTH hop 2 out and hop 3 in,
        // plus 10 bps flash fee -> net marginal product < 1.0.
        let p1 = Pubkey::new_unique();
        let p2 = Pubkey::new_unique();
        let p3 = Pubkey::new_unique();

        // Winning 3-hop route #2: clean SPL mints, spot product = (120/100) * (100/100) * (100/100) = 1.20.
        let w1 = Pubkey::new_unique();
        let w2 = Pubkey::new_unique();
        let w3 = Pubkey::new_unique();

        let store = AccountStore::new();
        let put = |key: Pubkey, owner: Pubkey, data: Vec<u8>| {
            store
                .apply(AccountUpdate {
                    pubkey: key,
                    owner,
                    data: Arc::from(data),
                    slot: SLOT,
                    write_version: 1,
                    provider: ProviderId::new("test"),
                    received_at_ns: UnixTimestampNs(0),
                })
                .expect("apply account");
        };
        put(reserve, flash_program, vec![0u8; 64]);
        put(loan_mint, SPL_TOKEN_PROGRAM_ID, classic_mint_bytes());
        put(mid_a, SPL_TOKEN_PROGRAM_ID, classic_mint_bytes());
        put(mid_c_clean, SPL_TOKEN_PROGRAM_ID, classic_mint_bytes());
        put(
            mid_b_taxed,
            TOKEN_2022_PROGRAM_ID,
            token2022_mint_with_fee_bytes(200, 1_000_000_000),
        );
        for pool in [p1, p2, p3, w1, w2, w3] {
            put(pool, dex_program, vec![0u8; 64]);
        }

        let quote_calls = Arc::new(AtomicUsize::new(0));
        let mut pools = HashMap::new();
        pools.insert(
            p1,
            (
                TokenPair {
                    x: loan_mint,
                    y: mid_a,
                },
                (101, 100),
            ),
        );
        pools.insert(
            p2,
            (
                TokenPair {
                    x: mid_a,
                    y: mid_b_taxed,
                },
                (100, 100),
            ),
        );
        pools.insert(
            p3,
            (
                TokenPair {
                    x: mid_b_taxed,
                    y: loan_mint,
                },
                (100, 100),
            ),
        );
        pools.insert(
            w1,
            (
                TokenPair {
                    x: loan_mint,
                    y: mid_a,
                },
                (120, 100),
            ),
        );
        pools.insert(
            w2,
            (
                TokenPair {
                    x: mid_a,
                    y: mid_c_clean,
                },
                (100, 100),
            ),
        );
        pools.insert(
            w3,
            (
                TokenPair {
                    x: mid_c_clean,
                    y: loan_mint,
                },
                (100, 100),
            ),
        );

        let dex: Arc<dyn DexAdapter> = Arc::new(MockMultiHopDex {
            program: dex_program,
            pools,
            quote_calls: Arc::clone(&quote_calls),
        });
        let flash: Arc<dyn FlashLoanSource> = Arc::new(MockFlash {
            program: flash_program,
            mint: loan_mint,
            fee_fraction: (1, 1_000), // 10 bps Kamino borrow fee
            max_amount: 1_000_000,
        });
        let risk = RiskConfig {
            compute_unit_limit_mode: ComputeUnitLimitMode::Fixed,
            max_notional_raw: 1_000_000,
            min_net_profit_raw: 1,
            ..RiskConfig::default()
        };
        let strategy = StrategyConfig {
            loan_mint_raw_per_lamport: Some((1, 1)),
            min_loan_amount: 1_000,
            ..StrategyConfig::default()
        };
        let executor = Executor::new(
            ExecutionPolicy {
                app_mode: AppMode::Shadow,
                enable_live_submit: false,
                cluster_is_mainnet_beta: false,
            },
            Box::new(NoopSimulator),
            None,
            KillSwitch::new(),
        );
        let engine = Engine::new(
            dex,
            flash,
            Arc::new(store),
            risk,
            strategy,
            executor,
            vec![],
        );

        let losing_route = MultiHopRoute {
            flash_reserve: reserve,
            loan_mint,
            hops: vec![
                RouteHop {
                    pool: p1,
                    direction: LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: loan_mint,
                        output_mint: mid_a,
                    },
                },
                RouteHop {
                    pool: p2,
                    direction: LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: mid_a,
                        output_mint: mid_b_taxed,
                    },
                },
                RouteHop {
                    pool: p3,
                    direction: LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: mid_b_taxed,
                        output_mint: loan_mint,
                    },
                },
            ],
        };

        // Losing 3-hop route alone is rejected by prefilter with zero exact quotes.
        let none_selected = engine
            .select_best_multi_hop_route(std::slice::from_ref(&losing_route), clock())
            .expect("selection succeeds");
        assert!(none_selected.is_none());
        assert_eq!(
            quote_calls.load(Ordering::SeqCst),
            0,
            "prefilter must reject losing 3-hop route before exact sizing quotes"
        );
        assert_eq!(engine.funnel_snapshot().multi_hop_marginal_reject, 1);

        // When paired with a profitable 3-hop route, only the profitable route enters sizing.
        engine.reset_discovery_funnel();
        let winning_route = MultiHopRoute {
            flash_reserve: reserve,
            loan_mint,
            hops: vec![
                RouteHop {
                    pool: w1,
                    direction: LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: loan_mint,
                        output_mint: mid_a,
                    },
                },
                RouteHop {
                    pool: w2,
                    direction: LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: mid_a,
                        output_mint: mid_c_clean,
                    },
                },
                RouteHop {
                    pool: w3,
                    direction: LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: mid_c_clean,
                        output_mint: loan_mint,
                    },
                },
            ],
        };
        let selected = engine
            .select_best_multi_hop_route(&[losing_route, winning_route.clone()], clock())
            .expect("selection succeeds")
            .expect("winning route selected");
        assert_eq!(selected, winning_route);
        let snap = engine.funnel_snapshot();
        assert_eq!(snap.multi_hop_marginal_reject, 1);
        assert_eq!(snap.multi_hop_selected, 1);
        assert!(quote_calls.load(Ordering::SeqCst) > 0);
    }
}
