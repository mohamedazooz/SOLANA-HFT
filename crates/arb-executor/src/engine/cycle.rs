use super::{
    hop_quote_report, mix64, reserve_capped_sizing_bounds, CycleReport, Engine,
    ResolvedOracleQuote, RunOnceResult,
};
use crate::loop_eval::breakdown_from_plan;
use crate::loop_eval::PreparedLoop;
use crate::BlockhashContext;
use crate::ExecutionOutcome;
use arb_config::ComputeUnitLimitMode;
use arb_errors::ArbError;
use arb_errors::ArbResult;
use arb_errors::SimulationError;
use arb_strategy::costs::validate_oracle_quote;
use arb_strategy::costs::OracleQuote;
use arb_strategy::costs::PriceOracle;
use arb_strategy::costs::StaticConfigOracle;
use arb_strategy::costs::WSOL_MINT;
use arb_strategy::optimizer::SizingBounds;
use arb_strategy::tx_limits::TxExecutionLimits;
use arb_strategy::ArbLoop;
use arb_tx::compose_flash_arb_with_options;
use arb_tx::seal_message_v1;
use arb_tx::ComposeOptions;
use arb_tx::FlashArbAccounts;
use arb_tx::TipTransfer;
use arb_tx::TxConstraints;
use arb_tx::V1Budget;
use arb_tx::TX_V1_MAX_SIZE;
use arb_types::ClockContext;
use arb_types::OpportunityStage;
use arb_types::SnapshotView;
impl Engine {
    /// Run one full cycle for `loop_def` and return the outcome, or `Ok(None)`
    /// when no profitable size exists (a normal, non-error condition).
    #[allow(clippy::too_many_arguments)]
    pub fn run_once(
        &self,
        loop_def: &ArbLoop,
        clock: ClockContext,
        accounts: &FlashArbAccounts,
        blockhash: &BlockhashContext,
        block_height: u64,
    ) -> ArbResult<RunOnceResult> {
        if self.executor.kill_switch.is_engaged() {
            return Err(ArbError::Risk(arb_errors::RiskRejection::KillSwitch(
                "kill switch engaged before cycle".into(),
            )));
        }
        let mut evaluation = self.evaluate_loop_opportunity(loop_def, clock)?;
        let Some(prepared) = evaluation.prepared.take() else {
            return Ok(RunOnceResult {
                discovery: evaluation,
                report: None,
            });
        };

        let PreparedLoop {
            view,
            mut plan,
            mut priority_fee_lamports,
            tip_lamports,
            raw_per_lamport,
            min_required_profit_raw,
            oracle_quote,
            sizing: report,
            mut min_out_a,
            mut min_out_b,
            mut fee_snapshot,
            ..
        } = prepared;

        let constraints = TxConstraints {
            max_priority_fee_lamports: self.risk.max_priority_fee_lamports,
            max_tip_lamports: self.risk.max_tip_lamports,
            max_message_size: self.risk.max_message_size.min(TX_V1_MAX_SIZE),
        };
        let mut effective_risk = self.risk.clone();
        effective_risk.min_net_profit_raw = min_required_profit_raw;
        let limits = TxExecutionLimits::from(&effective_risk);
        let effective_staleness = self.effective_max_staleness_slots();

        let gated_tip_lamports = self.gate_jito_tip(
            tip_lamports,
            plan.gross_profit_raw,
            raw_per_lamport,
            limits.compute_unit_limit,
            arb_types::now_unix_ns().0 / 1_000_000,
        )?;
        // `gate_jito_tip` may raise the tip to the market floor after
        // `evaluate_loop_opportunity` already repriced and counted the
        // plan. Reprice immediately (all CU modes, not only Measured)
        // and revoke the funnel verdict if the gated tip breaks the
        // floor — otherwise execution proceeds on a stale net profit.
        if gated_tip_lamports != tip_lamports {
            // Reprice via a NEW snapshot (the evaluation snapshot is
            // immutable); profitability is re-verified below against it.
            fee_snapshot = fee_snapshot.with_jito_tip(gated_tip_lamports, "jito-tip-floor-gated");
            let gated_costs = fee_snapshot.to_external_costs(raw_per_lamport);
            plan.reprice_external_costs(&gated_costs)?;
            if plan.net_profit_raw <= 0 || plan.net_profit_raw < min_required_profit_raw {
                self.funnel.revoke_execution_eligible();
                evaluation.stage = OpportunityStage::ProfitCalculated;
                evaluation.breakdown = breakdown_from_plan(
                    &plan,
                    fee_snapshot.base_fee_lamports,
                    priority_fee_lamports,
                    gated_tip_lamports,
                    min_required_profit_raw,
                    plan.provenance.slot.0,
                    "below_min_profit_after_gated_tip_reprice",
                    Some(format!(
                        "gated-tip net profit {} below threshold {}",
                        plan.net_profit_raw, min_required_profit_raw
                    )),
                );
                return Ok(RunOnceResult {
                    discovery: evaluation,
                    report: None,
                });
            }
            (min_out_a, min_out_b) = limits.closing_min_outputs(&plan)?;
        }
        let tip_lamports = gated_tip_lamports;

        let tip = if tip_lamports > 0 {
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
        let mut composed = compose_flash_arb_with_options(
            self.flash.as_ref(),
            self.dex.as_ref(),
            &view,
            &plan,
            accounts,
            &constraints,
            priority_fee_lamports,
            tip,
            min_out_a,
            min_out_b,
            ComposeOptions {
                lamports_per_signature: self.lamports_per_signature,
                max_lamports_per_signature: self.max_lamports_per_signature,
                dont_front_account: self.dont_front_account,
            },
        )?;
        // Optimizer↔builder equality: the composed transaction must commit
        // to exactly the snapshot the route was priced and selected with.
        arb_tx::validate_fee_snapshot(
            &fee_snapshot,
            &composed,
            &accounts.user,
            self.lamports_per_signature,
            self.max_lamports_per_signature,
        )?;

        let mut budget = V1Budget {
            compute_unit_limit: limits.compute_unit_limit,
            loaded_accounts_data_size_limit: limits.loaded_accounts_data_size_limit,
            priority_fee_lamports,
            heap_size: None,
        };
        let traversed_aux_counts = [
            plan.leg_a.traversed_aux_accounts.len(),
            plan.leg_b.traversed_aux_accounts.len(),
        ];
        let (mut sealed, mut execution_risk, mut measured_simulation) = self.seal_for_execution(
            &accounts.user,
            &composed,
            &mut budget,
            blockhash.hash,
            &constraints,
            effective_staleness,
            &traversed_aux_counts,
        )?;
        execution_risk.min_net_profit_raw = min_required_profit_raw;

        if self.risk.compute_unit_limit_mode == ComputeUnitLimitMode::Measured
            && measured_simulation.is_some()
        {
            let route_writable = [plan.loop_def.pool_a, plan.loop_def.pool_b];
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
                // `evaluate_loop_opportunity` already counted this plan
                // as above-min-profit / risk-passed / execution-eligible.
                // The measured-CU reprice is authoritative: revoke those
                // counts so the funnel cannot report eligible routes
                // while every calculated net profit is negative.
                self.funnel.revoke_execution_eligible();
                evaluation.stage = OpportunityStage::ProfitCalculated;
                evaluation.breakdown = breakdown_from_plan(
                    &plan,
                    fee_snapshot.base_fee_lamports,
                    priority_fee_lamports,
                    tip_lamports,
                    min_required_profit_raw,
                    plan.provenance.slot.0,
                    "below_min_profit_after_measured_cu_reprice",
                    Some(format!(
                        "measured-CU net profit {} below threshold {}",
                        plan.net_profit_raw, min_required_profit_raw
                    )),
                );
                return Ok(RunOnceResult {
                    discovery: evaluation,
                    report: None,
                });
            }

            if priority_fee_changed {
                (min_out_a, min_out_b) = limits.closing_min_outputs(&plan)?;
                budget.priority_fee_lamports = priority_fee_lamports;
                composed = compose_flash_arb_with_options(
                    self.flash.as_ref(),
                    self.dex.as_ref(),
                    &view,
                    &plan,
                    accounts,
                    &constraints,
                    priority_fee_lamports,
                    tip,
                    min_out_a,
                    min_out_b,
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

            evaluation.stage = OpportunityStage::ExecutionEligible;
            evaluation.breakdown = breakdown_from_plan(
                &plan,
                fee_snapshot.base_fee_lamports,
                priority_fee_lamports,
                tip_lamports,
                min_required_profit_raw,
                plan.provenance.slot.0,
                if priority_fee_changed {
                    "execution_ready_after_measured_cu_reprice"
                } else {
                    "execution_ready_after_measured_cu"
                },
                None,
            );
        }

        let fallback_built = if self.executor.bundle_dispatcher.is_some() && tip.is_some() {
            let fallback_fee_snapshot = fee_snapshot.with_jito_tip(0, "tip-free-rpc-fallback");
            let fallback_costs = fallback_fee_snapshot.to_external_costs(raw_per_lamport);
            let mut fallback_plan = plan.clone();
            fallback_plan.reprice_external_costs(&fallback_costs)?;
            let (fb_min_out_a, fb_min_out_b) = limits.closing_min_outputs(&fallback_plan)?;
            let fb_composed = compose_flash_arb_with_options(
                self.flash.as_ref(),
                self.dex.as_ref(),
                &view,
                &fallback_plan,
                accounts,
                &constraints,
                priority_fee_lamports,
                None,
                fb_min_out_a,
                fb_min_out_b,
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
        let pool_statuses =
            self.pool_verification_statuses(&[plan.loop_def.pool_a, plan.loop_def.pool_b], &view);

        let compose_simulate_elapsed_ns =
            u64::try_from(compose_sim_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let sign_send_started = std::time::Instant::now();
        let outcome = self.executor.execute(
            &plan,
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
                exposure.record(loop_def.pool_a, plan.loan_amount);
                exposure.record(loop_def.pool_b, plan.loan_amount);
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

        Ok(RunOnceResult {
            discovery: evaluation,
            report: Some(CycleReport {
                loop_def: loop_def.clone(),
                outcome,
                loan_amount: plan.loan_amount,
                flash_fee_raw: plan.flash_terms.origination_fee,
                total_repayment_raw: plan.total_repayment,
                hop_quotes: vec![
                    hop_quote_report(
                        loop_def.pool_a,
                        plan.leg_a_direction.input_mint,
                        plan.leg_a_direction.output_mint,
                        &plan.leg_a,
                    ),
                    hop_quote_report(
                        loop_def.pool_b,
                        plan.leg_b_direction.input_mint,
                        plan.leg_b_direction.output_mint,
                        &plan.leg_b,
                    ),
                ],
                net_profit_raw: plan.net_profit_raw,
                gross_profit_raw: plan.gross_profit_raw,
                min_required_profit_raw,
                cost_lamports: plan.cost_lamports,
                priority_fee_lamports,
                tip_lamports: tip.map(|t| t.lamports).unwrap_or(0),
                candidates_evaluated: report.evaluated,
                candidates_infeasible: report.infeasible,
                optimization_elapsed_ns: report.elapsed_ns,
                compose_simulate_elapsed_ns,
                sign_send_elapsed_ns,
                expected_p_land_bps,
                measured_cu_limit: budget.compute_unit_limit,
                expected_fee_entries: plan.fee_ledger.entries().to_vec(),
                oracle_quote,
                hop_count: 2,
            }),
        })
    }

    pub(crate) fn resolve_sizing_bounds(
        &self,
        reserve: &solana_pubkey::Pubkey,
        view: &SnapshotView,
        min_loan_amount: u64,
        raw_per_lamport: Option<(u64, u64)>,
    ) -> ArbResult<SizingBounds> {
        let available = match self.flash.flash_loan_max_amount(reserve, view) {
            Some(amount) => Some(amount),
            None => {
                // Surface the underlying decode, slot-skew, or reserve-disabled
                // error instead of collapsing it to "available liquidity is unknown".
                let terms = self.flash.flash_loan_terms(reserve, view, 1)?;
                terms.validate()?;
                if terms.principal != 1 {
                    return Err(ArbError::Protocol(format!(
                        "flash-loan principal {} does not match sizing probe amount 1",
                        terms.principal
                    )));
                }
                None
            }
        };
        let max_notional_raw = arb_config::cap_notional_raw(
            self.risk.max_notional_raw,
            self.risk.max_notional_lamports,
            raw_per_lamport,
        )
        .ok_or_else(|| {
            ArbError::Optimizer(
                "normalized MAX_NOTIONAL_LAMPORTS requires a fresh loan-mint valuation".into(),
            )
        })?;
        reserve_capped_sizing_bounds(min_loan_amount, max_notional_raw, available)
    }

    /// Resolve and validate the freshness-bounded oracle quote (A2) for one
    /// loan mint: a live oracle is authoritative, WSOL falls back to identity,
    /// and a configured static price is the last resort.
    pub(crate) fn resolve_oracle_quote(
        &self,
        loan_mint: &solana_pubkey::Pubkey,
        loan_reserve: &solana_pubkey::Pubkey,
        slot: u64,
        now_ms: u64,
        cluster_unix_timestamp: i64,
    ) -> ArbResult<ResolvedOracleQuote> {
        let oracle_quote = if let Some(oracle) = &self.price_oracle {
            let quote = oracle.quote_lamports_to_loan(
                loan_mint,
                loan_reserve,
                slot,
                now_ms,
                cluster_unix_timestamp,
            )?;
            validate_oracle_quote(
                &quote,
                now_ms,
                self.strategy.max_price_age_ms,
                self.strategy.max_price_confidence_bps,
            )?;
            Some(quote)
        } else if *loan_mint == WSOL_MINT {
            Some(OracleQuote::wsol_identity(slot, now_ms))
        } else if self.strategy.loan_mint_raw_per_lamport.is_some() {
            let static_oracle =
                StaticConfigOracle::new(self.strategy.loan_mint_raw_per_lamport, slot, now_ms);
            let quote = static_oracle.quote_lamports_to_loan(
                loan_mint,
                loan_reserve,
                slot,
                now_ms,
                cluster_unix_timestamp,
            )?;
            validate_oracle_quote(
                &quote,
                now_ms,
                self.strategy.max_price_age_ms,
                self.strategy.max_price_confidence_bps,
            )?;
            Some(quote)
        } else {
            None
        };
        let raw_per_lamport = oracle_quote
            .as_ref()
            .map(|q| (q.price_num, q.price_den))
            .or(self.strategy.loan_mint_raw_per_lamport);
        Ok(ResolvedOracleQuote {
            quote: oracle_quote,
            raw_per_lamport,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;
    use crate::{BlockhashSource, SimulationReport, Simulator, Submitter};
    use arb_strategy::risk::KillSwitch;
    use arb_types::Slot;
    use base64::Engine as _;
    use commons::dlmm::accounts::{BinArray, LbPair};
    use commons::BinArrayExtension;
    use klend_interface::state::{Reserve, SplDiscriminate};
    use solana_pubkey::Pubkey;
    use solana_sdk::signature::Signature;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const LB_PAIR_DISC: [u8; 8] = [33, 11, 49, 98, 181, 101, 177, 13];
    const BIN_ARRAY_DISC: [u8; 8] = [92, 142, 92, 220, 5, 148, 70, 181];
    const ORACLE_DISC: [u8; 8] = [139, 194, 131, 179, 140, 179, 229, 244];
    const Q64_64_ONE: u128 = 1u128 << 64;
    const SLOT: u64 = 200;

    #[test]
    fn discovery_round_budget_enforces_minimum_and_upper_bound() {
        assert_eq!(bounded_discovery_rounds(0), 1);
        assert_eq!(bounded_discovery_rounds(1), 1);
        assert_eq!(
            bounded_discovery_rounds(MAX_DISCOVERY_ROUNDS),
            MAX_DISCOVERY_ROUNDS
        );
        assert_eq!(
            bounded_discovery_rounds(MAX_DISCOVERY_ROUNDS + 1),
            MAX_DISCOVERY_ROUNDS
        );
        assert_eq!(bounded_discovery_rounds(usize::MAX), MAX_DISCOVERY_ROUNDS);
    }

    fn zeroed<T>() -> T
    where
        T: bytemuck::AnyBitPattern,
    {
        bytemuck::pod_read_unaligned(&vec![0u8; std::mem::size_of::<T>()])
    }

    fn classic_mint_bytes() -> Vec<u8> {
        let mut data = vec![0u8; 82];
        data[36..44].copy_from_slice(&1_000_000_000_000u64.to_le_bytes());
        data[44] = 6;
        data[45] = 1;
        data
    }

    fn token_account_bytes(owner: &Pubkey, mint: &Pubkey, amount: u64) -> Vec<u8> {
        let mut data = vec![0u8; 165];
        data[0..32].copy_from_slice(&mint.to_bytes());
        data[32..64].copy_from_slice(&owner.to_bytes());
        data[64..72].copy_from_slice(&amount.to_le_bytes());
        data
    }

    fn oracle_bytes() -> Vec<u8> {
        let mut data = ORACLE_DISC.to_vec();
        data.extend_from_slice(&[0u8; 128]);
        data
    }

    struct MockBlockhashSource;
    impl BlockhashSource for MockBlockhashSource {
        fn latest_blockhash(&self) -> ArbResult<BlockhashContext> {
            Ok(BlockhashContext {
                hash: solana_sdk::hash::Hash::new_unique(),
                last_valid_block_height: 1_000,
            })
        }
        fn block_height(&self) -> ArbResult<u64> {
            Ok(1)
        }
    }

    struct CountingSimulator {
        units: u64,
        calls: Arc<AtomicUsize>,
    }
    impl Simulator for CountingSimulator {
        fn simulate(&self, _sealed: &arb_tx::SealedV1) -> ArbResult<SimulationReport> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(SimulationReport {
                units_consumed: self.units,
                logs: vec![],
            })
        }
    }

    struct CountingSubmitter {
        calls: Arc<AtomicUsize>,
    }
    impl Submitter for CountingSubmitter {
        fn signed_wire(
            &self,
            _admitted: &arb_strategy::risk::AdmittedExecution,
            sealed: &arb_tx::SealedV1,
        ) -> ArbResult<String> {
            let mut wire = sealed.unsigned_wire();
            let count = usize::from(sealed.num_signatures);
            let start = wire.len().saturating_sub(count * 64);
            let (sig_chunks, _) = wire[start..].as_chunks_mut::<64>();
            for chunk in sig_chunks {
                chunk.copy_from_slice(&[9u8; 64]);
            }
            Ok(base64::engine::general_purpose::STANDARD.encode(wire))
        }
        fn submit(
            &self,
            _admitted: &arb_strategy::risk::AdmittedExecution,
            _sealed: &arb_tx::SealedV1,
        ) -> ArbResult<Signature> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Signature::from([9u8; 64]))
        }
    }

    struct Harness {
        engine: Engine,
        loop_def: ArbLoop,
        clock: ClockContext,
        accounts: FlashArbAccounts,
        sim_calls: Arc<AtomicUsize>,
        submit_calls: Arc<AtomicUsize>,
    }

    fn test_clock() -> ClockContext {
        ClockContext {
            slot: Slot(SLOT),
            epoch: 42,
            unix_timestamp: 1_800_000_000,
        }
    }

    struct StatusOverrideDex {
        inner: Arc<dyn DexAdapter>,
        status: arb_protocol_interface::AdapterVerificationStatus,
    }

    impl DexAdapter for StatusOverrideDex {
        fn program_id(&self) -> Pubkey {
            self.inner.program_id()
        }
        fn verification_status(&self) -> arb_protocol_interface::AdapterVerificationStatus {
            self.status
        }
        fn mechanism(
            &self,
            pool: &Pubkey,
            view: &SnapshotView,
        ) -> arb_protocol_interface::PoolMechanism {
            self.inner.mechanism(pool, view)
        }
        fn pool_mints(
            &self,
            pool: &Pubkey,
            view: &SnapshotView,
        ) -> ArbResult<arb_types::TokenPair> {
            self.inner.pool_mints(pool, view)
        }
        fn mint_identity(
            &self,
            pool: &Pubkey,
            view: &SnapshotView,
            mint: &Pubkey,
        ) -> ArbResult<arb_protocol_interface::MintIdentity> {
            self.inner.mint_identity(pool, view, mint)
        }
        fn discover_account_keys(
            &self,
            pool: &Pubkey,
            bootstrap: &SnapshotView,
            swap_for_y: arb_types::SwapForY,
        ) -> ArbResult<arb_protocol_interface::DiscoveredKeys> {
            self.inner
                .discover_account_keys(pool, bootstrap, swap_for_y)
        }
        fn quote_exact_in(
            &self,
            pool: &Pubkey,
            view: &SnapshotView,
            amount_in: u64,
            swap_for_y: arb_types::SwapForY,
        ) -> ArbResult<arb_protocol_interface::ProtocolQuote> {
            self.inner.quote_exact_in(pool, view, amount_in, swap_for_y)
        }
        fn depth_profile(
            &self,
            pool: &Pubkey,
            view: &SnapshotView,
            swap_for_y: arb_types::SwapForY,
        ) -> Option<arb_protocol_interface::PoolDepth> {
            self.inner.depth_profile(pool, view, swap_for_y)
        }
        fn depth_boundaries(
            &self,
            pool: &Pubkey,
            view: &SnapshotView,
            swap_for_y: arb_types::SwapForY,
        ) -> Option<Vec<arb_protocol_interface::DepthBoundary>> {
            self.inner.depth_boundaries(pool, view, swap_for_y)
        }
        fn swap_boundary_capacities(
            &self,
            pool: &Pubkey,
            view: &SnapshotView,
            swap_for_y: arb_types::SwapForY,
            out: &mut [u128; 4],
        ) -> usize {
            self.inner
                .swap_boundary_capacities(pool, view, swap_for_y, out)
        }
        fn swap_boundary_capacities_into(
            &self,
            pool: &Pubkey,
            view: &SnapshotView,
            swap_for_y: arb_types::SwapForY,
            out: &mut [u128],
        ) -> arb_protocol_interface::BoundaryFill {
            self.inner
                .swap_boundary_capacities_into(pool, view, swap_for_y, out)
        }
        fn analytic_curve_profile(
            &self,
            pool: &Pubkey,
            view: &SnapshotView,
            swap_for_y: arb_types::SwapForY,
        ) -> Option<arb_protocol_interface::AnalyticCurveProfile> {
            self.inner.analytic_curve_profile(pool, view, swap_for_y)
        }
        fn analytic_curve_profile_rejection_reason(
            &self,
            pool: &Pubkey,
            view: &SnapshotView,
            swap_for_y: arb_types::SwapForY,
        ) -> Option<String> {
            self.inner
                .analytic_curve_profile_rejection_reason(pool, view, swap_for_y)
        }
        fn build_swap_instruction(
            &self,
            pool: &Pubkey,
            view: &SnapshotView,
            quote: &arb_protocol_interface::ProtocolQuote,
            min_amount_out: u64,
            user: &Pubkey,
            user_token_in: &Pubkey,
            user_token_out: &Pubkey,
        ) -> ArbResult<solana_instruction::Instruction> {
            self.inner.build_swap_instruction(
                pool,
                view,
                quote,
                min_amount_out,
                user,
                user_token_in,
                user_token_out,
            )
        }
    }

    fn build_engine(shadow: bool) -> Harness {
        let base_dex: Arc<dyn DexAdapter> =
            Arc::new(arb_meteora_dlmm::MeteoraDlmmAdapter::mainnet(0).expect("adapter"));
        let (dex, dex_router): (
            Arc<dyn DexAdapter>,
            Option<Arc<arb_protocol_interface::MultiDexRouter>>,
        ) = if shadow {
            (base_dex, None)
        } else {
            let live_dex: Arc<dyn DexAdapter> = Arc::new(StatusOverrideDex {
                inner: base_dex,
                status: arb_protocol_interface::AdapterVerificationStatus::LiveApproved,
            });
            let router = Arc::new(
                arb_protocol_interface::MultiDexRouter::new(vec![live_dex])
                    .expect("single-adapter router"),
            );
            (router.clone() as Arc<dyn DexAdapter>, Some(router))
        };
        let flash: Arc<dyn FlashLoanSource> =
            Arc::new(arb_kamino_klend::KaminoKlendAdapter::mainnet(0));

        let loan_mint = Pubkey::new_unique();
        let mid_mint = Pubkey::new_unique();
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let reserve_key = Pubkey::new_unique();
        let lending_market = Pubkey::new_unique();

        let store = AccountStore::new();

        for (pool, price) in [(&pool_a, Q64_64_ONE), (&pool_b, 1u128 << 63)] {
            let mut lb_pair: LbPair = zeroed();
            lb_pair.pair_type = 0;
            lb_pair.active_id = 0;
            lb_pair.bin_step = 10;
            lb_pair.status = 0;
            lb_pair.activation_type = 0;
            lb_pair.token_x_mint = loan_mint;
            lb_pair.token_y_mint = mid_mint;
            lb_pair.reserve_x = commons::derive_reserve_pda(loan_mint, *pool).0;
            lb_pair.reserve_y = commons::derive_reserve_pda(mid_mint, *pool).0;
            lb_pair.oracle = commons::derive_oracle_pda(*pool).0;
            lb_pair.base_key = Pubkey::new_unique();
            lb_pair.bin_array_bitmap[8] |= 1;

            let mut data = LB_PAIR_DISC.to_vec();
            data.extend_from_slice(bytemuck::bytes_of(&lb_pair));
            store
                .apply(arb_ingestion::AccountUpdate {
                    pubkey: *pool,
                    owner: dex.program_id(),
                    data: std::sync::Arc::from(data),
                    slot: SLOT,
                    write_version: 1,
                    provider: arb_types::ProviderId::new("fixture"),
                    received_at_ns: arb_types::UnixTimestampNs(0),
                })
                .expect("apply pool");

            let bin_array: Pubkey = commons::derive_bin_array_pda(*pool, 0).0;
            let mut bin_array_struct: BinArray = zeroed();
            bin_array_struct.index = 0;
            bin_array_struct.lb_pair = *pool;
            let bin = bin_array_struct.get_bin_mut(0).expect("bin 0");
            bin.amount_x = 1_000_000_000_000;
            bin.amount_y = 1_000_000_000_000;
            bin.price = price;
            let mut bin_data = BIN_ARRAY_DISC.to_vec();
            bin_data.extend_from_slice(bytemuck::bytes_of(&bin_array_struct));
            store
                .apply(arb_ingestion::AccountUpdate {
                    pubkey: bin_array,
                    owner: dex.program_id(),
                    data: std::sync::Arc::from(bin_data),
                    slot: SLOT,
                    write_version: 1,
                    provider: arb_types::ProviderId::new("fixture"),
                    received_at_ns: arb_types::UnixTimestampNs(0),
                })
                .expect("apply bin array");

            for (reserve, mint) in [
                (lb_pair.reserve_x, loan_mint),
                (lb_pair.reserve_y, mid_mint),
            ] {
                store
                    .apply(arb_ingestion::AccountUpdate {
                        pubkey: reserve,
                        owner: spl_token::ID,
                        data: std::sync::Arc::from(token_account_bytes(
                            pool,
                            &mint,
                            10_000_000_000_000,
                        )),
                        slot: SLOT,
                        write_version: 1,
                        provider: arb_types::ProviderId::new("fixture"),
                        received_at_ns: arb_types::UnixTimestampNs(0),
                    })
                    .expect("apply pool reserve");
            }

            store
                .apply(arb_ingestion::AccountUpdate {
                    pubkey: lb_pair.oracle,
                    owner: dex.program_id(),
                    data: std::sync::Arc::from(oracle_bytes()),
                    slot: SLOT,
                    write_version: 1,
                    provider: arb_types::ProviderId::new("fixture"),
                    received_at_ns: arb_types::UnixTimestampNs(0),
                })
                .expect("apply oracle");
        }

        for mint in [loan_mint, mid_mint] {
            store
                .apply(arb_ingestion::AccountUpdate {
                    pubkey: mint,
                    owner: spl_token::ID,
                    data: std::sync::Arc::from(classic_mint_bytes()),
                    slot: SLOT,
                    write_version: 1,
                    provider: arb_types::ProviderId::new("fixture"),
                    received_at_ns: arb_types::UnixTimestampNs(0),
                })
                .expect("apply mint");
        }

        let mut reserve: Reserve = zeroed();
        reserve.last_update.slot = SLOT - 1;
        reserve.last_update.stale = 0;
        reserve.lending_market = lending_market;
        reserve.liquidity.mint_pubkey = loan_mint;
        let vault_pdas =
            klend_interface::pda::ReservePdas::derive(&flash.program_id(), &reserve_key);
        reserve.liquidity.supply_vault = vault_pdas.liquidity_supply_vault;
        reserve.liquidity.fee_vault = vault_pdas.fee_vault;
        reserve.collateral.mint_pubkey = vault_pdas.collateral_mint;
        reserve.collateral.supply_vault = vault_pdas.collateral_supply_vault;
        reserve.liquidity.total_available_amount = 1_000_000_000;
        reserve.liquidity.token_program = spl_token::ID;
        reserve.config.status = 0;
        reserve.config.fees.flash_loan_fee_sf = 0;

        let mut reserve_data = Reserve::SPL_DISCRIMINATOR_SLICE.to_vec();
        reserve_data.extend_from_slice(bytemuck::bytes_of(&reserve));
        store
            .apply(arb_ingestion::AccountUpdate {
                pubkey: reserve_key,
                owner: flash.program_id(),
                data: std::sync::Arc::from(reserve_data),
                slot: SLOT,
                write_version: 1,
                provider: arb_types::ProviderId::new("fixture"),
                received_at_ns: arb_types::UnixTimestampNs(0),
            })
            .expect("apply reserve");
        // Kamino's required working set includes both reserve vault accounts.
        // Give the fixture valid SPL token-account headers owned by the lending
        // market authority so the executor tests exercise the current adapter
        // contract rather than failing at snapshot assembly.
        let (market_authority, _) =
            klend_interface::pda::lending_market_authority(&flash.program_id(), &lending_market);
        for vault in [reserve.liquidity.supply_vault, reserve.liquidity.fee_vault] {
            let mut vault_data = token_account_bytes(&market_authority, &loan_mint, 1_000_000_000);
            vault_data[108] = 1; // SPL Token AccountState::Initialized
            store
                .apply(arb_ingestion::AccountUpdate {
                    pubkey: vault,
                    owner: spl_token::ID,
                    data: std::sync::Arc::from(vault_data),
                    slot: SLOT,
                    write_version: 1,
                    provider: arb_types::ProviderId::new("fixture"),
                    received_at_ns: arb_types::UnixTimestampNs(0),
                })
                .expect("apply Kamino liquidity vault");
        }

        store
            .apply(arb_ingestion::AccountUpdate {
                pubkey: lending_market,
                owner: flash.program_id(),
                data: std::sync::Arc::from(vec![0u8; 8 + 256]),
                slot: SLOT,
                write_version: 1,
                provider: arb_types::ProviderId::new("fixture"),
                received_at_ns: arb_types::UnixTimestampNs(0),
            })
            .expect("apply market");

        let store = Arc::new(store);

        let risk = RiskConfig {
            max_notional_raw: 10_000_000,
            max_compute_unit_price: 0,
            ..RiskConfig::default()
        };
        let strategy = StrategyConfig {
            loan_mint_raw_per_lamport: Some((1, 1)),
            ..StrategyConfig::default()
        };

        let sim_calls = Arc::new(AtomicUsize::new(0));
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let policy = crate::ExecutionPolicy {
            app_mode: if shadow {
                arb_config::AppMode::Shadow
            } else {
                arb_config::AppMode::Canary
            },
            enable_live_submit: true,
            cluster_is_mainnet_beta: false,
        };
        let executor = Executor::new(
            policy,
            Box::new(CountingSimulator {
                units: 350_000,
                calls: Arc::clone(&sim_calls),
            }),
            Some(Box::new(CountingSubmitter {
                calls: Arc::clone(&submit_calls),
            })),
            KillSwitch::new(),
        );
        let executor = if shadow {
            executor
        } else {
            executor.with_signer_policy(arb_tx::SignerPolicy {
                allowed_programs: vec![dex.program_id(), flash.program_id()],
                allowed_tip_accounts: vec![],
                max_tx_value_lamports: 1_000_000_000,
                max_priority_fee_lamports: 1_000_000,
                max_tip_lamports: 1_000_000,
            })
        };

        let mut engine = Engine::new(dex, flash, store, risk, strategy, executor, Vec::new());
        if let Some(router) = dex_router {
            engine = engine.with_dex_router(router);
        }

        let accounts = FlashArbAccounts {
            user: Pubkey::new_unique(),
            user_loan_ata: Pubkey::new_unique(),
            user_mid_ata: Pubkey::new_unique(),
            ata_setup_instructions: Vec::new(),
            temporary_token_accounts: Vec::new(),
        };

        Harness {
            engine,
            loop_def: ArbLoop {
                flash_reserve: reserve_key,
                loan_mint,
                pool_a,
                pool_b,
            },
            clock: test_clock(),
            accounts,
            sim_calls,
            submit_calls,
        }
    }

    #[test]
    fn shadow_cycle_stays_simulation_only() {
        let h = build_engine(true);
        let bh = MockBlockhashSource;
        let report = h
            .engine
            .run_once(
                &h.loop_def,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .expect("cycle")
            .report
            .expect("profitable fixture");

        assert!(report.net_profit_raw > 0, "net {}", report.net_profit_raw);
        assert!(report.loan_amount >= 2);
        match report.outcome {
            ExecutionOutcome::SimulatedOnly { reason, .. } => {
                assert_eq!(reason, "app mode does not allow live submission");
            }
            ExecutionOutcome::Submitted { .. } => panic!("shadow mode must never submit"),
            ExecutionOutcome::BundleSubmitted { .. } => panic!("shadow mode must never dispatch"),
        }
        assert_eq!(h.submit_calls.load(Ordering::SeqCst), 0);
        // Measured mode: ceiling probe (350k -> tuned 395k). The V1 fee is
        // CU-independent, so the quoted flat fallback (25_000) is already
        // final during search — no fee-change re-simulation is needed.
        assert_eq!(h.sim_calls.load(Ordering::SeqCst), 2);
        assert_eq!(report.priority_fee_lamports, 25_000);
        assert_eq!(report.measured_cu_limit, 395_000);
    }

    #[test]
    fn measured_cu_preflight_uses_final_fee_instead_of_ceiling_fee() {
        // V1: fee is an absolute total from landed observations. The
        // per-CU market signal (2_000_000 micro/CU) is NOT multiplied by
        // any CU limit; the estimator's observed total (790_000) applies
        // unchanged at both the ceiling and the measured CU limit.
        let mut h = build_engine(true);
        h.engine.risk.compute_unit_limit = 1_400_000;
        h.engine.risk.max_compute_unit_price = 2_000_000;
        h.engine.risk.max_priority_fee_lamports = 3_000_000;
        let estimator = Arc::new(
            crate::v1_priority::V1PriorityEstimator::with_configured_caps(
                9_000, 25_000, 0, 1, 3_000_000,
            ),
        );
        estimator.observe(crate::v1_priority::V1PriorityObservation {
            priority_fee_lamports: 790_000,
            compute_units: 395_000,
            slot: 1,
            writable_fingerprint: crate::v1_priority::writable_fingerprint(&[]),
        });
        assert_eq!(
            estimator.estimate(&[], 0).applied_fee_lamports,
            790_000,
            "V1 total must not scale with the CU limit"
        );
        assert_eq!(estimator.estimate(&[], 0).applied_fee_lamports, 790_000);
        h.engine.v1_priority_estimator = Some(estimator);

        let bh = MockBlockhashSource;
        let report = h
            .engine
            .run_once(
                &h.loop_def,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .expect("measured-CU preflight")
            .report
            .expect("profitable candidate must reach CU measurement before priority admission");

        assert_eq!(report.measured_cu_limit, 395_000);
        assert_eq!(report.priority_fee_lamports, 790_000);
        assert!(
            report.net_profit_raw >= h.engine.risk.min_net_profit_raw,
            "final measured fee must pass the configured profit floor"
        );
        // Ceiling probe + tuned-limit probe only: the CU-independent V1
        // fee (790_000) was already final during search, so no fee-change
        // re-simulation runs.
        assert_eq!(h.sim_calls.load(Ordering::SeqCst), 2);
        assert_eq!(h.submit_calls.load(Ordering::SeqCst), 0);
    }

    /// Simulator that injects a landed priority-fee observation on its
    /// first call. In production a concurrent cycle's landed observation
    /// can arrive between the sizing search and the measured-CU reprice;
    /// injecting it from `simulate` (which runs during sealing, before
    /// the measured branch) reproduces that ordering deterministically.
    struct ObservingSimulator {
        estimator: Arc<crate::v1_priority::V1PriorityEstimator>,
        fee_lamports: u64,
        slot: u64,
        calls: Arc<AtomicUsize>,
    }
    impl Simulator for ObservingSimulator {
        fn simulate(&self, _sealed: &arb_tx::SealedV1) -> ArbResult<SimulationReport> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.estimator
                    .observe(crate::v1_priority::V1PriorityObservation {
                        priority_fee_lamports: self.fee_lamports,
                        compute_units: 395_000,
                        slot: self.slot,
                        writable_fingerprint: crate::v1_priority::writable_fingerprint(&[]),
                    });
            }
            Ok(SimulationReport {
                units_consumed: 350_000,
                logs: vec![],
            })
        }
    }

    #[test]
    fn measured_cu_reprice_revokes_funnel_verdict_when_net_drops_below_floor() {
        // RUN14 funnel regression, end to end through `run_once`: the plan
        // is profitable + risk-passed + execution-eligible at search time
        // (fallback fee), then a landed V1 fee observation arrives before
        // the measured-CU reprice and pushes net below the floor. The
        // outcome must downgrade to ProfitCalculated with a negative net
        // and the funnel must not retain the stale eligible counts.
        let mut h = build_engine(true);
        h.engine.risk.compute_unit_limit = 1_400_000;
        h.engine.risk.max_priority_fee_lamports = 200_000_000_000;
        let estimator = Arc::new(
            crate::v1_priority::V1PriorityEstimator::with_configured_caps(
                9_000,
                25_000,
                0,
                1,
                1_000_000_000_000,
            ),
        );
        h.engine.v1_priority_estimator = Some(Arc::clone(&estimator));
        let sim_calls = Arc::new(AtomicUsize::new(0));
        h.engine.executor.simulator = Box::new(ObservingSimulator {
            estimator,
            fee_lamports: 100_000_000_000,
            slot: SLOT,
            calls: Arc::clone(&sim_calls),
        });

        let bh = MockBlockhashSource;
        let result = h
            .engine
            .run_once(
                &h.loop_def,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .expect("measured reprice downgrade is a normal outcome, not an error");

        assert!(result.report.is_none(), "downgraded plan must not execute");
        assert_eq!(
            result.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
        );
        let bd = &result.discovery.breakdown;
        assert!(
            bd.net_profit_raw < bd.min_required_profit_raw,
            "final net {} must be below floor {}: {bd:?}",
            bd.net_profit_raw,
            bd.min_required_profit_raw
        );
        assert_eq!(bd.decision, "below_min_profit_after_measured_cu_reprice");
        let funnel = h.engine.funnel_snapshot();
        assert_eq!(
            funnel.exact_priced, 1,
            "search did price the plan: {funnel:?}"
        );
        assert_eq!(
            funnel.above_min_profit, 0,
            "stale verdict revoked: {funnel:?}"
        );
        assert_eq!(funnel.risk_pass, 0, "stale verdict revoked: {funnel:?}");
        assert_eq!(
            funnel.execution_eligible, 0,
            "negative-net route must never remain execution eligible: {funnel:?}"
        );
        assert_eq!(h.submit_calls.load(Ordering::SeqCst), 0);
        assert!(sim_calls.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn bundle_keys_excludes_slot_inconsistent_optional_keys() {
        // Optional accounts hydrated by an earlier batch carry old slots;
        // including them made same-slot required bundles reject as
        // incoherent (RUN14 shadow: ready=0 under MAX_SLOT_SKEW=0 despite
        // atomic required fetches). Stale optionals are now excluded;
        // slot-consistent optionals are still included.
        let mut h = build_engine(true);
        h.engine.risk.max_slot_skew = 0;
        let required = Pubkey::new_unique();
        let stale_optional = Pubkey::new_unique();
        let fresh_optional = Pubkey::new_unique();
        let apply = |key: Pubkey, slot: u64| {
            h.engine
                .store
                .apply(arb_ingestion::AccountUpdate {
                    pubkey: key,
                    owner: Pubkey::default(),
                    data: std::sync::Arc::from(vec![7u8; 8].into_boxed_slice()),
                    slot,
                    write_version: slot,
                    provider: arb_types::ProviderId::new("fixture"),
                    received_at_ns: arb_types::UnixTimestampNs(0),
                })
                .expect("apply fixture account");
        };
        apply(stale_optional, SLOT - 100);
        apply(required, SLOT);
        apply(fresh_optional, SLOT);

        let view = h
            .engine
            .bundle_keys(&[required], &[stale_optional, fresh_optional], h.clock)
            .expect("required bundle must not be poisoned by stale optional");
        assert!(view.get(&required).is_some());
        assert!(
            view.get(&fresh_optional).is_some(),
            "consistent optional included"
        );
        assert!(
            view.get(&stale_optional).is_none(),
            "slot-inconsistent optional must be excluded, not poison the bundle"
        );
        assert!(view.coherent(0).is_ok());
    }

    #[test]
    fn fixed_cu_mode_simulates_once_and_stale_oracle_rejects() {
        let mut h = build_engine(true);
        h.engine.risk.compute_unit_limit_mode = ComputeUnitLimitMode::Fixed;
        let bh = MockBlockhashSource;
        let report = h
            .engine
            .run_once(
                &h.loop_def,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .unwrap()
            .report
            .unwrap();
        assert_eq!(h.sim_calls.load(Ordering::SeqCst), 1);
        assert_eq!(report.measured_cu_limit, h.engine.risk.compute_unit_limit);

        struct StaleOracle;
        impl PriceOracle for StaleOracle {
            fn quote_lamports_to_loan(
                &self,
                _loan_mint: &solana_pubkey::Pubkey,
                _loan_reserve: &solana_pubkey::Pubkey,
                slot: u64,
                _now_ms: u64,
                _cluster_unix_timestamp: i64,
            ) -> ArbResult<OracleQuote> {
                Ok(OracleQuote {
                    price_num: 1,
                    price_den: 1,
                    confidence_bps: 0,
                    slot,
                    timestamp_ms: 1,
                    source: "stale-test".into(),
                    oracle_id: "stale:1".into(),
                })
            }
        }
        h.engine = h.engine.with_price_oracle(Arc::new(StaleOracle));
        h.engine.strategy.max_price_age_ms = 1_000;
        let err = h
            .engine
            .run_once(
                &h.loop_def,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            ArbError::Risk(arb_errors::RiskRejection::OracleStale { .. })
        ));
    }

    #[test]
    fn canary_cycle_submits_after_simulation() {
        let h = build_engine(false);
        let bh = MockBlockhashSource;
        let report = h
            .engine
            .run_once(
                &h.loop_def,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .expect("cycle")
            .report
            .expect("profitable fixture");

        match report.outcome {
            ExecutionOutcome::Submitted { signature, .. } => {
                assert_eq!(signature, Signature::from([9u8; 64]).to_string());
            }
            ExecutionOutcome::BundleSubmitted { .. } => panic!("canary must submit via RPC"),
            ExecutionOutcome::SimulatedOnly { .. } => panic!("canary must submit"),
        }
        assert_eq!(h.submit_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn kill_switch_blocks_the_two_pool_cycle() {
        let h = build_engine(true);
        h.engine.executor.kill_switch.engage("test");
        let bh = MockBlockhashSource;
        let err = h
            .engine
            .run_once(
                &h.loop_def,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .expect_err("kill switch must stop the cycle before dispatch");
        assert!(err.to_string().contains("kill switch"), "{err}");
    }

    #[test]
    fn missing_pool_state_rejects_before_sizing() {
        let h = build_engine(true);
        let bh = MockBlockhashSource;
        let ghost = ArbLoop {
            flash_reserve: h.loop_def.flash_reserve,
            loan_mint: h.loop_def.loan_mint,
            pool_a: Pubkey::new_unique(),
            pool_b: h.loop_def.pool_b,
        };
        let err = h
            .engine
            .run_once(
                &ghost,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .unwrap_err();
        assert!(err.to_string().contains("missing"), "{err}");
    }

    #[test]
    fn cu_cache_hit_skips_duplicate_exploratory_probe_simulation() {
        let h = build_engine(true);
        let bh = MockBlockhashSource;

        let first = h
            .engine
            .run_once(
                &h.loop_def,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .expect("first measured cycle")
            .report
            .expect("profitable fixture");
        assert_eq!(first.measured_cu_limit, 395_000);
        assert_eq!(
            h.sim_calls.load(Ordering::SeqCst),
            2,
            "cold route runs ceiling probe + tuned verification simulation"
        );
        assert_eq!(h.engine.cu_estimate_cache.stats(), (0, 1, 1));

        let second = h
            .engine
            .run_once(
                &h.loop_def,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                2,
            )
            .expect("warm measured cycle")
            .report
            .expect("profitable fixture");
        assert_eq!(second.measured_cu_limit, 395_000);
        assert_eq!(
            h.sim_calls.load(Ordering::SeqCst),
            3,
            "warm route must skip the duplicate exploratory ceiling probe"
        );
        assert_eq!(h.engine.cu_estimate_cache.stats(), (1, 1, 1));
    }

    #[test]
    fn canary_cycle_rejects_unverified_adapter_via_multi_dex_router_while_shadow_allows() {
        // Shadow (SimulateOnly) with Unverified MeteoraDlmmAdapter inside MultiDexRouter succeeds.
        let mut h_shadow = build_engine(true);
        let router = Arc::new(
            arb_protocol_interface::MultiDexRouter::new(vec![Arc::clone(&h_shadow.engine.dex)])
                .expect("router"),
        );
        h_shadow.engine.dex = router.clone() as Arc<dyn DexAdapter>;
        h_shadow.engine = h_shadow.engine.with_dex_router(router);
        let bh = MockBlockhashSource;
        let shadow_report = h_shadow
            .engine
            .run_once(
                &h_shadow.loop_def,
                h_shadow.clock,
                &h_shadow.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .expect("shadow mode allows Unverified adapter")
            .report
            .expect("profitable fixture");
        assert!(matches!(
            shadow_report.outcome,
            ExecutionOutcome::SimulatedOnly { .. }
        ));
        assert_eq!(h_shadow.submit_calls.load(Ordering::SeqCst), 0);

        // Canary (LiveSubmit) with ReferenceTested adapter inside MultiDexRouter rejects.
        let mut h_canary = build_engine(false);
        let ref_dex: Arc<dyn DexAdapter> = Arc::new(StatusOverrideDex {
            inner: Arc::new(arb_meteora_dlmm::MeteoraDlmmAdapter::mainnet(0).expect("adapter")),
            status: arb_protocol_interface::AdapterVerificationStatus::ReferenceTested,
        });
        let ref_router = Arc::new(
            arb_protocol_interface::MultiDexRouter::new(vec![ref_dex]).expect("ref router"),
        );
        h_canary.engine.dex = ref_router.clone() as Arc<dyn DexAdapter>;
        h_canary.engine = h_canary.engine.with_dex_router(ref_router);
        let err = h_canary
            .engine
            .run_once(
                &h_canary.loop_def,
                h_canary.clock,
                &h_canary.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .expect_err("LiveSubmit must reject ReferenceTested adapter");
        assert!(err.to_string().contains("not live-eligible"), "{err}");
        assert_eq!(h_canary.submit_calls.load(Ordering::SeqCst), 0);
    }

    /// Hot-path latency benchmark (run explicitly):
    /// `cargo test -p arb-executor bench_shadow_run_once --release -- --ignored --nocapture`
    /// Measures the full opportunity-to-simulation pipeline (view build,
    /// sizing, pricing, admission, seal, simulation) on the deterministic
    /// shadow fixture. Safety checks are never skipped, so this is the true
    /// per-cycle lower bound for the executor hot path.
    #[test]
    #[ignore = "benchmark: run with --ignored; measures hot-path latency percentiles"]
    fn bench_shadow_run_once() {
        let h = build_engine(true);
        let bh = MockBlockhashSource;
        // Warm-up (caches, allocator, branch predictors).
        for _ in 0..50 {
            let _ = h
                .engine
                .run_once(
                    &h.loop_def,
                    h.clock,
                    &h.accounts,
                    &bh.latest_blockhash().unwrap(),
                    1,
                )
                .expect("cycle")
                .report
                .expect("profitable fixture");
        }
        let iterations = 2_000usize;
        let mut samples: Vec<u128> = Vec::with_capacity(iterations);
        for _ in 0..iterations {
            let start = std::time::Instant::now();
            let _ = h
                .engine
                .run_once(
                    &h.loop_def,
                    h.clock,
                    &h.accounts,
                    &bh.latest_blockhash().unwrap(),
                    1,
                )
                .expect("cycle")
                .report
                .expect("profitable fixture");
            samples.push(start.elapsed().as_micros());
        }
        samples.sort_unstable();
        let pct = |p: f64| -> u128 {
            let idx = ((p / 100.0) * (samples.len() as f64 - 1.0)).round() as usize;
            samples[idx.min(samples.len() - 1)]
        };
        let total_us: u128 = samples.iter().sum();
        println!(
            "shadow run_once hot path over {} iterations: p50={}us p95={}us p99={}us max={}us mean={}us throughput={:.0}/s",
            iterations,
            pct(50.0),
            pct(95.0),
            pct(99.0),
            samples[samples.len() - 1],
            total_us / iterations as u128,
            1_000_000.0 / (total_us as f64 / iterations as f64),
        );
    }
}
