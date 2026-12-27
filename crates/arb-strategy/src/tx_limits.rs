//! Shared transaction execution limits for every path that builds or
//! simulates a flash-arb transaction (engine, scanner, probe).
//!
//! Both consumers must derive their limits from this single source so a
//! scanner simulation exercises the exact constraints the live engine would
//! apply: slippage floor, on-chain net-profit floor, compute budget, and
//! loaded-accounts data budget. Any divergence between the simulated
//! transaction and the submitted one is a correctness bug, not a tuning
//! detail.

use crate::graph::MultiHopArbPlan;
use crate::ArbPlan;
use arb_config::RiskConfig;
use arb_errors::{ArbError, ArbResult, RiskRejection};
use arb_math::ratio_floor_u64;

/// Execution limits shared by transaction builders and simulators.
///
/// Defaults match `RiskConfig::default()`; construct from a live
/// [`RiskConfig`] via `From` so the engine and the scanner can never drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxExecutionLimits {
    /// Maximum closing-leg slippage (basis points).
    pub max_slippage_bps: u64,
    /// On-chain net-profit floor enforced through the closing swap's
    /// `min_amount_out` (raw units of the loan mint).
    pub min_net_profit_raw: i128,
    /// Compute-unit cap submitted with the transaction.
    pub compute_unit_limit: u32,
    /// Loaded-accounts data budget (bytes).
    pub loaded_accounts_data_size_limit: u32,
}

impl TxExecutionLimits {
    /// Defaults mirroring `RiskConfig::default()` for paths that run without
    /// a full bot config (scanner, probes): no margin beyond cost coverage
    /// and exact-quote closing floors. Operating values come from env.
    pub fn scanner_defaults() -> Self {
        Self::from(&RiskConfig::default())
    }

    /// Exact floor for the non-closing leg plus slippage/profit floors on
    /// the closing leg. The intermediate leg's on-chain `min_amount_out`
    /// must be at least the *next* hop's fixed input, and the next hop is
    /// built with input exactly `leg_a.amount_out` (exact-in chaining):
    /// discounting `min_out_a` by slippage lets a first-hop delivery in
    /// `[floor, amount_out)` pass hop 1 and then fail hop 2's first token
    /// transfer with `insufficient funds` (RUN14, both CLMM→DLMM and
    /// DLMM→CLMM). The intermediate floor is therefore exact; drift now
    /// fails cleanly as hop-1 slippage. The closing swap keeps the
    /// slippage floor combined (`max`) with the risk-derived profit floor
    /// and reverts atomically unless it covers repayment, every modeled
    /// external cost, and the configured minimum net profit.
    pub fn closing_min_outputs(&self, plan: &ArbPlan) -> ArbResult<(u64, u64)> {
        let slippage_num = 10_000u64
            .checked_sub(self.max_slippage_bps)
            .ok_or_else(|| {
                ArbError::Risk(RiskRejection::TransactionConstraints(
                    "max_slippage_bps >= 10000".into(),
                ))
            })?;
        // Exact intermediate floor: >= next hop's fixed consumed input
        // (`leg_b.consumed_input == leg_a.amount_out` by construction).
        let min_out_a = plan.leg_a.amount_out.max(plan.leg_b.consumed_input);
        let min_out_b_slippage = ratio_floor_u64(plan.leg_b.amount_out, slippage_num, 10_000)?;
        let min_out_b_profit = required_final_leg_output(
            plan.total_repayment,
            plan.gross_profit_raw,
            plan.net_profit_raw,
            self.min_net_profit_raw,
        )?;
        Ok((min_out_a, min_out_b_slippage.max(min_out_b_profit)))
    }

