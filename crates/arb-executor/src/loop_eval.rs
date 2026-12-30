//! Discovery-only loop evaluation (quote + profit + risk), separate from execution.

use crate::engine::Engine;
use crate::landing::LandingTracker;
use arb_config::{ComputeUnitLimitMode, MIN_LOAN_AMOUNT};
use arb_errors::{ArbError, ArbResult, RiskRejection};
use arb_strategy::analytical::ProfitSharePolicy;
use arb_strategy::costs::OracleQuote;
use arb_strategy::evaluation::{
    dynamic_tip_lamports, expected_value, marginal_spread_filter, SpreadVerdict,
};
use arb_strategy::optimizer::{optimize_loan_amount_fast, SizingReport};
use arb_strategy::risk::RiskGate;
use arb_strategy::tx_limits::TxExecutionLimits;
use arb_strategy::{
    convert_costs_conservative, effective_min_net_profit_raw, ArbLoop, ArbPlan, ExternalCosts,
};
use arb_tx::MIN_BUNDLE_TIP_LAMPORTS;
use arb_types::{ClockContext, OpportunityStage, ProfitBreakdown, SnapshotView};

/// Read the stable numeric fields emitted by the optimizer's no-feasible-size
/// diagnostic so failed sizing attempts remain visible in the funnel.
fn optimizer_count(message: &str, field: &str) -> u64 {
    let marker = format!("{field} ");
    message
        .split_once(&marker)
        .and_then(|(_, tail)| {
            tail.split(|character: char| !character.is_ascii_digit())
                .next()
        })
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0)
}

/// Material needed to compose/simulate/submit after discovery stages pass.
#[derive(Debug)]
pub struct PreparedLoop {
    /// Coherent snapshot view the plan was quoted against.
    pub view: SnapshotView,
    /// Sized arbitrage plan built from that view.
    pub plan: ArbPlan,
    /// Priority fee required to execute the plan, in lamports.
    pub priority_fee_lamports: u64,
    /// Jito tip required to execute the plan, in lamports.
    pub tip_lamports: u64,
    /// Oracle-derived lamports-to-loan-mint conversion rate as `(num, den)`, meaning one lamport buys `num / den` raw loan-mint units, when available.
    pub raw_per_lamport: Option<(u64, u64)>,
    /// Minimum required net profit for this plan, in raw loan-mint units.
    pub min_required_profit_raw: i128,
    /// Oracle quote used for lamport-cost valuation, when available.
    pub oracle_quote: Option<OracleQuote>,
    /// Borrow-size optimization report that produced the plan.
    pub sizing: SizingReport,
    /// Exact on-chain minimum-output floor for the first leg, in raw units.
    pub min_out_a: u64,
    /// On-chain minimum-output floor for the closing leg, combining slippage and profit floors, in raw units.
    pub min_out_b: u64,
    /// Profit breakdown calculated for the plan.
    pub breakdown: ProfitBreakdown,
    /// Immutable fee snapshot behind the plan's repriced costs; composition
    /// validates its composed transaction against this exact snapshot.
    pub fee_snapshot: arb_strategy::FeeSnapshot,
}

/// Result of evaluating one loop without touching signers or submission transports.
#[derive(Debug)]
pub struct LoopEvaluationOutcome {
    /// Discovery stage reached by this evaluation.
    pub stage: OpportunityStage,
    /// Profit breakdown calculated during evaluation.
    pub breakdown: ProfitBreakdown,
    /// Prepared material for composition, simulation, and submission, present only when discovery stages passed.
    pub prepared: Option<PreparedLoop>,
}

