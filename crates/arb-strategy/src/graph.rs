//! Multi-pool directed graph arbitrage discovery, chained exact quoting,
//! composite route ranking, and bounded input optimization.
//!
//! Unlike the fixed 2-pool [`crate::ArbLoop`], [`RouteGraph`] models tokens as
//! nodes and directional pool swaps as edges so it discovers both 2-pool cycles
//! (`X -> Y -> X` and `Y -> X -> Y`) and multi-hop cycles (`A -> B -> C -> A`
//! up to `max_hops`). Every hop feeds the exact integer output of the previous
//! hop (`A_{i+1} = Q_{i+1}(A_i)`); a pool cannot appear twice in the same path.

use crate::{
    combined_provenance, convert_costs_conservative, derive_leg_direction,
    optimizer::{generate_candidates, SizingBounds},
    require_same_mint_identity, ArbLoop, ArbPlan, ExternalCosts, LegDirection,
};
use arb_errors::{ArbError, ArbResult, MathError};
use arb_protocol_interface::{
    DexAdapter, FlashLoanSource, FlashLoanTerms, PoolMechanism, ProtocolQuote,
};
use arb_types::{
    now_unix_ns, FeeComponent, FeeLedger, QuoteProvenance, SnapshotView, SwapForY, UnixTimestampNs,
};
use solana_pubkey::Pubkey;
use std::collections::{HashMap, HashSet};

/// Hard ceiling on cycle hops so graph DFS and transaction compilation remain
/// bounded in hot paths.
pub const MAX_ROUTE_HOPS: usize = 6;

/// One directed swap edge inside [`RouteGraph`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolEdge {
    pub pool: Pubkey,
    pub input_mint: Pubkey,
    pub output_mint: Pubkey,
    pub swap_for_y: SwapForY,
    pub mechanism: PoolMechanism,
    /// Fee-free marginal output/input rate `(num, den)` when known.
    pub marginal_rate: Option<(u128, u128)>,
}

/// Directed multigraph: token mints as vertices, directional pool swaps as edges.
#[derive(Debug, Clone, Default)]
pub struct RouteGraph {
    adjacency: HashMap<Pubkey, Vec<PoolEdge>>,
    pool_keys: HashSet<Pubkey>,
    pool_count: usize,
}

impl RouteGraph {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add both swap directions (`X -> Y` and `Y -> X`) of a pool from an
    /// already-hydrated [`SnapshotView`], skipping pools whose mints or state
    /// cannot be decoded.
    pub fn add_pool_from_view(
        &mut self,
        pool: Pubkey,
        dex: &dyn DexAdapter,
        view: &SnapshotView,
    ) -> ArbResult<()> {
        let pair = dex.pool_mints(&pool, view)?;
        if pair.x == pair.y {
            return Err(ArbError::Routing(format!(
                "pool {pool} has identical mints {}",
                pair.x
            )));
        }
        let mechanism = dex.mechanism(&pool, view);
        let rate_xy = dex
            .depth_profile(&pool, view, SwapForY::X_TO_Y)
            .and_then(|d| d.rate());
        let rate_yx = dex
            .depth_profile(&pool, view, SwapForY::Y_TO_X)
            .and_then(|d| d.rate());
        self.add_bidirectional_pool(pool, pair.x, pair.y, mechanism, rate_xy, rate_yx);
        Ok(())
    }

    /// Register both directions (`X -> Y` and `Y -> X`) of `pool`.
    pub fn add_bidirectional_pool(
        &mut self,
        pool: Pubkey,
        mint_x: Pubkey,
        mint_y: Pubkey,
        mechanism: PoolMechanism,
        rate_xy: Option<(u128, u128)>,
        rate_yx: Option<(u128, u128)>,
    ) {
        if mint_x == mint_y || !self.pool_keys.insert(pool) {
            return;
        }
        let edges_xy = self.adjacency.entry(mint_x).or_default();
        if !edges_xy
            .iter()
            .any(|e| e.pool == pool && e.swap_for_y == SwapForY::X_TO_Y)
        {
            edges_xy.push(PoolEdge {
                pool,
                input_mint: mint_x,
                output_mint: mint_y,
                swap_for_y: SwapForY::X_TO_Y,
                mechanism,
                marginal_rate: rate_xy,
            });
        }
        let edges_yx = self.adjacency.entry(mint_y).or_default();
        if !edges_yx
            .iter()
            .any(|e| e.pool == pool && e.swap_for_y == SwapForY::Y_TO_X)
        {
            edges_yx.push(PoolEdge {
                pool,
                input_mint: mint_y,
                output_mint: mint_x,
                swap_for_y: SwapForY::Y_TO_X,
                mechanism,
                marginal_rate: rate_yx,
            });
        }
        self.pool_count = self.pool_keys.len();
    }

