//! Composition and exact profit evaluation of a two-pool DLMM flash-loan
//! arbitrage loop (docs/04).
//!
//! Pipeline: borrow `A` of mint X from kLend -> swap X->Y on pool 1 -> swap
//! Y->X on pool 2 -> repay `A + origination_fee`.
//!
//! `net_X = final_X - principal_X - kamino_fee_X - converted_lamport_costs_X`.
//! Every cost is counted exactly once; a cost that cannot be valued is a
//! rejection, never an omission. All arithmetic is integer with checked
//! intermediates; no floating point in decisions.

pub mod analytical;
mod marginal_stepper;

use arb_errors::{ArbError, ArbResult, MathError, RiskRejection};
use arb_protocol_interface::{DexAdapter, FlashLoanSource, FlashLoanTerms, ProtocolQuote};
use arb_types::{
    now_unix_ns, FeeComponent, FeeLedger, QuoteProvenance, SnapshotView, SwapForY, UnixTimestampNs,
};
use solana_pubkey::Pubkey;

pub mod bamos;
pub mod clmm_dlmm;
pub mod costs;
pub mod evaluation;
pub mod graph;
pub mod optimizer;
pub mod risk;
pub mod segments;
pub mod single_bin;
pub mod slot_cadence;
pub mod tx_limits;

pub use graph::{
    bellman_best_cycle, converge_multi_hop_tip_with_sizing, evaluate_multi_hop_route,
    optimize_bellman_loan_amount, optimize_multi_hop_loan_amount, rank_multi_hop_plans,
    BellmanSearchOptions, BellmanSearchReport, BellmanSizingReport, MultiHopArbPlan, MultiHopRoute,
    MultiHopSizingReport, MultiHopTipConvergence, PoolEdge, RouteGraph, RouteHop,
    RouteRankingScore,
};

/// External per-transaction costs the executor intends to pay. Each component
/// is recorded in the plan's fee ledger exactly once and converted
/// conservatively (ceiling) into loan-mint units before being subtracted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalCosts {
    /// Base transaction fee (lamports).
    pub network_fee_lamports: u64,
    /// Compute-budget priority fee (lamports).
    pub priority_fee_lamports: u64,
    /// Validator/Jito tip (lamports).
    pub tip_lamports: u64,
    /// Valuation of one lamport in loan-mint raw units as `num / den`.
    /// `None` is only acceptable when all lamport costs are zero.
    pub raw_per_lamport: Option<(u64, u64)>,
}

impl ExternalCosts {
    /// Total lamports paid, checked.
    pub fn total_lamports(&self) -> Result<u64, arb_errors::MathError> {
        arb_math::checked_add(
            arb_math::checked_add(self.network_fee_lamports, self.priority_fee_lamports)?,
            self.tip_lamports,
        )
    }
}

/// Topology of one candidate arbitrage loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArbLoop {
    /// kLend reserve providing the flash loan.
    pub flash_reserve: Pubkey,
    /// Loan asset mint (must equal the reserve's liquidity mint).
    pub loan_mint: Pubkey,
    /// First DLMM pool: loan_mint -> mid_mint.
    pub pool_a: Pubkey,
    /// Second DLMM pool: mid_mint -> loan_mint.
    pub pool_b: Pubkey,
}

/// Direction of one pool leg, derived from pool mints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegDirection {
    pub swap_for_y: SwapForY,
    pub input_mint: Pubkey,
    pub output_mint: Pubkey,
}

/// Full evaluation of one loop at one loan size, with all costs accounted.
#[derive(Debug, Clone)]
pub struct ArbPlan {
    pub loop_def: ArbLoop,
    pub loan_amount: u64,
    pub flash_terms: FlashLoanTerms,
    pub leg_a: ProtocolQuote,
    pub leg_b: ProtocolQuote,
    pub leg_a_direction: LegDirection,
    pub leg_b_direction: LegDirection,
    /// Repayment required in raw loan-mint units (principal + origination fee).
    pub total_repayment: u64,
    /// External lamport costs counted into net profit (network + priority + tip).
    pub cost_lamports: u64,
    /// `final_X - total_repayment` (>= 0 for a feasible loop).
    pub gross_profit_raw: i128,
    /// Conservative net profit in raw loan-mint units after lamport costs.
    pub net_profit_raw: i128,
    /// Fee breakdown for observability and reconciliation only. Swap and
    /// Token-2022 fees already affect each quote's net `amount_out`; this
    /// ledger must never be subtracted from `net_profit_raw` again.
    pub fee_ledger: FeeLedger,
    /// Combined provenance of the state used for all quotes.
    pub provenance: QuoteProvenance,
}

