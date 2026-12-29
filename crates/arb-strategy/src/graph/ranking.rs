use super::topology::MultiHopArbPlan;
use crate::{convert_costs_conservative, ArbLoop, ArbPlan, ExternalCosts};
use arb_errors::{ArbResult, MathError};
use arb_types::FeeComponent;
use solana_pubkey::Pubkey;

/// Composite deterministic ranking key for comparing multi-hop plans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteRankingScore {
    /// Net profit in raw loan-mint units; higher ranks first.
    pub net_profit_raw: i128,
    /// Worst per-hop price impact in bps (unknown impact is `i32::MAX`); lower ranks first.
    pub max_price_impact_bps: i32,
    /// Total distinct accounts the route requires; fewer ranks first.
    pub total_required_accounts: usize,
    /// Number of swaps in the route; fewer ranks first.
    pub hop_count: usize,
    /// Slot of the snapshot the plan was quoted from; newer ranks first on ties.
    pub snapshot_slot: u64,
}

impl MultiHopArbPlan {
    /// Pre-flash-fee gross edge (`final_out - borrowed principal`).
    pub fn gross_edge_raw(&self) -> Option<i128> {
        self.gross_profit_raw
            .checked_add(i128::from(self.flash_terms.origination_fee))
    }

    /// Canonical net profit in lamports (single accounting currency for
    /// cross-route ranking). `None` when no valuation ratio is available.
    pub fn net_profit_lamports(&self, raw_per_lamport: Option<(u64, u64)>) -> Option<i128> {
        crate::costs::convert_loan_raw_to_lamports(self.net_profit_raw, raw_per_lamport)
    }

    /// Canonical gross profit in lamports.
    pub fn gross_profit_lamports(&self, raw_per_lamport: Option<(u64, u64)>) -> Option<i128> {
        crate::costs::convert_loan_raw_to_lamports(self.gross_profit_raw, raw_per_lamport)
    }

    /// Product of each hop's pre-trade marginal spot rate, in Q64.64 raw units.
    /// Missing spot data in any hop keeps the composed route price unknown.
    pub fn route_spot_price_x64(&self) -> Option<u128> {
        const Q64: u128 = 1u128 << 64;
        self.legs.iter().try_fold(Q64, |composed, leg| {
            let hop_spot = leg.spot_price_x64?;
            arb_math::mul_div_floor(composed, hop_spot, Q64).ok()
        })
    }

    /// Actual end-to-end output/input price, including each hop's fees and transfer fees.
    pub fn route_execution_price_x64(&self) -> Option<u128> {
        let final_output = self.legs.last()?.amount_out;
        arb_math::execution_price_x64(final_output, self.loan_amount)
    }

    /// End-to-end execution shortfall against the composed spot path.
    /// This composes rates; it does not sum per-hop impact percentages.
    pub fn route_price_impact_bps(&self) -> Option<i32> {
        let execution = self.route_execution_price_x64()?;
        let spot = self.route_spot_price_x64()?;
        arb_math::price_impact_bps_from_prices(execution, spot)
    }
    /// Reprice transaction-level lamport costs without changing the exact
    /// protocol quotes, flash-loan terms, or route provenance. External fee
    /// entries are rebuilt so repeated repricing never double-counts them.
    pub fn reprice_external_costs(&mut self, costs: &ExternalCosts) -> ArbResult<()> {
        let cost_lamports = costs.total_lamports()?;
        let cost_in_loan_units = convert_costs_conservative(
            cost_lamports,
            &self.route.loan_mint,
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

    /// 2-pool projection of this multi-hop plan for the V1-only executor
    /// surface (`Executor::execute` admission, observability, pending
    /// tracking). `pool_a`/`leg_a` are the first hop and `pool_b`/`leg_b` the
    /// closing hop; all totals are the exact multi-hop values, so every risk
    /// check on the shim is conservative and consistent with the real route.
    pub fn execution_shim(&self) -> ArbPlan {
        let hop_count = self.route.hops.len();
        ArbPlan {
            loop_def: ArbLoop {
                flash_reserve: self.route.flash_reserve,
                loan_mint: self.route.loan_mint,
                pool_a: self.route.hops[0].pool,
                pool_b: self.route.hops[hop_count - 1].pool,
            },
            loan_amount: self.loan_amount,
            flash_terms: self.flash_terms.clone(),
            leg_a: self.legs[0].clone(),
            leg_b: self.legs[hop_count - 1].clone(),
            leg_a_direction: self.route.hops[0].direction,
            leg_b_direction: self.route.hops[hop_count - 1].direction,
            total_repayment: self.total_repayment,
            cost_lamports: self.cost_lamports,
            gross_profit_raw: self.gross_profit_raw,
            net_profit_raw: self.net_profit_raw,
            fee_ledger: self.fee_ledger.clone(),
            provenance: self.provenance.clone(),
        }
    }

    /// Deterministic ranking key for this plan (unknown price impact ranks worst as `i32::MAX`), compared as documented on `rank_multi_hop_plans`.
    pub fn ranking_score(&self) -> RouteRankingScore {
        RouteRankingScore {
            net_profit_raw: self.net_profit_raw,
            // Unknown impact is worst-ranked, never treated as a perfect 0 bps quote.
            max_price_impact_bps: self.max_price_impact_bps.unwrap_or(i32::MAX),
            total_required_accounts: self.total_required_accounts,
            hop_count: self.route.hops.len(),
            snapshot_slot: self.provenance.slot.0,
        }
    }
}

/// Rank evaluated multi-hop plans from best to worst:
/// 1. Higher `net_profit_raw`
/// 2. Lower `max_price_impact_bps`
/// 3. Fewer `total_required_accounts` (V1 64-account & size safety)
/// 4. Fewer `hop_count` (lower CU / failure surface)
/// 5. Newer `snapshot_slot`
pub fn rank_multi_hop_plans(plans: &mut [MultiHopArbPlan]) {
    plans.sort_by(|a, b| {
        let sa = a.ranking_score();
        let sb = b.ranking_score();
        sb.net_profit_raw
            .cmp(&sa.net_profit_raw)
            .then_with(|| sa.max_price_impact_bps.cmp(&sb.max_price_impact_bps))
            .then_with(|| sa.total_required_accounts.cmp(&sb.total_required_accounts))
            .then_with(|| sa.hop_count.cmp(&sb.hop_count))
            .then_with(|| sb.snapshot_slot.cmp(&sa.snapshot_slot))
    });
}