    pub fn node_count(&self) -> usize {
        self.adjacency.len()
    }

    pub fn pool_count(&self) -> usize {
        self.pool_count
    }

    pub fn edges_from(&self, mint: &Pubkey) -> &[PoolEdge] {
        self.adjacency.get(mint).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Discover simple arbitrage cycles starting and ending at `loan_mint`
    /// with `2 <= hops <= max_hops`, never repeating a pool or intermediate
    /// vertex inside one route.
    pub fn discover_cycles(
        &self,
        flash_reserve: Pubkey,
        loan_mint: Pubkey,
        max_hops: usize,
        max_routes: usize,
    ) -> Vec<MultiHopRoute> {
        let bounded_hops = max_hops.clamp(2, MAX_ROUTE_HOPS);
        if max_routes == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut path: Vec<RouteHop> = Vec::with_capacity(bounded_hops);
        let mut used_pools: HashSet<Pubkey> = HashSet::with_capacity(bounded_hops);
        let mut visited_mints: HashSet<Pubkey> = HashSet::with_capacity(bounded_hops);
        visited_mints.insert(loan_mint);

        self.dfs_cycles(
            flash_reserve,
            loan_mint,
            loan_mint,
            bounded_hops,
            max_routes,
            &mut path,
            &mut used_pools,
            &mut visited_mints,
            &mut out,
        );
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn dfs_cycles(
        &self,
        flash_reserve: Pubkey,
        loan_mint: Pubkey,
        current_mint: Pubkey,
        max_hops: usize,
        max_routes: usize,
        path: &mut Vec<RouteHop>,
        used_pools: &mut HashSet<Pubkey>,
        visited_mints: &mut HashSet<Pubkey>,
        out: &mut Vec<MultiHopRoute>,
    ) {
        if out.len() >= max_routes {
            return;
        }
        for edge in self.edges_from(&current_mint) {
            if out.len() >= max_routes {
                return;
            }
            if used_pools.contains(&edge.pool) {
                continue;
            }
            let hop = RouteHop {
                pool: edge.pool,
                direction: LegDirection {
                    swap_for_y: edge.swap_for_y,
                    input_mint: edge.input_mint,
                    output_mint: edge.output_mint,
                },
            };

            if edge.output_mint == loan_mint {
                if !path.is_empty() {
                    let mut hops = path.clone();
                    hops.push(hop);
                    out.push(MultiHopRoute {
                        flash_reserve,
                        loan_mint,
                        hops,
                    });
                }
                continue;
            }

            if path.len() + 1 >= max_hops || visited_mints.contains(&edge.output_mint) {
                continue;
            }

            used_pools.insert(edge.pool);
            visited_mints.insert(edge.output_mint);
            path.push(hop);
            self.dfs_cycles(
                flash_reserve,
                loan_mint,
                edge.output_mint,
                max_hops,
                max_routes,
                path,
                used_pools,
                visited_mints,
                out,
            );
            path.pop();
            visited_mints.remove(&edge.output_mint);
            used_pools.remove(&edge.pool);
        }
    }
}

/// One hop inside a [`MultiHopRoute`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteHop {
    pub pool: Pubkey,
    pub direction: LegDirection,
}

/// Ordered cycle of `N >= 2` swaps starting and ending at `loan_mint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiHopRoute {
    pub flash_reserve: Pubkey,
    pub loan_mint: Pubkey,
    pub hops: Vec<RouteHop>,
}

/// Exact evaluated multi-hop flash-loan arbitrage plan.
#[derive(Debug, Clone)]
pub struct MultiHopArbPlan {
    pub route: MultiHopRoute,
    pub loan_amount: u64,
    pub flash_terms: FlashLoanTerms,
    pub legs: Vec<ProtocolQuote>,
    pub total_repayment: u64,
    pub cost_lamports: u64,
    pub gross_profit_raw: i128,
    pub net_profit_raw: i128,
    pub max_price_impact_bps: Option<i32>,
    pub total_required_accounts: usize,
    pub fee_ledger: FeeLedger,
    pub provenance: QuoteProvenance,
}