impl ArbPlan {
    /// Reprice transaction-level lamport costs while preserving the exact AMM
    /// quotes, flash-loan terms and state provenance. Safe for dynamic tip
    /// changes because the tip does not alter either swap's input/output.
    /// External fee entries are rebuilt so repeated calls cannot double-count.
    pub fn reprice_external_costs(&mut self, costs: &ExternalCosts) -> ArbResult<()> {
        let cost_lamports = costs.total_lamports()?;
        let cost_in_loan_units = convert_costs_conservative(
            cost_lamports,
            &self.loop_def.loan_mint,
            costs.raw_per_lamport,
        )?;
        let cost_in_loan_i128 =
            i128::try_from(cost_in_loan_units).map_err(|_| MathError::NotU64)?;
        let net_profit_raw = self
            .gross_profit_raw
            .checked_sub(cost_in_loan_i128)
            .ok_or(MathError::SubUnderflow)?;

        self.fee_ledger.retain_non_lamport_denominated();
        if costs.network_fee_lamports > 0 {
            self.fee_ledger.add(
                FeeComponent::NetworkFeeLamports,
                costs.network_fee_lamports,
                Pubkey::default(),
            );
        }
        if costs.priority_fee_lamports > 0 {
            self.fee_ledger.add(
                FeeComponent::PriorityFeeLamports,
                costs.priority_fee_lamports,
                Pubkey::default(),
            );
        }
        if costs.tip_lamports > 0 {
            self.fee_ledger.add(
                FeeComponent::JitoTipLamports,
                costs.tip_lamports,
                Pubkey::default(),
            );
        }
        self.cost_lamports = cost_lamports;
        self.net_profit_raw = net_profit_raw;
        Ok(())
    }
}

/// Derive a leg direction from pool mints. The leg must consume `input_mint`;
/// when `expected_output_mint` is `Some`, the pool must produce exactly that
/// mint (used for the closing leg); anything else is a topology error.
pub fn derive_leg_direction(
    dex: &dyn DexAdapter,
    pool: &Pubkey,
    view: &SnapshotView,
    input_mint: &Pubkey,
    expected_output_mint: Option<&Pubkey>,
) -> ArbResult<LegDirection> {
    let pair = dex.pool_mints(pool, view)?;
    let swap_for_y = if pair.x == *input_mint {
        if let Some(expected) = expected_output_mint {
            if pair.y != *expected {
                return Err(ArbError::Routing(format!(
                    "pool {pool}: mints ({}, {}) do not connect {} -> {}",
                    pair.x, pair.y, input_mint, expected
                )));
            }
        }
        SwapForY::X_TO_Y
    } else if pair.y == *input_mint {
        if let Some(expected) = expected_output_mint {
            if pair.x != *expected {
                return Err(ArbError::Routing(format!(
                    "pool {pool}: mints ({}, {}) do not connect {} -> {}",
                    pair.x, pair.y, input_mint, expected
                )));
            }
        }
        SwapForY::Y_TO_X
    } else {
        return Err(ArbError::Routing(format!(
            "pool {pool}: input mint {input_mint} not in pool"
        )));
    };
    let output_mint = if swap_for_y.0 { pair.y } else { pair.x };
    Ok(LegDirection {
        swap_for_y,
        input_mint: *input_mint,
        output_mint,
    })
}

/// Convert lamport costs into loan-asset units, conservatively rounding up.
/// `raw_per_lamport = num / den` expressed as a fraction of loan-mint raw
/// units per lamport. Rejects when costs exist but no valuation is available.
pub fn convert_costs_conservative(
    cost_lamports: u64,
    loan_mint: &Pubkey,
    raw_per_lamport: Option<(u64, u64)>,
) -> ArbResult<u128> {
    if cost_lamports == 0 {
        return Ok(0);
    }
    match raw_per_lamport {
        Some((num, den)) if num > 0 && den > 0 => {
            arb_math::mul_div_ceil(u128::from(cost_lamports), u128::from(num), u128::from(den))
                .map_err(ArbError::from)
        }
        _ => Err(ArbError::Risk(RiskRejection::UnknownFeeInput(format!(
            "lamport cost {cost_lamports} cannot be valued in {loan_mint}: no price provided"
        )))),
    }
}