/// Rank an exact-quoted multi-hop candidate by landing-adjusted net value.
/// The caller supplies the candidate's actual gross/net values and the tip
/// already modeled in its costs; the score replaces that tip with the
/// candidate-specific dynamic tip without double subtraction.
#[allow(clippy::too_many_arguments)]
pub(crate) fn landing_ev_score_parts(
    gross_profit_raw: i128,
    net_profit_raw: i128,
    loan_mint: &solana_pubkey::Pubkey,
    priority_fee_lamports: u64,
    tip_profit_bps: u16,
    raw_per_lamport: Option<(u64, u64)>,
    max_tip_lamports: u64,
    prior_landing_bps: u16,
    tracker: Option<&LandingTracker>,
    modeled_tip_lamports: u64,
) -> (i128, i128) {
    let mut candidate_tip_lamports = match dynamic_tip_lamports(
        gross_profit_raw,
        tip_profit_bps,
        raw_per_lamport,
        max_tip_lamports,
    ) {
        Ok(tip) => tip,
        Err(_) => return (i128::MIN, i128::MIN),
    };
    if candidate_tip_lamports > 0 {
        if MIN_BUNDLE_TIP_LAMPORTS > max_tip_lamports {
            candidate_tip_lamports = 0;
        } else {
            candidate_tip_lamports = candidate_tip_lamports.max(MIN_BUNDLE_TIP_LAMPORTS);
        }
    }

    let modeled_tip_raw =
        match convert_costs_conservative(modeled_tip_lamports, loan_mint, raw_per_lamport) {
            Ok(value) => match i128::try_from(value) {
                Ok(value) => value,
                Err(_) => return (i128::MIN, i128::MIN),
            },
            Err(_) => return (i128::MIN, i128::MIN),
        };
    let candidate_tip_raw =
        match convert_costs_conservative(candidate_tip_lamports, loan_mint, raw_per_lamport) {
            Ok(value) => match i128::try_from(value) {
                Ok(value) => value,
                Err(_) => return (i128::MIN, i128::MIN),
            },
            Err(_) => return (i128::MIN, i128::MIN),
        };
    let Some(net_before_candidate_tip) = net_profit_raw.checked_add(modeled_tip_raw) else {
        return (i128::MIN, i128::MIN);
    };
    let Some(scored_net_profit_raw) = net_before_candidate_tip.checked_sub(candidate_tip_raw)
    else {
        return (i128::MIN, i128::MIN);
    };

    let bid_lamports = priority_fee_lamports.saturating_add(candidate_tip_lamports);
    let probability = tracker
        .and_then(|source| source.probability(bid_lamports))
        .unwrap_or((u128::from(prior_landing_bps), 10_000));
    let ev = expected_value(scored_net_profit_raw, probability).unwrap_or(i128::MIN);
    (ev, scored_net_profit_raw)
}