/// Evaluate a multi-hop route at `loan_amount` by chaining exact DEX quotes:
/// `A1 = Q1(A0)`, `A2 = Q2(A1)`, ..., `Final = Qn(An-1)`.
pub fn evaluate_multi_hop_route(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_amount: u64,
    costs: &ExternalCosts,
) -> ArbResult<MultiHopArbPlan> {
    if loan_amount == 0 {
        return Err(ArbError::Protocol("loan amount is zero".into()));
    }
    if route.hops.len() < 2 {
        return Err(ArbError::Routing(format!(
            "multi-hop route requires at least 2 hops, got {}",
            route.hops.len()
        )));
    }
    if route.hops.len() > MAX_ROUTE_HOPS {
        return Err(ArbError::Routing(format!(
            "multi-hop route has {} hops exceeding max {MAX_ROUTE_HOPS}",
            route.hops.len()
        )));
    }
    require_same_mint_identity(
        dex,
        view,
        &route.loan_mint,
        &route.hops[0].pool,
        &route.hops[route.hops.len() - 1].pool,
    )?;

    let mut seen_pools = HashSet::with_capacity(route.hops.len());
    for (idx, hop) in route.hops.iter().enumerate() {
        if !seen_pools.insert(hop.pool) {
            return Err(ArbError::Routing(format!(
                "pool {} repeated inside multi-hop route at hop {idx}",
                hop.pool
            )));
        }
    }

    let flash_terms = flash_source.flash_loan_terms(&route.flash_reserve, view, loan_amount)?;
    if flash_terms.mint != route.loan_mint {
        return Err(ArbError::Routing(format!(
            "reserve liquidity mint {} does not match route loan mint {}",
            flash_terms.mint, route.loan_mint
        )));
    }

    let mut legs = Vec::with_capacity(route.hops.len());
    let mut current_amount = loan_amount;
    let mut current_mint = route.loan_mint;
    let mut fee_ledger = FeeLedger::new();
    let mut max_price_impact_bps: Option<i32> = None;
    let mut unique_accounts: HashSet<Pubkey> = HashSet::new();
    for key in &flash_terms.required_accounts {
        unique_accounts.insert(*key);
    }

    for (idx, hop) in route.hops.iter().enumerate() {
        let expected_out = if idx + 1 == route.hops.len() {
            Some(&route.loan_mint)
        } else {
            None
        };
        if idx > 0 {
            require_same_mint_identity(
                dex,
                view,
                &current_mint,
                &route.hops[idx - 1].pool,
                &hop.pool,
            )?;
        }
        let verified_dir = derive_leg_direction(dex, &hop.pool, view, &current_mint, expected_out)?;
        if idx > 0 {
            require_same_mint_identity(
                dex,
                view,
                &current_mint,
                &route.hops[idx - 1].pool,
                &hop.pool,
            )?;
        }
        if idx + 1 == route.hops.len() {
            require_same_mint_identity(
                dex,
                view,
                &route.loan_mint,
                &route.hops[0].pool,
                &hop.pool,
            )?;
        }
        if verified_dir != hop.direction {
            return Err(ArbError::Routing(format!(
                "hop {idx} pool {} direction mismatch: expected {:?} ({} -> {}), got {:?} ({} -> {})",
                hop.pool,
                verified_dir.swap_for_y,
                verified_dir.input_mint,
                verified_dir.output_mint,
                hop.direction.swap_for_y,
                hop.direction.input_mint,
                hop.direction.output_mint,
            )));
        }
        let quote = dex.quote_exact_in(&hop.pool, view, current_amount, verified_dir.swap_for_y)?;
        if quote.amount_out == 0 {
            return Err(ArbError::Routing(format!(
                "hop {idx} pool {} produced zero output",
                hop.pool
            )));
        }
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
            verified_dir.input_mint,
        );
        fee_ledger.add(
            FeeComponent::TokenTransferFee,
            quote.output_transfer_fee,
            verified_dir.output_mint,
        );
        if let Some(impact) = quote.price_impact_bps {
            max_price_impact_bps = Some(max_price_impact_bps.map_or(impact, |m| m.max(impact)));
        }
        for key in &quote.required_accounts {
            unique_accounts.insert(*key);
        }
        current_amount = quote.amount_out;
        current_mint = verified_dir.output_mint;
        legs.push(quote);
    }

    if current_mint != route.loan_mint {
        return Err(ArbError::Routing(format!(
            "multi-hop route did not close back to loan mint {}: ended at {current_mint}",
            route.loan_mint
        )));
    }

    let total_repayment = flash_terms.total_repayment().map_err(ArbError::from)?;
    let cost_lamports = costs.total_lamports()?;
    let gross = i128::from(current_amount) - i128::from(total_repayment);
    let cost_in_loan_units =
        convert_costs_conservative(cost_lamports, &route.loan_mint, costs.raw_per_lamport)?;
    let net = gross - i128::try_from(cost_in_loan_units).map_err(|_| MathError::NotU64)?;

    fee_ledger.add(
        FeeComponent::KaminoOriginationFee,
        flash_terms.origination_fee,
        route.loan_mint,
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
        std::iter::once(&flash_terms.provenance).chain(legs.iter().map(|l| &l.provenance)),
    );

    Ok(MultiHopArbPlan {
        route: route.clone(),
        loan_amount,
        flash_terms,
        legs,
        total_repayment,
        cost_lamports,
        gross_profit_raw: gross,
        net_profit_raw: net,
        max_price_impact_bps,
        total_required_accounts: unique_accounts.len(),
        fee_ledger,
        provenance,
    })
}