/// Resolve the effective minimum net profit in the borrowed mint's raw units.
/// The optional lamport floor is denominated in WSOL raw units (1 WSOL =
/// 1_000_000_000 lamports), so the same fresh valuation used for external
/// costs converts it into the loan mint with conservative ceiling rounding.
/// The raw-mint floor remains a compatible lower bound.
pub fn effective_min_net_profit_raw(
    min_net_profit_raw: i128,
    min_net_profit_lamports: u64,
    loan_mint: &Pubkey,
    raw_per_lamport: Option<(u64, u64)>,
) -> ArbResult<i128> {
    if min_net_profit_raw < 0 || min_net_profit_raw > i128::from(u64::MAX) {
        return Err(ArbError::Risk(RiskRejection::UnknownFeeInput(
            "raw minimum net-profit floor must fit u64 and cannot be negative".into(),
        )));
    }
    if min_net_profit_lamports == 0 {
        return Ok(min_net_profit_raw);
    }
    let converted =
        convert_costs_conservative(min_net_profit_lamports, loan_mint, raw_per_lamport)?;
    let converted = i128::try_from(converted).map_err(|_| MathError::NotU64)?;
    Ok(min_net_profit_raw.max(converted))
}

/// Two pools that trade the same mint must record the same token program and
/// the same decimals. A missing identity is a rejection, not a skip.
pub(crate) fn require_same_mint_identity(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    mint: &Pubkey,
    left_pool: &Pubkey,
    right_pool: &Pubkey,
) -> ArbResult<()> {
    let left = dex.mint_identity(left_pool, view, mint)?;
    let right = dex.mint_identity(right_pool, view, mint)?;
    if left != right {
        return Err(ArbError::Routing(format!(
            "mint {mint} identity mismatch: pool {left_pool} program {} decimals {} vs pool {right_pool} program {} decimals {}",
            left.token_program, left.decimals, right.token_program, right.decimals
        )));
    }
    Ok(())
}

/// Pre-resolved, loan-size-invariant loop directions and mint-identity checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedLoopDirections {
    pub dir_a: LegDirection,
    pub dir_b: LegDirection,
}

/// Resolve and validate loop topology, leg directions, and mint identities
/// once per `(loop_def, view)` so candidate-sizing searches do not repeat
/// invariant pool/mint decodes for every loan amount.
pub(crate) fn resolve_loop_directions(
    loop_def: &ArbLoop,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
) -> ArbResult<ResolvedLoopDirections> {
    if loop_def.pool_a == loop_def.pool_b {
        return Err(ArbError::Routing(format!(
            "pool_a and pool_b cannot be identical ({})",
            loop_def.pool_a
        )));
    }

    let dir_a = derive_leg_direction(dex, &loop_def.pool_a, view, &loop_def.loan_mint, None)?;

    // The mid mint must differ from the loan mint; otherwise the loop is a
    // self-swap and cannot create profit.
    if dir_a.output_mint == loop_def.loan_mint {
        return Err(ArbError::Routing(
            "leg A output equals the loan mint; loop is degenerate".into(),
        ));
    }

    // Resolve pool B before comparing mint identity. A pool that does not
    // list the mint is a routing disconnect, not an identity mismatch.
    let dir_b = derive_leg_direction(
        dex,
        &loop_def.pool_b,
        view,
        &dir_a.output_mint,
        Some(&loop_def.loan_mint),
    )?;
    require_same_mint_identity(
        dex,
        view,
        &loop_def.loan_mint,
        &loop_def.pool_a,
        &loop_def.pool_b,
    )?;
    require_same_mint_identity(
        dex,
        view,
        &dir_a.output_mint,
        &loop_def.pool_a,
        &loop_def.pool_b,
    )?;

    Ok(ResolvedLoopDirections { dir_a, dir_b })
}