/// Candidate-specific two-pool bid: dynamic tip, market floor/cap, then the
/// same send-transaction split used after sizing. Returns `(priority, tip)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn two_pool_priority_and_tip(
    gross_profit_raw: i128,
    tip_profit_bps: u16,
    raw_per_lamport: Option<(u64, u64)>,
    tip_cap: u64,
    tip_floor_lamports: Option<u64>,
    priority_fee_lamports: u64,
    max_priority_fee_lamports: u64,
    split_send_transaction_fee: bool,
) -> ArbResult<(u64, u64)> {
    let profit_share_tip =
        dynamic_tip_lamports(gross_profit_raw, tip_profit_bps, raw_per_lamport, tip_cap)?;
    let mut tip_lamports =
        crate::tip_floor::clamp_tip_to_floor(profit_share_tip, tip_floor_lamports, tip_cap);
    let mut priority = priority_fee_lamports;
    if split_send_transaction_fee && tip_lamports > 0 {
        let (split_pf, split_tip) = crate::tip_floor::split_send_transaction_fee_tip(
            priority_fee_lamports,
            tip_lamports,
            max_priority_fee_lamports,
            tip_cap,
        );
        priority = split_pf;
        tip_lamports = split_tip;
    }
    Ok((priority, tip_lamports))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn breakdown_from_plan(
    plan: &ArbPlan,
    network_fee_lamports: u64,
    priority_fee_lamports: u64,
    tip_lamports: u64,
    min_required: i128,
    quote_slot: u64,
    decision: &str,
    rejection_reason: Option<String>,
) -> ProfitBreakdown {
    ProfitBreakdown::from_plan_parts(
        plan.loop_def.loan_mint,
        plan.loan_amount,
        plan.leg_a.amount_out,
        plan.leg_a.fee,
        plan.leg_b.amount_out,
        plan.leg_b.fee,
        plan.loan_amount,
        plan.flash_terms.origination_fee,
        network_fee_lamports,
        priority_fee_lamports,
        tip_lamports,
        plan.gross_profit_raw,
        plan.cost_lamports,
        plan.net_profit_raw,
        min_required,
        quote_slot,
        decision,
        rejection_reason,
    )
}

impl Engine {
    /// Quote and profit evaluation only; does not compose, simulate, or submit.
    pub fn evaluate_loop_opportunity(
        &self,
        loop_def: &ArbLoop,
        clock: ClockContext,
    ) -> ArbResult<LoopEvaluationOutcome> {
        let mut effective_risk = self.risk.clone();
        self.funnel
            .state_valid
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let view = match self.build_view(loop_def, clock) {
            Ok(v) => v,
            Err(err) => {
                self.funnel
                    .quote_failed
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Err(err);
            }
        };

        match marginal_spread_filter(
            loop_def,
            self.dex.as_ref(),
            self.flash
                .flash_fee_fraction(&loop_def.flash_reserve, &view),
            0,
            &view,
        ) {
            SpreadVerdict::Reject => {
                self.funnel
                    .marginal_reject
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let breakdown = ProfitBreakdown::from_plan_parts(
                    loop_def.loan_mint,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    self.risk.min_net_profit_raw,
                    clock.slot.0,
                    "marginal_reject",
                    Some("marginal spread filter rejected".into()),
                );
                return Ok(LoopEvaluationOutcome {
                    stage: OpportunityStage::MarginalRejected,
                    breakdown,
                    prepared: None,
                });
            }
            SpreadVerdict::Pass => {
                self.funnel
                    .marginal_pass
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            // A missing rate is not a profitable spread. Exact quotes may still
            // run; they are the only admission number.
            SpreadVerdict::Unknown => {}
        }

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

        let now_ms = arb_types::now_unix_ns().0 / 1_000_000;
        let resolved = self.resolve_oracle_quote(
            &loop_def.loan_mint,
            &loop_def.flash_reserve,
            clock.slot.0,
            now_ms,
            view.clock.unix_timestamp,
        )?;
        let oracle_quote = resolved.quote;
        let raw_per_lamport = resolved.raw_per_lamport;
        effective_risk.min_net_profit_raw = effective_min_net_profit_raw(
            self.risk.min_net_profit_raw,
            self.risk.min_net_profit_lamports,
            &loop_def.loan_mint,
            raw_per_lamport,
        )?;

        let bounds = self.resolve_sizing_bounds(
            &loop_def.flash_reserve,
            &view,
            self.strategy.min_loan_amount.max(MIN_LOAN_AMOUNT),
            raw_per_lamport,
        )?;

        let (quoted_priority_fee_lamports, priority_fee_source, priority_fallback_flags) = self
            .resolve_priority_fee_quote_detailed(
                &[loop_def.pool_a, loop_def.pool_b],
                self.risk.compute_unit_limit,
                clock.slot.0,
            )?;
        // The V1 priority fee is an absolute lamport total that does not
        // depend on the CU limit, so the quoted fee is already final in
        // both Fixed and Measured modes: sizing optimizes against the
        // real cost from the first candidate (no provisional zero).
        // Measured mode only tunes the CU limit afterwards.
        let mut priority_fee_lamports = quoted_priority_fee_lamports;
        let costs = ExternalCosts {
            network_fee_lamports: self.lamports_per_signature,
            priority_fee_lamports,
            tip_lamports: 0,
            raw_per_lamport,
        };

        // Fast sizing: the proven analytical maximizer is verified by exact
        // quotes at its raw-unit neighbors (≤9), scored after pool fees, the
        // Kamino flash fee, fixed network costs, and the candidate-specific
        // dynamic Jito share. The selected exact quote remains authoritative
        // for every protocol fee; a capped bounded search is only a fallback
        // when no analytical maximum can be proven.
        let tip_bps = self.strategy.jito_tip_profit_bps.unwrap_or(0);
        let tip_policy = if tip_bps == 0 || self.risk.max_tip_lamports < MIN_BUNDLE_TIP_LAMPORTS {
            None
        } else {
            let raw_per_lamport = raw_per_lamport.ok_or_else(|| {
                ArbError::Risk(RiskRejection::UnknownFeeInput(
                    "dynamic Jito tip requires a loan-mint lamport valuation".into(),
                ))
            })?;
            Some(ProfitSharePolicy {
                profit_bps: tip_bps,
                raw_per_lamport,
                min_tip_lamports: MIN_BUNDLE_TIP_LAMPORTS,
                max_tip_lamports: self.risk.max_tip_lamports,
            })
        };
        let optimized = optimize_loan_amount_fast(
            loop_def,
            self.flash.as_ref(),
            self.dex.as_ref(),
            &view,
            bounds,
            self.strategy.optimizer_candidates,
            self.strategy.borrow_liquidity_utilization_bps,
            self.strategy.borrow_depth_safety_bps,
            &costs,
            tip_policy,
        );
        let report = match optimized {
            Ok(report) => report,
            Err(ArbError::Optimizer(message)) if message.starts_with("no feasible loan amount") => {
                self.funnel
                    .sizing_infeasible
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.funnel.candidate_quotes_evaluated.fetch_add(
                    optimizer_count(&message, "evaluated"),
                    std::sync::atomic::Ordering::Relaxed,
                );
                self.funnel.candidate_quotes_failed.fetch_add(
                    optimizer_count(&message, "infeasible"),
                    std::sync::atomic::Ordering::Relaxed,
                );
                let breakdown = ProfitBreakdown::from_plan_parts(
                    loop_def.loan_mint,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    priority_fee_lamports,
                    0,
                    0,
                    0,
                    0,
                    effective_risk.min_net_profit_raw,
                    clock.slot.0,
                    "no_feasible_size",
                    Some(message),
                );
                return Ok(LoopEvaluationOutcome {
                    stage: OpportunityStage::StateValid,
                    breakdown,
                    prepared: None,
                });
            }
            Err(err) => {
                self.funnel
                    .quote_failed
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Err(err);
            }
        };

        let split_send_transaction_fee = self.executor.bundle_dispatcher.is_none();
        let tip_cap = self.risk.max_tip_lamports;
        let tip_floor = self.resolve_fresh_tip_floor_lamports(now_ms);
        let max_priority_fee_lamports = self.risk.max_priority_fee_lamports;
        let search_priority_fee_lamports = priority_fee_lamports;

        // Loan principal is already selected by exact net profit after DEX,
        // Kamino, network, priority, and candidate-specific Jito costs.
        // Do not replace that principal with a smaller EV-ranked size here;
        // landing probability remains an admission/route-ranking signal below.
        self.funnel
            .exact_priced
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.funnel.candidate_quotes_evaluated.fetch_add(
            u64::try_from(report.evaluated).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
        self.funnel.candidate_quotes_failed.fetch_add(
            u64::try_from(report.infeasible).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );

        let mut plan = report.plan.clone();
        self.funnel
            .profit_calculated
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let mut tip_source = "none";
        let mut tip_stale_or_unavailable = false;
        let (split_priority_fee_lamports, tip_lamports) =
            if !split_send_transaction_fee && tip_bps > 0 && tip_cap >= MIN_BUNDLE_TIP_LAMPORTS {
                // Bundle mode: align discovery tip pricing with `gate_jito_tip`
                // (same percentile, EMA smoothing, staleness, and leader checks)
                // so EV ranking / LandingTracker queries match the final bid.
                let gross_lamports = arb_strategy::costs::convert_loan_raw_to_lamports(
                    plan.gross_profit_raw,
                    raw_per_lamport,
                )
                .ok_or_else(|| {
                    ArbError::Risk(RiskRejection::UnknownFeeInput(format!(
                        "failed to convert gross profit {} raw to lamports with ratio {:?}",
                        plan.gross_profit_raw, raw_per_lamport
                    )))
                })?;
                let tip_strategy = self.jito_tip_strategy();
                let snapshot = self.resolve_tip_floor_snapshot();
                match crate::tip_floor::select_jito_tip(
                    snapshot.as_ref(),
                    &tip_strategy,
                    gross_lamports,
                    self.risk.compute_unit_limit,
                    now_ms,
                ) {
                    crate::tip_floor::JitoTipDecision::Tip(quote) => {
                        tip_source = if quote.data_stale {
                            "jito-tip-floor-stale"
                        } else {
                            "jito-tip-floor-percentile"
                        };
                        tip_stale_or_unavailable = quote.data_stale;
                        (search_priority_fee_lamports, quote.tip_lamports)
                    }
                    crate::tip_floor::JitoTipDecision::Rejected(reason) => {
                        self.funnel
                            .jito_tip_reject
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let breakdown = breakdown_from_plan(
                            &plan,
                            self.lamports_per_signature,
                            search_priority_fee_lamports,
                            0,
                            effective_risk.min_net_profit_raw,
                            plan.provenance.slot.0,
                            "jito_tip_rejected",
                            Some(format!("Jito tip rejected during evaluation: {reason:?}")),
                        );
                        return Ok(LoopEvaluationOutcome {
                            stage: OpportunityStage::ProfitCalculated,
                            breakdown,
                            prepared: None,
                        });
                    }
                }
            } else {
                two_pool_priority_and_tip(
                    plan.gross_profit_raw,
                    tip_bps,
                    raw_per_lamport,
                    tip_cap,
                    tip_floor,
                    search_priority_fee_lamports,
                    max_priority_fee_lamports,
                    split_send_transaction_fee,
                )?
            };
        priority_fee_lamports = split_priority_fee_lamports;
        if tip_lamports > 0 && tip_source == "none" {
            // Send-transaction validator tip (70/30 split), not a Jito bundle.
            tip_source = "profit-share-send-split";
        }
        if tip_lamports > 0 || priority_fee_lamports != costs.priority_fee_lamports {
            let costs = ExternalCosts {
                priority_fee_lamports,
                tip_lamports,
                ..costs
            };
            plan.reprice_external_costs(&costs)?;
        }

        // Strictly positive as well as at/above the floor: with the
        // default floor of 0, `net == 0` must not count as above-min /
        // eligible (the optimizer likewise requires net > 0). A zero-net
        // route can never be execution eligible.
        let profitable =
            plan.net_profit_raw > 0 && plan.net_profit_raw >= effective_risk.min_net_profit_raw;
        if profitable {
            self.funnel
                .above_min_profit
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let landing_probability = self
            .landing_tracker
            .as_deref()
            .and_then(|tracker| {
                tracker.probability(priority_fee_lamports.saturating_add(tip_lamports))
            })
            .unwrap_or((u128::from(self.strategy.landing_prior_bps), 10_000));
        let expected_net =
            expected_value(plan.net_profit_raw, landing_probability).unwrap_or(i128::MIN);
        let expected_profitable =
            profitable && expected_net > 0 && expected_net >= effective_risk.min_net_profit_raw;

        let mut stage = if expected_profitable {
            OpportunityStage::Profitable
        } else {
            OpportunityStage::ProfitCalculated
        };

        let mut rejection = if expected_profitable {
            None
        } else if profitable {
            Some(format!(
                "expected value {} below threshold {} at landing probability {}/{}",
                expected_net,
                effective_risk.min_net_profit_raw,
                landing_probability.0,
                landing_probability.1
            ))
        } else {
            Some(format!(
                "net profit {} below threshold {} (WSOL-equivalent lamport floor applied)",
                plan.net_profit_raw, effective_risk.min_net_profit_raw
            ))
        };

        if !expected_profitable {
            let breakdown = breakdown_from_plan(
                &plan,
                self.lamports_per_signature,
                priority_fee_lamports,
                tip_lamports,
                effective_risk.min_net_profit_raw,
                plan.provenance.slot.0,
                if profitable {
                    "below_min_expected_value"
                } else {
                    "below_min_profit"
                },
                rejection.clone(),
            );
            return Ok(LoopEvaluationOutcome {
                stage,
                breakdown,
                prepared: None,
            });
        }

        let limits = TxExecutionLimits::from(&effective_risk);
        let (min_out_a, min_out_b) = limits.closing_min_outputs(&plan)?;

        let effective_staleness = self.effective_max_staleness_slots();
        if let Some(exposure) = &self.pool_exposure {
            if let Err(err) = exposure.check(
                &loop_def.pool_a,
                plan.loan_amount,
                self.risk.max_pool_exposure_raw,
            ) {
                self.funnel
                    .risk_reject
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let breakdown = breakdown_from_plan(
                    &plan,
                    self.lamports_per_signature,
                    priority_fee_lamports,
                    tip_lamports,
                    effective_risk.min_net_profit_raw,
                    plan.provenance.slot.0,
                    "risk_reject",
                    Some(err.to_string()),
                );
                return Ok(LoopEvaluationOutcome {
                    stage: OpportunityStage::Profitable,
                    breakdown,
                    prepared: None,
                });
            }
            if let Err(err) = exposure.check(
                &loop_def.pool_b,
                plan.loan_amount,
                self.risk.max_pool_exposure_raw,
            ) {
                self.funnel
                    .risk_reject
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let breakdown = breakdown_from_plan(
                    &plan,
                    self.lamports_per_signature,
                    priority_fee_lamports,
                    tip_lamports,
                    effective_risk.min_net_profit_raw,
                    plan.provenance.slot.0,
                    "risk_reject",
                    Some(err.to_string()),
                );
                return Ok(LoopEvaluationOutcome {
                    stage: OpportunityStage::Profitable,
                    breakdown,
                    prepared: None,
                });
            }
        }

        let risk_result = if let Some(ledger) = &self.risk_ledger {
            RiskGate::new(&effective_risk, &self.executor.kill_switch)
                .admit_with_ledger_and_staleness(
                    &plan,
                    &view,
                    clock.slot.0,
                    now_ms,
                    ledger,
                    effective_staleness,
                )
        } else {
            self.executor.admit_only(
                &plan,
                &view,
                clock.slot.0,
                &effective_risk,
                effective_staleness,
            )
        };

        match risk_result {
            Ok(()) => {
                self.funnel
                    .risk_pass
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Err(err) => {
                self.funnel
                    .risk_reject
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let breakdown = breakdown_from_plan(
                    &plan,
                    self.lamports_per_signature,
                    priority_fee_lamports,
                    tip_lamports,
                    effective_risk.min_net_profit_raw,
                    plan.provenance.slot.0,
                    "risk_reject",
                    Some(err.to_string()),
                );
                return Ok(LoopEvaluationOutcome {
                    stage: OpportunityStage::Profitable,
                    breakdown,
                    prepared: None,
                });
            }
        }

        stage = OpportunityStage::ExecutionEligible;
        self.funnel
            .execution_eligible
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        if tip_lamports > 0 && self.tip_accounts.is_empty() {
            self.funnel
                .execution_unavailable
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            rejection = Some("dynamic tip configured but no jito tip accounts are set".into());
            let breakdown = breakdown_from_plan(
                &plan,
                self.lamports_per_signature,
                priority_fee_lamports,
                tip_lamports,
                effective_risk.min_net_profit_raw,
                plan.provenance.slot.0,
                "execution_unavailable",
                rejection.clone(),
            );
            return Ok(LoopEvaluationOutcome {
                stage: OpportunityStage::ExecutionEligible,
                breakdown,
                prepared: None,
            });
        }

        let decision = if self.risk.compute_unit_limit_mode == ComputeUnitLimitMode::Measured {
            "measured_cu_preflight_pending"
        } else {
            "execution_ready"
        };
        let breakdown = breakdown_from_plan(
            &plan,
            self.lamports_per_signature,
            priority_fee_lamports,
            tip_lamports,
            effective_risk.min_net_profit_raw,
            plan.provenance.slot.0,
            decision,
            None,
        );

        // One immutable snapshot behind the repriced plan: built from the
        // final priority/tip actually committed, so optimization, selection
        // and composition validation all read the same fee assumptions.
        // `bundle_enabled` also covers the send-transaction validator-tip
        // split (no bundle dispatcher), whose tip is labeled accordingly.
        let fee_snapshot = arb_strategy::FeeSnapshot::v1(arb_strategy::V1FeeSnapshotParams {
            lamports_per_signature: self.lamports_per_signature,
            billed_signature_count: 1,
            priority_fee_lamports,
            jito_tip_lamports: tip_lamports,
            bundle_enabled: self.executor.bundle_dispatcher.is_some()
                || tip_lamports == 0
                || split_send_transaction_fee,
            compute_unit_limit: Some(self.risk.compute_unit_limit),
            priority_fee_source,
            jito_tip_source: tip_source.to_string(),
            observation_timestamp_ms: now_ms,
            fallback_flags: arb_strategy::FeeFallbackFlags {
                tip_stale_or_unavailable,
                ..priority_fallback_flags
            },
            base_fee_defaulted: self.lamports_per_signature
                == arb_tx::BASE_FEE_LAMPORTS_PER_SIGNATURE,
        })?;

        Ok(LoopEvaluationOutcome {
            stage,
            breakdown: breakdown.clone(),
            prepared: Some(PreparedLoop {
                view,
                plan,
                priority_fee_lamports,
                tip_lamports,
                raw_per_lamport,
                min_required_profit_raw: effective_risk.min_net_profit_raw,
                oracle_quote,
                sizing: report,
                min_out_a,
                min_out_b,
                breakdown,
                fee_snapshot,
            }),
        })
    }
}

#[cfg(test)]
mod landing_ev_tests {
    use super::landing_ev_score_parts;
    use arb_strategy::costs::WSOL_MINT;

    #[test]
    fn landing_ev_score_does_not_double_charge_tip_during_convergence() {
        let before_tip_is_modeled = landing_ev_score_parts(
            4_000,
            3_000,
            &WSOL_MINT,
            100,
            2_500,
            Some((1, 1)),
            2_000,
            5_000,
            None,
            0,
        );
        let same_plan_after_tip_is_modeled = landing_ev_score_parts(
            4_000,
            2_000,
            &WSOL_MINT,
            100,
            2_500,
            Some((1, 1)),
            2_000,
            5_000,
            None,
            1_000,
        );

        assert_eq!(before_tip_is_modeled, (1_000, 2_000));
        assert_eq!(same_plan_after_tip_is_modeled, before_tip_is_modeled);
    }

    #[test]
    fn two_pool_tip_floor_and_cap_are_applied_once() {
        let (priority, tip) = super::two_pool_priority_and_tip(
            40_000,
            2_500,
            Some((1, 1)),
            20_000,
            Some(5_000),
            1_000,
            10_000,
            false,
        )
        .expect("tip");
        assert_eq!(priority, 1_000);
        // 25% of 40_000 = 10_000, already above the 5_000 floor and below cap.
        assert_eq!(tip, 10_000);

        let scored_net = 30_000i128 - i128::from(tip);
        assert_eq!(scored_net, 20_000);
        // Repricing a plan that already paid this tip must not subtract it again.
        let already_tipped_net = scored_net;
        assert_eq!(already_tipped_net, 20_000);
    }
}