/// Composite deterministic ranking key for comparing multi-hop plans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteRankingScore {
    pub net_profit_raw: i128,
    pub max_price_impact_bps: i32,
    pub total_required_accounts: usize,
    pub hop_count: usize,
    pub snapshot_slot: u64,
}

impl MultiHopArbPlan {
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

    pub fn ranking_score(&self) -> RouteRankingScore {
        RouteRankingScore {
            net_profit_raw: self.net_profit_raw,
            max_price_impact_bps: self.max_price_impact_bps.unwrap_or(0),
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

/// Sizing result for a multi-hop route.
#[derive(Debug, Clone)]
pub struct MultiHopSizingReport {
    pub plan: MultiHopArbPlan,
    pub min_profitable_input: Option<u64>,
    pub max_safe_input: u64,
    pub evaluated: usize,
    pub infeasible: usize,
}

/// Bounded integer sizing search (coarse grid + local refinement) for a
/// [`MultiHopRoute`].
pub fn optimize_multi_hop_loan_amount(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    costs: &ExternalCosts,
) -> ArbResult<MultiHopSizingReport> {
    if bounds.min_loan_amount == 0 || bounds.min_loan_amount > bounds.max_loan_amount {
        return Err(ArbError::Optimizer(format!(
            "invalid multi-hop sizing bounds [{}, {}]",
            bounds.min_loan_amount, bounds.max_loan_amount
        )));
    }
    let budget_total = if max_candidates == 0 {
        64
    } else {
        max_candidates
    };
    let grid = generate_candidates(bounds.min_loan_amount, bounds.max_loan_amount, budget_total);
    struct SearchState {
        memo: HashMap<u64, Option<MultiHopArbPlan>>,
        best_amount: Option<u64>,
        best_net: Option<i128>,
        min_profitable_input: Option<u64>,
        max_safe_input: u64,
        evaluated: usize,
        infeasible: usize,
        budget: usize,
    }
    let mut state = SearchState {
        memo: HashMap::with_capacity(budget_total),
        best_amount: None,
        best_net: None,
        min_profitable_input: None,
        max_safe_input: 0,
        evaluated: 0,
        infeasible: 0,
        budget: budget_total,
    };

    let probe = |amount: u64, st: &mut SearchState| {
        if st.budget == 0 || st.memo.contains_key(&amount) {
            return;
        }
        st.budget -= 1;
        match evaluate_multi_hop_route(route, flash_source, dex, view, amount, costs) {
            Ok(plan) => {
                st.evaluated += 1;
                st.max_safe_input = st.max_safe_input.max(amount);
                if plan.net_profit_raw > 0 {
                    st.min_profitable_input =
                        Some(st.min_profitable_input.map_or(amount, |m| m.min(amount)));
                }
                if st.best_net.is_none_or(|b| plan.net_profit_raw > b) {
                    st.best_net = Some(plan.net_profit_raw);
                    st.best_amount = Some(amount);
                }
                st.memo.insert(amount, Some(plan));
            }
            Err(_) => {
                st.infeasible += 1;
                st.memo.insert(amount, None);
            }
        }
    };

    for amount in grid {
        probe(amount, &mut state);
    }

    if state.budget > 0 && state.best_amount.is_some() {
        let mut step = ((bounds.max_loan_amount - bounds.min_loan_amount) / 4).max(1);
        while state.budget > 0 && step >= 1 {
            let current = state.best_amount.expect("checked above");
            let before = state.best_net;
            for cand in [
                current.saturating_sub(step).max(bounds.min_loan_amount),
                current.saturating_add(step).min(bounds.max_loan_amount),
            ] {
                probe(cand, &mut state);
            }
            if state.best_net == before {
                step /= 2;
            }
        }
    }

    let chosen = state.best_amount.ok_or_else(|| {
        ArbError::Optimizer(format!(
            "no feasible multi-hop loan amount in [{}, {}]: evaluated {}, infeasible {}",
            bounds.min_loan_amount, bounds.max_loan_amount, state.evaluated, state.infeasible
        ))
    })?;
    let plan = state.memo.remove(&chosen).flatten().ok_or_else(|| {
        ArbError::Optimizer("winning multi-hop candidate missing from cache".into())
    })?;

    Ok(MultiHopSizingReport {
        plan,
        min_profitable_input: state.min_profitable_input,
        max_safe_input: state.max_safe_input,
        evaluated: state.evaluated,
        infeasible: state.infeasible,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_protocol_interface::{DiscoveredKeys, PoolDepth};
    use arb_types::{AccountSnapshot, ClockContext, ProviderId, Slot, TokenPair, WriteVersion};
    use solana_instruction::Instruction;
    use std::sync::Arc;

    struct GraphMockDex {
        program: Pubkey,
        pools: HashMap<Pubkey, (Pubkey, Pubkey, u128, u128)>,
    }

    impl DexAdapter for GraphMockDex {
        fn program_id(&self) -> Pubkey {
            self.program
        }
        fn pool_mints(&self, pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
            let (x, y, _, _) = self.pools[pool];
            Ok(TokenPair { x, y })
        }
        fn mint_identity(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _mint: &Pubkey,
        ) -> ArbResult<arb_protocol_interface::MintIdentity> {
            Ok(arb_protocol_interface::MintIdentity {
                token_program: Pubkey::default(),
                decimals: 9,
            })
        }
        fn depth_profile(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
            swap_for_y: SwapForY,
        ) -> Option<PoolDepth> {
            let (_, _, rate_xy_bps, rate_yx_bps) = self.pools.get(pool)?;
            let rate = if swap_for_y.0 {
                *rate_xy_bps
            } else {
                *rate_yx_bps
            };
            Some(PoolDepth {
                absorbable_input: 10_000_000,
                marginal_rate: (rate, 10_000),
                first_step_depth: 10_000_000,
                step_bps: 10,
            })
        }
        fn discover_account_keys(
            &self,
            pool: &Pubkey,
            _bootstrap: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> ArbResult<DiscoveredKeys> {
            Ok(DiscoveredKeys {
                required: vec![*pool],
                optional: vec![],
            })
        }
        fn quote_exact_in(
            &self,
            pool: &Pubkey,
            view: &SnapshotView,
            amount_in: u64,
            swap_for_y: SwapForY,
        ) -> ArbResult<ProtocolQuote> {
            let (_, _, rate_xy_bps, rate_yx_bps) = self.pools[pool];
            let rate = if swap_for_y.0 {
                rate_xy_bps
            } else {
                rate_yx_bps
            };
            let out = u64::try_from((u128::from(amount_in) * rate) / 10_000).unwrap_or(u64::MAX);
            Ok(ProtocolQuote {
                amount_out: out,
                consumed_input: amount_in,
                fee: 0,
                fee_mint: self.pools[pool].0,
                protocol_fee: 0,
                creator_fee: 0,
                creator_fee_mint: self.pools[pool].0,
                creator_fee_on_output: false,
                input_transfer_fee: 0,
                output_transfer_fee: 0,
                execution_price_x64: Some((rate << 64) / 10_000),
                price_impact_bps: Some(10),
                next_initialized_tick: None,
                swap_for_y,
                end_bin: None,
                traversed_aux_accounts: vec![],
                required_accounts: vec![*pool],
                provenance: QuoteProvenance::from_snapshots(
                    &view.clock,
                    UnixTimestampNs(0),
                    vec![],
                ),
            })
        }
        fn build_swap_instruction(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
            _quote: &ProtocolQuote,
            _min_out: u64,
            _user: &Pubkey,
            _in: &Pubkey,
            _out: &Pubkey,
        ) -> ArbResult<Instruction> {
            Ok(Instruction::new_with_bytes(
                self.program,
                pool.as_ref(),
                vec![],
            ))
        }
    }

    struct ZeroFlash {
        program: Pubkey,
        mint: Pubkey,
    }
    impl FlashLoanSource for ZeroFlash {
        fn program_id(&self) -> Pubkey {
            self.program
        }
        fn flash_loan_terms(
            &self,
            reserve: &Pubkey,
            view: &SnapshotView,
            amount: u64,
        ) -> ArbResult<FlashLoanTerms> {
            Ok(FlashLoanTerms {
                principal: amount,
                repay_amount: amount,
                origination_fee: 1,
                mint: self.mint,
                required_accounts: vec![*reserve],
                provenance: QuoteProvenance::from_snapshots(
                    &view.clock,
                    UnixTimestampNs(0),
                    vec![],
                ),
            })
        }
        fn build_flash_instructions(
            &self,
            _r: &Pubkey,
            _v: &SnapshotView,
            _t: &FlashLoanTerms,
            _u: &Pubkey,
            _d: &Pubkey,
            _s: &Pubkey,
            _i: u8,
        ) -> ArbResult<(Instruction, Instruction)> {
            Ok((
                Instruction::new_with_bytes(self.program, &[1], vec![]),
                Instruction::new_with_bytes(self.program, &[2], vec![]),
            ))
        }
        fn required_accounts(&self, reserve: &Pubkey, _v: &SnapshotView) -> ArbResult<Vec<Pubkey>> {
            Ok(vec![*reserve])
        }
    }

    fn view_for(pools: &[Pubkey], owner: Pubkey) -> SnapshotView {
        let map = pools
            .iter()
            .map(|p| {
                (
                    *p,
                    AccountSnapshot {
                        pubkey: *p,
                        owner,
                        data: Arc::from(&[0u8; 8][..]),
                        slot: Slot(55),
                        write_version: WriteVersion(1),
                        provider: ProviderId::new("test"),
                        received_at_ns: UnixTimestampNs(0),
                    },
                )
            })
            .collect();
        SnapshotView::new(
            ClockContext {
                slot: Slot(55),
                epoch: 0,
                unix_timestamp: 1_700_000_000,
            },
            map,
        )
    }

    #[test]
    fn directed_graph_discovers_two_pool_and_three_pool_cycles_without_repeating_pools() {
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let mint_c = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let p_ab_1 = Pubkey::new_unique();
        let p_ab_2 = Pubkey::new_unique();
        let p_bc = Pubkey::new_unique();
        let p_ca = Pubkey::new_unique();

        let mut graph = RouteGraph::new();
        graph.add_bidirectional_pool(
            p_ab_1,
            mint_a,
            mint_b,
            PoolMechanism::SingleBinLadder,
            None,
            None,
        );
        graph.add_bidirectional_pool(
            p_ab_2,
            mint_a,
            mint_b,
            PoolMechanism::SingleBinLadder,
            None,
            None,
        );
        graph.add_bidirectional_pool(
            p_bc,
            mint_b,
            mint_c,
            PoolMechanism::SingleBinLadder,
            None,
            None,
        );
        graph.add_bidirectional_pool(
            p_ca,
            mint_c,
            mint_a,
            PoolMechanism::SingleBinLadder,
            None,
            None,
        );

        let routes = graph.discover_cycles(reserve, mint_a, 3, 20);
        // Should discover both 2-pool directions (p_ab_1 -> p_ab_2 and p_ab_2 -> p_ab_1)
        // AND 3-hop triangles (p_ab_1 -> p_bc -> p_ca, p_ab_2 -> p_bc -> p_ca).
        assert!(routes
            .iter()
            .any(|r| r.hops.len() == 2 && r.hops[0].pool == p_ab_1 && r.hops[1].pool == p_ab_2));
        assert!(routes
            .iter()
            .any(|r| r.hops.len() == 2 && r.hops[0].pool == p_ab_2 && r.hops[1].pool == p_ab_1));
        assert!(routes.iter().any(|r| r.hops.len() == 3
            && r.hops[0].pool == p_ab_1
            && r.hops[1].pool == p_bc
            && r.hops[2].pool == p_ca));
        for r in &routes {
            let unique: HashSet<Pubkey> = r.hops.iter().map(|h| h.pool).collect();
            assert_eq!(unique.len(), r.hops.len(), "no repeated pools in cycle");
        }
    }

    #[test]
    fn duplicate_pool_registration_keeps_graph_pool_count_and_edges_idempotent() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let pool = Pubkey::new_unique();
        let mut graph = RouteGraph::new();

        for _ in 0..5 {
            graph.add_bidirectional_pool(
                pool,
                mint_x,
                mint_y,
                PoolMechanism::SingleBinLadder,
                None,
                None,
            );
        }

        assert_eq!(graph.pool_count(), 1);
        assert_eq!(
            graph
                .edges_from(&mint_x)
                .iter()
                .filter(|edge| edge.pool == pool)
                .count(),
            1
        );
        assert_eq!(
            graph
                .edges_from(&mint_y)
                .iter()
                .filter(|edge| edge.pool == pool)
                .count(),
            1
        );
    }

    #[test]
    fn three_hop_evaluation_chains_exact_hop_outputs_and_ranks_and_sizes() {
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let mint_c = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let p_ab = Pubkey::new_unique();
        let p_bc = Pubkey::new_unique();
        let p_ca = Pubkey::new_unique();

        // A -> B: 1.1x (11_000 bps), B -> C: 1.1x (11_000 bps), C -> A: 1.0x (10_000 bps) => 1.21x cycle!
        let mut pools = HashMap::new();
        pools.insert(p_ab, (mint_a, mint_b, 11_000, 9_000));
        pools.insert(p_bc, (mint_b, mint_c, 11_000, 9_000));
        pools.insert(p_ca, (mint_c, mint_a, 10_000, 9_000));
        let dex = GraphMockDex { program, pools };
        let flash = ZeroFlash {
            program,
            mint: mint_a,
        };
        let view = view_for(&[p_ab, p_bc, p_ca], program);

        let mut graph = RouteGraph::new();
        graph.add_pool_from_view(p_ab, &dex, &view).unwrap();
        graph.add_pool_from_view(p_bc, &dex, &view).unwrap();
        graph.add_pool_from_view(p_ca, &dex, &view).unwrap();
        let routes = graph.discover_cycles(reserve, mint_a, 3, 10);
        assert_eq!(routes.len(), 2, "forward and reverse triangle cycles");
        let forward_route = routes
            .iter()
            .find(|r| r.hops[0].pool == p_ab)
            .expect("forward A->B->C->A route");

        let costs = ExternalCosts {
            network_fee_lamports: 5_000,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            raw_per_lamport: Some((1, 1)),
        };
        let plan =
            evaluate_multi_hop_route(forward_route, &flash, &dex, &view, 100_000, &costs).unwrap();
        // 100_000 * 1.1 = 110_000; * 1.1 = 121_000; * 1.0 = 121_000; - 100_001 repay = 20_999 gross; - 5_000 = 15_999 net
        assert_eq!(plan.legs[0].amount_out, 110_000);
        assert_eq!(plan.legs[1].amount_out, 121_000);
        assert_eq!(plan.legs[2].amount_out, 121_000);
        assert_eq!(plan.gross_profit_raw, 20_999);
        assert_eq!(plan.net_profit_raw, 15_999);

        let sizing = optimize_multi_hop_loan_amount(
            forward_route,
            &flash,
            &dex,
            &view,
            SizingBounds {
                min_loan_amount: 10_000,
                max_loan_amount: 200_000,
            },
            16,
            &costs,
        )
        .unwrap();
        assert_eq!(sizing.plan.loan_amount, 200_000);
        assert!(sizing.min_profitable_input.is_some());
        assert_eq!(sizing.max_safe_input, 200_000);

        let mut plans = vec![plan, sizing.plan];
        rank_multi_hop_plans(&mut plans);
        assert!(plans[0].net_profit_raw >= plans[1].net_profit_raw);
    }

    #[test]
    fn multi_hop_rejects_repeated_pool() {
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let pool = Pubkey::new_unique();
        let mut pools = HashMap::new();
        pools.insert(pool, (mint_a, mint_b, 10_000, 10_000));
        let dex = GraphMockDex { program, pools };
        let flash = ZeroFlash {
            program,
            mint: mint_a,
        };
        let view = view_for(&[pool], program);

        let route = MultiHopRoute {
            flash_reserve: reserve,
            loan_mint: mint_a,
            hops: vec![
                RouteHop {
                    pool,
                    direction: LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: mint_a,
                        output_mint: mint_b,
                    },
                },
                RouteHop {
                    pool,
                    direction: LegDirection {
                        swap_for_y: SwapForY::Y_TO_X,
                        input_mint: mint_b,
                        output_mint: mint_a,
                    },
                },
            ],
        };
        let costs = ExternalCosts {
            network_fee_lamports: 0,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            raw_per_lamport: None,
        };
        let err = evaluate_multi_hop_route(&route, &flash, &dex, &view, 1_000, &costs).unwrap_err();
        assert!(err.to_string().contains("repeated"), "{err}");
    }

    #[test]
    fn execution_shim_projects_first_and_last_hops_with_exact_totals() {
        let loan_mint = Pubkey::new_unique();
        let flash_reserve = Pubkey::new_unique();
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let pool_c = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let mint_c = Pubkey::new_unique();
        let provenance = QuoteProvenance {
            slot: Slot(7),
            provider: ProviderId::new("unit-test"),
            account_digests: Vec::new(),
            computed_at_ns: UnixTimestampNs(1),
        };
        let leg = |amount_out: u64| ProtocolQuote {
            amount_out,
            consumed_input: 100,
            fee: 0,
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
            price_impact_bps: None,
            next_initialized_tick: None,
            traversed_aux_accounts: Vec::new(),
            required_accounts: Vec::new(),
            provenance: provenance.clone(),
        };
        let hop = |pool: Pubkey, input_mint: Pubkey, output_mint: Pubkey| RouteHop {
            pool,
            direction: LegDirection {
                swap_for_y: SwapForY::X_TO_Y,
                input_mint,
                output_mint,
            },
        };
        let plan = MultiHopArbPlan {
            route: MultiHopRoute {
                flash_reserve,
                loan_mint,
                hops: vec![
                    hop(pool_a, loan_mint, mint_b),
                    hop(pool_b, mint_b, mint_c),
                    hop(pool_c, mint_c, loan_mint),
                ],
            },
            loan_amount: 1_000,
            flash_terms: arb_protocol_interface::FlashLoanTerms {
                principal: 1_000,
                repay_amount: 1_001,
                origination_fee: 1,
                mint: loan_mint,
                required_accounts: Vec::new(),
                provenance: provenance.clone(),
            },
            legs: vec![leg(990), leg(1_020), leg(1_050)],
            total_repayment: 1_001,
            cost_lamports: 50,
            gross_profit_raw: 49,
            net_profit_raw: 20,
            max_price_impact_bps: Some(12),
            total_required_accounts: 24,
            fee_ledger: FeeLedger::new(),
            provenance,
        };

        let shim = plan.execution_shim();
        assert_eq!(shim.loop_def.flash_reserve, flash_reserve);
        assert_eq!(shim.loop_def.loan_mint, loan_mint);
        assert_eq!(shim.loop_def.pool_a, pool_a);
        assert_eq!(shim.loop_def.pool_b, pool_c);
        assert_eq!(shim.leg_a.amount_out, 990);
        assert_eq!(shim.leg_b.amount_out, 1_050);
        assert_eq!(shim.leg_a_direction.input_mint, loan_mint);
        assert_eq!(shim.leg_b_direction.output_mint, loan_mint);
        assert_eq!(shim.loan_amount, 1_000);
        assert_eq!(shim.total_repayment, 1_001);
        assert_eq!(shim.cost_lamports, 50);
        assert_eq!(shim.gross_profit_raw, 49);
        assert_eq!(shim.net_profit_raw, 20);
    }
}