    /// Exact floors for every intermediate multi-hop leg plus the
    /// risk-derived profit floor on the closing hop, combined with `max`.
    /// Intermediate floors are exact (never slippage-discounted) for the
    /// same token-flow reason as `closing_min_outputs`: each following
    /// hop consumes the full quoted output as a fixed input.
    pub fn multi_hop_min_outputs(&self, plan: &MultiHopArbPlan) -> ArbResult<Vec<u64>> {
        let slippage_num = 10_000u64
            .checked_sub(self.max_slippage_bps)
            .ok_or_else(|| {
                ArbError::Risk(RiskRejection::TransactionConstraints(
                    "max_slippage_bps >= 10000".into(),
                ))
            })?;
        let hop_count = plan.legs.len();
        let mut min_amounts_out = Vec::with_capacity(hop_count);
        for (idx, leg) in plan.legs.iter().enumerate() {
            let min_out = if idx + 1 == hop_count {
                let floor = ratio_floor_u64(leg.amount_out, slippage_num, 10_000)?;
                let profit_floor = required_final_leg_output(
                    plan.total_repayment,
                    plan.gross_profit_raw,
                    plan.net_profit_raw,
                    self.min_net_profit_raw,
                )?;
                floor.max(profit_floor)
            } else {
                // Exact: next hop's fixed input is this leg's full output
                // (and at least its recorded consumed input).
                leg.amount_out.max(plan.legs[idx + 1].consumed_input)
            };
            min_amounts_out.push(min_out);
        }
        Ok(min_amounts_out)
    }
}

impl From<&RiskConfig> for TxExecutionLimits {
    fn from(risk: &RiskConfig) -> Self {
        Self {
            max_slippage_bps: risk.max_slippage_bps,
            min_net_profit_raw: risk.min_net_profit_raw,
            compute_unit_limit: risk.compute_unit_limit,
            loaded_accounts_data_size_limit: risk.loaded_accounts_data_size_limit,
        }
    }
}