/// Evaluate the full loop at `loan_amount` on a coherent view.
/// `costs` are the external per-transaction costs (network + priority + tip)
/// the executor intends to pay; each component is recorded in the plan's fee
/// ledger and converted into loan-mint units conservatively (ceiling).
#[allow(clippy::too_many_arguments)]
pub fn evaluate_loop(
    loop_def: &ArbLoop,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_amount: u64,
    costs: &ExternalCosts,
) -> ArbResult<ArbPlan> {
    let resolved = resolve_loop_directions(loop_def, dex, view)?;
    evaluate_loop_with_directions(
        loop_def,
        &resolved,
        flash_source,
        dex,
        view,
        loan_amount,
        costs,
    )
}

/// Reject a quote that did not debit the complete exact-in input. Multi-hop
/// graph evaluation already enforces this contract; the fixed two-leg path
/// must enforce the same invariant before composing repayment and PnL.
fn validate_full_input_consumption(
    leg: &str,
    requested_input: u64,
    quote: &ProtocolQuote,
) -> ArbResult<()> {
    if quote.consumed_input != requested_input {
        return Err(ArbError::Routing(format!(
            "{leg} exact-in quote consumed {} raw units, but the route supplied {requested_input}; partial input consumption is unsupported",
            quote.consumed_input
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_loop_with_directions(
    loop_def: &ArbLoop,
    resolved: &ResolvedLoopDirections,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_amount: u64,
    costs: &ExternalCosts,
) -> ArbResult<ArbPlan> {
    if loan_amount == 0 {
        return Err(ArbError::Protocol("loan amount is zero".into()));
    }

    let flash_terms = flash_source.flash_loan_terms(&loop_def.flash_reserve, view, loan_amount)?;
    if flash_terms.mint != loop_def.loan_mint {
        return Err(ArbError::Routing(format!(
            "reserve liquidity mint {} does not match loop loan mint {}",
            flash_terms.mint, loop_def.loan_mint
        )));
    }

    let dir_a = resolved.dir_a;
    let dir_b = resolved.dir_b;

    let leg_a = dex.quote_exact_in(&loop_def.pool_a, view, loan_amount, dir_a.swap_for_y)?;
    validate_full_input_consumption("leg A", loan_amount, &leg_a)?;
    if leg_a.amount_out == 0 {
        return Err(ArbError::Routing(
            "leg A produces zero output; pool has no liquidity in range".into(),
        ));
    }
    let leg_b = dex.quote_exact_in(&loop_def.pool_b, view, leg_a.amount_out, dir_b.swap_for_y)?;
    validate_full_input_consumption("leg B", leg_a.amount_out, &leg_b)?;
    if leg_b.amount_out == 0 {
        return Err(ArbError::Routing(
            "leg B produces zero output; swap size is below the executable minimum".into(),
        ));
    }

    let total_repayment = flash_terms.total_repayment().map_err(ArbError::from)?;
    let cost_lamports = costs.total_lamports()?;
    // Both quote.amount_out values are already net of the fees charged by
    // their adapters. Therefore DEX/transfer fee ledger entries below are
    // diagnostic only; only flash repayment and external lamport costs are
    // subtracted here.
    let gross = i128::from(leg_b.amount_out) - i128::from(total_repayment);
    let cost_in_loan_units =
        convert_costs_conservative(cost_lamports, &loop_def.loan_mint, costs.raw_per_lamport)?;
    let net = gross - i128::try_from(cost_in_loan_units).map_err(|_| MathError::NotU64)?;

    let mut fee_ledger = FeeLedger::new();
    for (quote, direction) in [(&leg_a, &dir_a), (&leg_b, &dir_b)] {
        fee_ledger.add(FeeComponent::DexFee, quote.fee, quote.fee_mint);
        fee_ledger.add(
            FeeComponent::DexProtocolFee,
            quote.protocol_fee,
            quote.fee_mint,
        );
        fee_ledger.add(
            FeeComponent::DexCreatorFee,
            quote.creator_fee,
            quote.creator_fee_mint,
        );
        fee_ledger.add(
            FeeComponent::TokenTransferFee,
            quote.input_transfer_fee,
            direction.input_mint,
        );
        fee_ledger.add(
            FeeComponent::TokenTransferFee,
            quote.output_transfer_fee,
            direction.output_mint,
        );
    }
    fee_ledger.add(
        FeeComponent::KaminoOriginationFee,
        flash_terms.origination_fee,
        loop_def.loan_mint,
    );
    if costs.network_fee_lamports > 0 {
        fee_ledger.add(
            FeeComponent::NetworkFeeLamports,
            costs.network_fee_lamports,
            Pubkey::default(),
        );
    }
    if costs.priority_fee_lamports > 0 {
        fee_ledger.add(
            FeeComponent::PriorityFeeLamports,
            costs.priority_fee_lamports,
            Pubkey::default(),
        );
    }
    if costs.tip_lamports > 0 {
        fee_ledger.add(
            FeeComponent::JitoTipLamports,
            costs.tip_lamports,
            Pubkey::default(),
        );
    }

    let provenance = combined_provenance(
        &view.clock,
        UnixTimestampNs(now_unix_ns().0),
        [
            &flash_terms.provenance,
            &leg_a.provenance,
            &leg_b.provenance,
        ],
    );

    Ok(ArbPlan {
        loop_def: loop_def.clone(),
        loan_amount,
        flash_terms,
        leg_a,
        leg_b,
        leg_a_direction: dir_a,
        leg_b_direction: dir_b,
        total_repayment,
        cost_lamports,
        gross_profit_raw: gross,
        net_profit_raw: net,
        fee_ledger,
        provenance,
    })
}

/// Merge provenances: earliest slot, digests of all inputs (deduplicated).
pub fn combined_provenance<'a>(
    clock: &arb_types::ClockContext,
    computed_at_ns: UnixTimestampNs,
    provenances: impl IntoIterator<Item = &'a QuoteProvenance>,
) -> QuoteProvenance {
    let mut digests: Vec<(Pubkey, u64)> = Vec::with_capacity(16);
    let mut slot: Option<arb_types::Slot> = None;
    for p in provenances {
        slot = Some(match slot {
            Some(cur) => cur.min(p.slot),
            None => p.slot,
        });
        digests.extend_from_slice(&p.account_digests);
    }
    digests.sort_unstable();
    digests.dedup();
    QuoteProvenance {
        slot: slot.unwrap_or(clock.slot),
        provider: arb_types::ProviderId::new("strategy-composition"),
        account_digests: digests,
        computed_at_ns,
    }
}

#[cfg(test)]
mod external_cost_repricing_tests {
    use super::*;
    use arb_types::{ProviderId, Slot};

    fn provenance() -> QuoteProvenance {
        QuoteProvenance {
            slot: Slot(7),
            provider: ProviderId::new("unit-test"),
            account_digests: Vec::new(),
            computed_at_ns: UnixTimestampNs(1),
        }
    }

    fn quote() -> ProtocolQuote {
        ProtocolQuote {
            amount_out: 100,
            consumed_input: 100,
            fee: 1,
            protocol_fee: 0,
            creator_fee: 0,
            fee_mint: Pubkey::default(),
            creator_fee_mint: Pubkey::default(),
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            spot_price_x64: None,
            execution_price_x64: None,
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            swap_for_y: SwapForY::X_TO_Y,
            end_bin: None,
            traversed_aux_accounts: Vec::new(),
            required_accounts: Vec::new(),
            provenance: provenance(),
        }
    }

    fn plan() -> ArbPlan {
        let mint = Pubkey::new_unique();
        let mut fee_ledger = FeeLedger::new();
        fee_ledger.add(FeeComponent::DexFee, 2, mint);
        fee_ledger.add(FeeComponent::NetworkFeeLamports, 99, Pubkey::default());
        ArbPlan {
            loop_def: ArbLoop {
                flash_reserve: Pubkey::new_unique(),
                loan_mint: mint,
                pool_a: Pubkey::new_unique(),
                pool_b: Pubkey::new_unique(),
            },
            loan_amount: 100,
            flash_terms: FlashLoanTerms {
                principal: 100,
                repay_amount: 100,
                origination_fee: 1,
                mint,
                required_accounts: Vec::new(),
                provenance: provenance(),
            },
            leg_a: quote(),
            leg_b: quote(),
            leg_a_direction: LegDirection {
                swap_for_y: SwapForY::X_TO_Y,
                input_mint: mint,
                output_mint: Pubkey::new_unique(),
            },
            leg_b_direction: LegDirection {
                swap_for_y: SwapForY::Y_TO_X,
                input_mint: Pubkey::new_unique(),
                output_mint: mint,
            },
            total_repayment: 101,
            cost_lamports: 99,
            gross_profit_raw: 1_000,
            net_profit_raw: 802,
            fee_ledger,
            provenance: provenance(),
        }
    }

    #[test]
    fn dynamic_tip_repricing_preserves_quote_fees_and_replaces_external_costs() {
        let mut plan = plan();
        let costs = ExternalCosts {
            network_fee_lamports: 5,
            priority_fee_lamports: 2,
            tip_lamports: 3,
            raw_per_lamport: Some((2, 1)),
        };
        plan.reprice_external_costs(&costs).unwrap();
        assert_eq!(plan.cost_lamports, 10);
        assert_eq!(plan.net_profit_raw, 980);
        assert_eq!(plan.fee_ledger.total_lamports(), 10);
        assert_eq!(plan.fee_ledger.total_for(&plan.loop_def.loan_mint), 2);

        let updated = ExternalCosts {
            tip_lamports: 5,
            ..costs
        };
        plan.reprice_external_costs(&updated).unwrap();
        assert_eq!(plan.cost_lamports, 12);
        assert_eq!(plan.net_profit_raw, 976);
        assert_eq!(plan.fee_ledger.total_lamports(), 12);
        assert_eq!(
            plan.fee_ledger
                .entries()
                .iter()
                .filter(|entry| entry.component == FeeComponent::JitoTipLamports)
                .count(),
            1,
        );
    }

    #[test]
    fn repricing_rejects_unvalued_nonzero_lamport_costs_without_mutation() {
        let mut plan = plan();
        let original_cost = plan.cost_lamports;
        let original_net = plan.net_profit_raw;
        let result = plan.reprice_external_costs(&ExternalCosts {
            network_fee_lamports: 5,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            raw_per_lamport: None,
        });
        assert!(result.is_err());
        assert_eq!(plan.cost_lamports, original_cost);
        assert_eq!(plan.net_profit_raw, original_net);
    }
}

#[cfg(test)]
mod mint_identity_tests {
    use super::require_same_mint_identity;
    use arb_errors::ArbResult;
    use arb_protocol_interface::{DexAdapter, DiscoveredKeys, MintIdentity, ProtocolQuote};
    use arb_types::{ClockContext, Slot, SnapshotView};
    use solana_instruction::Instruction;
    use solana_pubkey::Pubkey;
    use std::collections::HashMap;

    struct IdentityDex {
        left: MintIdentity,
        right: MintIdentity,
        left_pool: Pubkey,
    }

    impl DexAdapter for IdentityDex {
        fn program_id(&self) -> Pubkey {
            Pubkey::default()
        }
        fn pool_mints(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
        ) -> ArbResult<arb_types::TokenPair> {
            Err(arb_errors::ArbError::Protocol("unused".into()))
        }
        fn discover_account_keys(
            &self,
            _pool: &Pubkey,
            _bootstrap: &SnapshotView,
            _swap_for_y: arb_types::SwapForY,
        ) -> ArbResult<DiscoveredKeys> {
            Err(arb_errors::ArbError::Protocol("unused".into()))
        }
        fn quote_exact_in(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _amount_in: u64,
            _swap_for_y: arb_types::SwapForY,
        ) -> ArbResult<ProtocolQuote> {
            Err(arb_errors::ArbError::Protocol("unused".into()))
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
            Err(arb_errors::ArbError::Protocol("unused".into()))
        }
        fn mint_identity(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
            _mint: &Pubkey,
        ) -> ArbResult<MintIdentity> {
            Ok(if *pool == self.left_pool {
                self.left
            } else {
                self.right
            })
        }
    }

    fn view() -> SnapshotView {
        SnapshotView::new(
            ClockContext {
                slot: Slot(1),
                epoch: 0,
                unix_timestamp: 0,
            },
            HashMap::new(),
        )
    }

    #[test]
    fn matching_mint_program_and_decimals_pass() {
        let left_pool = Pubkey::new_unique();
        let identity = MintIdentity {
            token_program: Pubkey::new_unique(),
            decimals: 6,
        };
        let dex = IdentityDex {
            left: identity,
            right: identity,
            left_pool,
        };
        require_same_mint_identity(
            &dex,
            &view(),
            &Pubkey::new_unique(),
            &left_pool,
            &Pubkey::new_unique(),
        )
        .unwrap();
    }

    #[test]
    fn different_decimals_or_token_program_reject_the_route() {
        let left_pool = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let dex = IdentityDex {
            left: MintIdentity {
                token_program: program,
                decimals: 9,
            },
            right: MintIdentity {
                token_program: program,
                decimals: 6,
            },
            left_pool,
        };
        let err = require_same_mint_identity(
            &dex,
            &view(),
            &Pubkey::new_unique(),
            &left_pool,
            &Pubkey::new_unique(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("identity mismatch"), "{err}");
    }
}

/// Shared WSOL-equivalent profit-floor conversion tests.
#[cfg(test)]
mod min_profit_floor_tests {
    use super::effective_min_net_profit_raw;
    use solana_pubkey::Pubkey;

    #[test]
    fn wsol_identity_floor_matches_lamports_and_respects_raw_floor() {
        let wsol = super::costs::WSOL_MINT;
        assert!(matches!(
            effective_min_net_profit_raw(1, 10_000, &wsol, Some((1, 1))),
            Ok(value) if value == 10_000
        ));
        assert!(matches!(
            effective_min_net_profit_raw(12_000, 10_000, &wsol, Some((1, 1))),
            Ok(value) if value == 12_000
        ));
    }

    #[test]
    fn non_wsol_floor_uses_conservative_ceiling_conversion() {
        let mint = Pubkey::new_unique();
        assert!(matches!(
            effective_min_net_profit_raw(1, 101, &mint, Some((5, 2))),
            Ok(value) if value == 253
        ));
    }

    #[test]
    fn positive_reference_floor_rejects_missing_or_invalid_price() {
        let mint = Pubkey::new_unique();
        assert!(effective_min_net_profit_raw(1, 10_000, &mint, None).is_err());
        assert!(effective_min_net_profit_raw(1, 10_000, &mint, Some((1, 0))).is_err());
    }

    #[test]
    fn zero_reference_floor_keeps_legacy_raw_threshold_without_an_oracle() {
        let mint = Pubkey::new_unique();
        assert!(matches!(
            effective_min_net_profit_raw(42, 0, &mint, None),
            Ok(value) if value == 42
        ));
    }
}

#[cfg(test)]
mod quote_input_contract_tests {
    use super::{validate_full_input_consumption, ProtocolQuote, UnixTimestampNs};
    use arb_types::{ProviderId, QuoteProvenance, Slot, SwapForY};
    use solana_pubkey::Pubkey;

    fn quote(consumed_input: u64) -> ProtocolQuote {
        ProtocolQuote {
            amount_out: 90,
            consumed_input,
            fee: 0,
            fee_mint: Pubkey::default(),
            protocol_fee: 0,
            creator_fee: 0,
            creator_fee_mint: Pubkey::default(),
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            spot_price_x64: None,
            execution_price_x64: None,
            price_impact_bps: None,
            next_initialized_tick: None,
            swap_for_y: SwapForY::X_TO_Y,
            end_bin: None,
            traversed_aux_accounts: Vec::new(),
            required_accounts: Vec::new(),
            provenance: QuoteProvenance {
                slot: Slot(1),
                provider: ProviderId::new("quote-input-contract-test"),
                account_digests: Vec::new(),
                computed_at_ns: UnixTimestampNs(1),
            },
        }
    }

    #[test]
    fn exact_in_quote_must_debit_the_complete_requested_input() {
        assert!(validate_full_input_consumption("leg A", 100, &quote(100)).is_ok());

        let error = validate_full_input_consumption("leg B", 100, &quote(99))
            .expect_err("partial exact-in quote must be rejected");
        let message = error.to_string();
        assert!(message.contains("leg B"), "{message}");
        assert!(message.contains("consumed 99"), "{message}");
        assert!(message.contains("supplied 100"), "{message}");
    }
}