/// Compute the closing swap's on-chain `min_amount_out` needed to guarantee
/// the risk-configured net-profit floor. `gross - net` is the exact external
/// cost valuation already committed by `evaluate_loop`, denominated in raw
/// units of the loan mint. All arithmetic is checked before instruction build.
pub fn required_final_leg_output(
    total_repayment: u64,
    gross_profit_raw: i128,
    net_profit_raw: i128,
    min_net_profit_raw: i128,
) -> ArbResult<u64> {
    let reject = |reason: String| ArbError::Risk(RiskRejection::TransactionConstraints(reason));
    if min_net_profit_raw < 0 {
        return Err(reject("min_net_profit_raw cannot be negative".into()));
    }
    let external_costs_raw = gross_profit_raw
        .checked_sub(net_profit_raw)
        .filter(|cost| *cost >= 0)
        .ok_or_else(|| {
            reject("net profit exceeds gross profit or cost valuation overflowed".into())
        })?;
    let required_profit_raw = external_costs_raw
        .checked_add(min_net_profit_raw)
        .ok_or_else(|| reject("required profit floor overflowed".into()))?;
    let required_profit = u64::try_from(required_profit_raw)
        .map_err(|_| reject("required profit floor does not fit u64".into()))?;
    total_repayment
        .checked_add(required_profit)
        .ok_or_else(|| reject("required final output overflows u64".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{MultiHopRoute, RouteHop};
    use crate::{ArbLoop, ExternalCosts, FlashLoanTerms, LegDirection, ProtocolQuote};
    use arb_types::{FeeLedger, ProviderId, QuoteProvenance, Slot, SwapForY, UnixTimestampNs};
    use solana_pubkey::Pubkey;

    #[test]
    fn final_swap_floor_covers_repayment_costs_and_minimum_net_profit() {
        // Gross = 100, net = 70 means 30 raw units of external costs.
        assert_eq!(
            required_final_leg_output(1_000, 100, 70, 20).unwrap(),
            1_050
        );
    }

    #[test]
    fn final_swap_floor_rejects_inconsistent_profit_ledger() {
        assert!(required_final_leg_output(1_000, 70, 100, 20).is_err());
    }

    #[test]
    fn final_swap_floor_checks_negative_threshold_and_overflow() {
        assert!(required_final_leg_output(1_000, 100, 70, -1).is_err());
        assert!(required_final_leg_output(u64::MAX, 100, 70, 20).is_err());
        assert!(required_final_leg_output(1_000, i128::MAX, i128::MIN, 1).is_err());
    }

    fn multi_hop_plan(
        legs: &[u64],
        total_repayment: u64,
        gross: i128,
        net: i128,
    ) -> MultiHopArbPlan {
        MultiHopArbPlan {
            route: MultiHopRoute {
                flash_reserve: Pubkey::new_unique(),
                loan_mint: Pubkey::new_unique(),
                hops: legs
                    .iter()
                    .map(|_| RouteHop {
                        pool: Pubkey::new_unique(),
                        direction: LegDirection {
                            swap_for_y: SwapForY::X_TO_Y,
                            input_mint: Pubkey::new_unique(),
                            output_mint: Pubkey::new_unique(),
                        },
                    })
                    .collect(),
            },
            loan_amount: 100,
            flash_terms: FlashLoanTerms {
                principal: 100,
                repay_amount: total_repayment,
                origination_fee: 1,
                mint: Pubkey::new_unique(),
                required_accounts: Vec::new(),
                provenance: provenance(),
            },
            legs: legs.iter().map(|out| quote(*out)).collect(),
            total_repayment,
            cost_lamports: 99,
            gross_profit_raw: gross,
            net_profit_raw: net,
            max_price_impact_bps: None,
            total_required_accounts: 8,
            fee_ledger: FeeLedger::new(),
            provenance: provenance(),
        }
    }

    #[test]
    fn multi_hop_floors_are_exact_upstream_and_profit_floored_on_closing_hop() {
        // RUN14 regression: intermediate floors must be exact, not
        // slippage-discounted (100 bps here), or hop N+1 fails with
        // insufficient funds when hop N delivers below the fixed input.
        let limits = TxExecutionLimits {
            max_slippage_bps: 100,
            min_net_profit_raw: 20,
            compute_unit_limit: 1_400_000,
            loaded_accounts_data_size_limit: 64 * 1024 * 1024,
        };
        let plan = multi_hop_plan(&[900, 800, 1_050], 1_010, 40, 20);
        let floors = limits.multi_hop_min_outputs(&plan).unwrap();
        assert_eq!(floors.len(), 3);
        assert_eq!(floors[0], 900);
        assert_eq!(floors[1], 800);
        assert_eq!(floors[2], 1_050);
    }

    #[test]
    fn final_tip_repricing_raises_the_closing_min_out_floor() {
        let limits = TxExecutionLimits {
            max_slippage_bps: 100,
            min_net_profit_raw: 20,
            compute_unit_limit: 1_400_000,
            loaded_accounts_data_size_limit: 64 * 1024 * 1024,
        };
        let mut plan = multi_hop_plan(&[900, 800, 1_050], 1_010, 40, 30);

        let sizing_floor = limits.multi_hop_min_outputs(&plan).unwrap();
        assert_eq!(sizing_floor[2], 1_040);

        plan.reprice_external_costs(&ExternalCosts {
            network_fee_lamports: 0,
            priority_fee_lamports: 0,
            tip_lamports: 20,
            raw_per_lamport: Some((1, 1)),
        })
        .unwrap();

        assert_eq!(plan.net_profit_raw, 20);
        let final_floor = limits.multi_hop_min_outputs(&plan).unwrap();
        assert_eq!(final_floor[2], 1_050);
        assert!(final_floor[2] > sizing_floor[2]);
    }

    #[test]
    fn multi_hop_closing_floor_reverts_when_profit_floor_is_not_met() {
        let limits = TxExecutionLimits::scanner_defaults();
        let plan = multi_hop_plan(&[900, 1_000], 1_010, 0, 0);
        let floors = limits.multi_hop_min_outputs(&plan).unwrap();
        assert_eq!(floors[0], 900);
        assert_eq!(floors[1], 1_010);
    }

    #[test]
    fn closing_min_out_a_is_exact_at_30bps_slippage() {
        // RUN14: at 30 bps the old floor was 99.7% of leg_a output while
        // leg_b consumes 100% — delivery in [99.7%, 100%) failed hop 2.
        let limits = TxExecutionLimits {
            max_slippage_bps: 30,
            min_net_profit_raw: 0,
            compute_unit_limit: 1_400_000,
            loaded_accounts_data_size_limit: 64 * 1024 * 1024,
        };
        let plan = multi_hop_plan(&[900, 1_000], 1_010, 0, 0);
        // Build a 2-leg ArbPlan sharing the same legs shape via shim:
        // intermediate floor must equal the full first-leg output.
        let shim = plan.execution_shim();
        let (min_a, _min_b) = limits.closing_min_outputs(&shim).unwrap();
        assert_eq!(min_a, 900);
        assert!(min_a >= shim.leg_b.consumed_input.max(900));
    }
    #[test]
    fn scanner_defaults_match_risk_config_defaults() {
        let risk = RiskConfig::default();
        let limits = TxExecutionLimits::from(&risk);
        assert_eq!(limits, TxExecutionLimits::scanner_defaults());
    }

    #[test]
    fn risk_config_overrides_propagate_into_limits() {
        let risk = RiskConfig {
            max_slippage_bps: 120,
            min_net_profit_raw: 7,
            compute_unit_limit: 900_000,
            loaded_accounts_data_size_limit: 1024,
            ..RiskConfig::default()
        };
        let limits = TxExecutionLimits::from(&risk);
        assert_eq!(limits.max_slippage_bps, 120);
        assert_eq!(limits.min_net_profit_raw, 7);
        assert_eq!(limits.compute_unit_limit, 900_000);
        assert_eq!(limits.loaded_accounts_data_size_limit, 1024);
    }

    #[test]
    fn engine_risk_path_and_scanner_env_path_produce_identical_min_outputs() {
        let plan = ArbPlan {
            loop_def: ArbLoop {
                flash_reserve: Pubkey::new_unique(),
                loan_mint: Pubkey::new_unique(),
                pool_a: Pubkey::new_unique(),
                pool_b: Pubkey::new_unique(),
            },
            loan_amount: 100,
            flash_terms: FlashLoanTerms {
                principal: 100,
                repay_amount: 100,
                origination_fee: 1,
                mint: Pubkey::new_unique(),
                required_accounts: Vec::new(),
                provenance: provenance(),
            },
            leg_a: quote(900),
            leg_b: quote(1_000),
            leg_a_direction: LegDirection {
                swap_for_y: SwapForY::X_TO_Y,
                input_mint: Pubkey::new_unique(),
                output_mint: Pubkey::new_unique(),
            },
            leg_b_direction: LegDirection {
                swap_for_y: SwapForY::Y_TO_X,
                input_mint: Pubkey::new_unique(),
                output_mint: Pubkey::new_unique(),
            },
            total_repayment: 101,
            cost_lamports: 99,
            gross_profit_raw: 1_000,
            net_profit_raw: 802,
            fee_ledger: FeeLedger::new(),
            provenance: provenance(),
        };

        for (slippage_bps, min_net_profit_raw) in [(50u64, 1i128), (0, 0), (120, 7), (250, 999)] {
            let risk = RiskConfig {
                max_slippage_bps: slippage_bps,
                min_net_profit_raw,
                ..RiskConfig::default()
            };
            let engine_limits = TxExecutionLimits::from(&risk);
            let mut scanner_limits = TxExecutionLimits::scanner_defaults();
            scanner_limits.max_slippage_bps = slippage_bps.clamp(0, 5_000);
            scanner_limits.min_net_profit_raw = min_net_profit_raw;

            assert_eq!(engine_limits, scanner_limits);
            assert_eq!(
                engine_limits.closing_min_outputs(&plan).unwrap(),
                scanner_limits.closing_min_outputs(&plan).unwrap(),
                "engine and scanner must derive identical min_amount_out floors"
            );
            assert_eq!(
                engine_limits.compute_unit_limit,
                scanner_limits.compute_unit_limit
            );
            assert_eq!(
                engine_limits.loaded_accounts_data_size_limit,
                scanner_limits.loaded_accounts_data_size_limit
            );
        }
    }

    fn provenance() -> QuoteProvenance {
        QuoteProvenance {
            slot: Slot(7),
            provider: ProviderId::new("unit-test"),
            account_digests: Vec::new(),
            computed_at_ns: UnixTimestampNs(1),
        }
    }

    fn quote(amount_out: u64) -> ProtocolQuote {
        ProtocolQuote {
            amount_out,
            consumed_input: 100,
            fee: 1,
            protocol_fee: 0,
            creator_fee: 0,
            fee_mint: Pubkey::default(),
            creator_fee_mint: Pubkey::default(),
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            swap_for_y: SwapForY::X_TO_Y,
            end_bin: None,
            execution_price_x64: None,
            spot_price_x64: None,
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            traversed_aux_accounts: Vec::new(),
            required_accounts: Vec::new(),
            provenance: provenance(),
        }
    }
}
