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
    optimizer::{adaptive_candidate_budget, generate_candidates, SizingBounds},
    require_same_mint_identity,
    segments::{interval_interior_samples, INTERVAL_SAMPLES_PER_INTERVAL, MAX_INTERVAL_SAMPLES},
    ArbLoop, ArbPlan, ExternalCosts, LegDirection,
};
use arb_errors::{ArbError, ArbResult, MathError};
use arb_protocol_interface::{
    DexAdapter, FlashLoanSource, FlashLoanTerms, PoolDepth, PoolMechanism, ProtocolQuote,
};
use arb_types::{
    now_unix_ns, FeeComponent, FeeLedger, QuoteProvenance, SnapshotView, SwapForY, UnixTimestampNs,
};
use solana_pubkey::Pubkey;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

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
fn validate_multi_hop_route_topology(
    route: &MultiHopRoute,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
) -> ArbResult<()> {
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
    let mut current_mint = route.loan_mint;
    for (idx, hop) in route.hops.iter().enumerate() {
        if !seen_pools.insert(hop.pool) {
            return Err(ArbError::Routing(format!(
                "pool {} repeated inside multi-hop route at hop {idx}",
                hop.pool
            )));
        }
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
        current_mint = verified_dir.output_mint;
    }

    if current_mint != route.loan_mint {
        return Err(ArbError::Routing(format!(
            "multi-hop route did not close back to loan mint {}: ended at {current_mint}",
            route.loan_mint
        )));
    }
    Ok(())
}

/// Evaluate a multi-hop route at `loan_amount` on a coherent [`SnapshotView`]:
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
    validate_multi_hop_route_topology(route, dex, view)?;
    evaluate_multi_hop_route_validated(route, flash_source, dex, view, loan_amount, costs)
}

fn evaluate_multi_hop_route_validated(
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

    let flash_terms = flash_source.flash_loan_terms(&route.flash_reserve, view, loan_amount)?;
    flash_terms.validate()?;
    if flash_terms.principal != loan_amount {
        return Err(ArbError::Routing(format!(
            "flash-loan principal {} does not match requested loan amount {loan_amount}",
            flash_terms.principal
        )));
    }
    if flash_terms.mint != route.loan_mint {
        return Err(ArbError::Routing(format!(
            "reserve liquidity mint {} does not match route loan mint {}",
            flash_terms.mint, route.loan_mint
        )));
    }

    let mut legs = Vec::with_capacity(route.hops.len());
    let mut current_amount = loan_amount;
    let mut fee_ledger = FeeLedger::new();
    let mut max_price_impact_bps: Option<i32> = None;
    let mut unique_accounts: HashSet<Pubkey> = HashSet::with_capacity(24);
    for key in &flash_terms.required_accounts {
        unique_accounts.insert(*key);
    }

    for (idx, hop) in route.hops.iter().enumerate() {
        let verified_dir = hop.direction;
        let quote = dex.quote_exact_in(&hop.pool, view, current_amount, verified_dir.swap_for_y)?;
        quote
            .validate_exact_in(
                current_amount,
                &verified_dir.input_mint,
                &verified_dir.output_mint,
                verified_dir.swap_for_y,
            )
            .map_err(|error| {
                ArbError::Routing(format!(
                    "hop {idx} pool {} returned an invalid exact-in quote: {error}",
                    hop.pool
                ))
            })?;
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
        legs.push(quote);
    }

    let total_repayment = flash_terms.total_repayment().map_err(ArbError::from)?;
    let cost_lamports = costs.total_lamports()?;
    let gross = i128::from(current_amount) - i128::from(total_repayment);
    let cost_in_loan_units =
        convert_costs_conservative(cost_lamports, &route.loan_mint, costs.raw_per_lamport)?;
    // Canonical waterfall (see evaluate_loop): identical algebra, one path.
    let gross_edge = gross
        .checked_add(i128::from(flash_terms.origination_fee))
        .ok_or(MathError::AddOverflow)?;
    let net = crate::costs::net_profit_waterfall(
        gross_edge,
        flash_terms.origination_fee,
        i128::try_from(cost_in_loan_units).map_err(|_| MathError::NotU64)?,
    )
    .ok_or(MathError::SubUnderflow)?;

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

type BellmanStateKey = (
    Pubkey,
    u64,
    usize,
    Option<Pubkey>,
    Vec<Pubkey>,
    Vec<Pubkey>,
    Vec<Pubkey>,
);

/// Bellman-search limits for one exact loan amount.
/// Reaching either bound is reported as an incomplete search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BellmanSearchOptions {
    pub max_hops: usize,
    pub max_states: usize,
    pub max_accounts: usize,
}

/// Result of the bounded Bellman search for one borrow amount.
#[derive(Debug, Clone)]
pub struct BellmanSearchReport {
    pub plan: Option<MultiHopArbPlan>,
    pub states_visited: usize,
    pub quotes_attempted: usize,
    pub quote_rejections: usize,
    pub depth_rejections: usize,
    pub memoized_hits: usize,
    pub truncated: bool,
}

/// Bounded dynamic programming over the directed pool graph for a fixed loan
/// amount. Each transition is the adapter's exact-in quote. Depth profiles are
/// finite working-set caps only for DLMM, CLMM and concentrated DAMM ranges.
/// CPMM reserve scales are never treated as hard maximum inputs.
///
/// Bellman recurrence:
/// V(m,a,U,W,h) = max(terminal_net(a), max_e V(m_e,Q_e(a),U+e,W+m_e,h-1))
/// where Q_e is the protocol-specific exact quote.
#[allow(clippy::too_many_arguments)]
pub fn bellman_best_cycle(
    graph: &RouteGraph,
    flash_reserve: Pubkey,
    loan_mint: Pubkey,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_amount: u64,
    costs: &ExternalCosts,
    options: BellmanSearchOptions,
) -> ArbResult<BellmanSearchReport> {
    if loan_amount == 0 {
        return Err(ArbError::Optimizer(
            "Bellman loan amount must be positive".into(),
        ));
    }
    if options.max_states == 0 || options.max_accounts == 0 {
        return Err(ArbError::Optimizer(
            "Bellman max_states and max_accounts must be positive".into(),
        ));
    }
    let max_hops = options.max_hops.clamp(2, MAX_ROUTE_HOPS);
    let flash_terms = flash_source.flash_loan_terms(&flash_reserve, view, loan_amount)?;
    flash_terms.validate()?;
    if flash_terms.mint != loan_mint || flash_terms.principal != loan_amount {
        return Err(ArbError::Routing(
            "Bellman flash-loan terms do not match requested mint and principal".into(),
        ));
    }
    let repayment = flash_terms.total_repayment()?;
    let cost_lamports = costs.total_lamports()?;
    let cost_in_loan =
        convert_costs_conservative(cost_lamports, &loan_mint, costs.raw_per_lamport)?;
    let cost_i128 = i128::try_from(cost_in_loan).map_err(|_| MathError::NotU64)?;

    struct Search<'a> {
        graph: &'a RouteGraph,
        dex: &'a dyn DexAdapter,
        view: &'a SnapshotView,
        loan_mint: Pubkey,
        max_hops: usize,
        max_states: usize,
        max_accounts: usize,
        states_visited: usize,
        quotes_attempted: usize,
        quote_rejections: usize,
        depth_rejections: usize,
        truncated: bool,
        depth_cache: HashMap<(Pubkey, bool), Option<PoolDepth>>,
        seen_states: HashSet<BellmanStateKey>,
        memoized_hits: usize,
        best_net: Option<i128>,
        best_route: Option<MultiHopRoute>,
        best_tie: Option<(usize, usize)>,
        flash_reserve: Pubkey,
    }

    impl Search<'_> {
        #[allow(clippy::too_many_arguments)]
        fn visit(
            &mut self,
            current_mint: Pubkey,
            current_amount: u64,
            path: &mut Vec<RouteHop>,
            visited_pools: &mut HashSet<Pubkey>,
            visited_mints: &mut HashSet<Pubkey>,
            accounts: &mut HashSet<Pubkey>,
            repayment: u64,
            cost_i128: i128,
        ) {
            if self.states_visited >= self.max_states {
                self.truncated = true;
                return;
            }
            // Bellman state identity includes exact amount, remaining hops,
            // last pool (mint-identity continuity), and the visited pool/mint
            // and account closures that constrain all future actions.
            let mut pool_state = visited_pools.iter().copied().collect::<Vec<_>>();
            pool_state.sort_unstable();
            let mut mint_state = visited_mints.iter().copied().collect::<Vec<_>>();
            mint_state.sort_unstable();
            let mut account_state = accounts.iter().copied().collect::<Vec<_>>();
            account_state.sort_unstable();
            let state_key = (
                current_mint,
                current_amount,
                self.max_hops.saturating_sub(path.len()),
                path.last().map(|hop| hop.pool),
                pool_state,
                mint_state,
                account_state,
            );
            if !self.seen_states.insert(state_key) {
                self.memoized_hits += 1;
                return;
            }
            self.states_visited += 1;

            let edge_count = self.graph.edges_from(&current_mint).len();
            for edge_idx in 0..edge_count {
                let edge = self.graph.edges_from(&current_mint)[edge_idx].clone();
                if path.len() >= self.max_hops {
                    break;
                }
                if self.states_visited >= self.max_states {
                    self.truncated = true;
                    break;
                }
                if visited_pools.contains(&edge.pool) {
                    continue;
                }

                let verified = match derive_leg_direction(
                    self.dex,
                    &edge.pool,
                    self.view,
                    &current_mint,
                    Some(&edge.output_mint),
                ) {
                    Ok(direction) if direction.swap_for_y == edge.swap_for_y => direction,
                    _ => {
                        self.quote_rejections += 1;
                        continue;
                    }
                };

                if let Some(previous) = path.last() {
                    if require_same_mint_identity(
                        self.dex,
                        self.view,
                        &current_mint,
                        &previous.pool,
                        &edge.pool,
                    )
                    .is_err()
                    {
                        self.quote_rejections += 1;
                        continue;
                    }
                }

                let depth_key = (edge.pool, edge.swap_for_y.0);
                let depth = *self.depth_cache.entry(depth_key).or_insert_with(|| {
                    self.dex
                        .depth_profile(&edge.pool, self.view, edge.swap_for_y)
                });

                let finite_depth = matches!(
                    edge.mechanism,
                    PoolMechanism::SingleBinLadder
                        | PoolMechanism::ConcentratedTick
                        | PoolMechanism::ConcentratedRange
                );
                if finite_depth
                    && depth.is_some_and(|profile| {
                        profile.absorbable_input > 0
                            && u128::from(current_amount) > profile.absorbable_input
                    })
                {
                    self.depth_rejections += 1;
                    continue;
                }

                self.quotes_attempted += 1;
                let quote = match self.dex.quote_exact_in(
                    &edge.pool,
                    self.view,
                    current_amount,
                    verified.swap_for_y,
                ) {
                    Ok(quote)
                        if quote
                            .validate_exact_in(
                                current_amount,
                                &verified.input_mint,
                                &verified.output_mint,
                                verified.swap_for_y,
                            )
                            .is_ok() =>
                    {
                        quote
                    }
                    _ => {
                        self.quote_rejections += 1;
                        continue;
                    }
                };

                let mut added_accounts = Vec::new();
                for key in &quote.required_accounts {
                    if accounts.insert(*key) {
                        added_accounts.push(*key);
                    }
                }
                if accounts.len() > self.max_accounts {
                    for key in added_accounts {
                        accounts.remove(&key);
                    }
                    self.depth_rejections += 1;
                    continue;
                }

                path.push(RouteHop {
                    pool: edge.pool,
                    direction: LegDirection {
                        swap_for_y: verified.swap_for_y,
                        input_mint: verified.input_mint,
                        output_mint: verified.output_mint,
                    },
                });
                visited_pools.insert(edge.pool);

                if edge.output_mint == self.loan_mint {
                    if path.len() >= 2
                        && require_same_mint_identity(
                            self.dex,
                            self.view,
                            &self.loan_mint,
                            &path[0].pool,
                            &edge.pool,
                        )
                        .is_ok()
                    {
                        let net = i128::from(quote.amount_out) - i128::from(repayment) - cost_i128;
                        let tie = (path.len(), accounts.len());
                        let is_better = self.best_net.is_none_or(|best| {
                            net > best || (net == best && self.best_tie.is_none_or(|b| tie < b))
                        });
                        if is_better {
                            self.best_net = Some(net);
                            self.best_tie = Some(tie);
                            self.best_route = Some(MultiHopRoute {
                                flash_reserve: self.flash_reserve,
                                loan_mint: self.loan_mint,
                                hops: path.clone(),
                            });
                        }
                    }
                } else if path.len() < self.max_hops && !visited_mints.contains(&edge.output_mint) {
                    visited_mints.insert(edge.output_mint);
                    self.visit(
                        edge.output_mint,
                        quote.amount_out,
                        path,
                        visited_pools,
                        visited_mints,
                        accounts,
                        repayment,
                        cost_i128,
                    );
                    visited_mints.remove(&edge.output_mint);
                }

                path.pop();
                visited_pools.remove(&edge.pool);
                for key in added_accounts {
                    accounts.remove(&key);
                }
            }
        }
    }

    let mut accounts: HashSet<Pubkey> = flash_terms.required_accounts.iter().copied().collect();
    if accounts.len() > options.max_accounts {
        return Err(ArbError::Routing(format!(
            "Bellman flash-loan account closure {} exceeds max_accounts {}",
            accounts.len(),
            options.max_accounts
        )));
    }
    let mut search = Search {
        graph,
        dex,
        view,
        loan_mint,
        max_hops,
        max_states: options.max_states,
        max_accounts: options.max_accounts,
        states_visited: 0,
        quotes_attempted: 0,
        quote_rejections: 0,
        depth_rejections: 0,
        truncated: false,
        depth_cache: HashMap::new(),
        seen_states: HashSet::with_capacity(options.max_states),
        memoized_hits: 0,
        best_net: None,
        best_route: None,
        best_tie: None,
        flash_reserve,
    };
    let mut path = Vec::with_capacity(max_hops);
    let mut visited_pools = HashSet::with_capacity(max_hops);
    let mut visited_mints = HashSet::with_capacity(max_hops);
    visited_mints.insert(loan_mint);
    search.visit(
        loan_mint,
        loan_amount,
        &mut path,
        &mut visited_pools,
        &mut visited_mints,
        &mut accounts,
        repayment,
        cost_i128,
    );

    let Some(route) = search.best_route else {
        return Ok(BellmanSearchReport {
            plan: None,
            states_visited: search.states_visited,
            quotes_attempted: search.quotes_attempted,
            quote_rejections: search.quote_rejections,
            depth_rejections: search.depth_rejections,
            memoized_hits: search.memoized_hits,
            truncated: search.truncated,
        });
    };
    let plan = evaluate_multi_hop_route(&route, flash_source, dex, view, loan_amount, costs)?;
    if Some(plan.net_profit_raw) != search.best_net {
        return Err(ArbError::Optimizer(format!(
            "Bellman objective parity mismatch: search={:?}, canonical={}",
            search.best_net, plan.net_profit_raw
        )));
    }

    Ok(BellmanSearchReport {
        plan: Some(plan),
        states_visited: search.states_visited,
        quotes_attempted: search.quotes_attempted,
        quote_rejections: search.quote_rejections,
        depth_rejections: search.depth_rejections,
        memoized_hits: search.memoized_hits,
        truncated: search.truncated,
    })
}

#[derive(Debug, Default)]
struct DepthCandidateCollection {
    /// One independent group per directed edge reached from the loan mint.
    /// Grouping prevents DLMM's many bins from starving boundaries from other pools.
    groups: Vec<Vec<u64>>,
    boundaries_seen: usize,
    boundaries_sampled: usize,
    boundaries_mapped: usize,
    mapping_rejections: usize,
    path_states_visited: usize,
    truncated: bool,
}

fn sample_evenly(values: &[u64], max_items: usize) -> Vec<u64> {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.len() <= max_items {
        return sorted;
    }
    if max_items == 0 {
        return Vec::new();
    }
    if max_items == 1 {
        return vec![sorted[sorted.len() / 2]];
    }
    (0..max_items)
        .map(|index| {
            let source = index * (sorted.len() - 1) / (max_items - 1);
            sorted[source]
        })
        .collect()
}

/// Exact output of a fixed prefix of a route for an initial loan amount.
/// The cache is per prefix and snapshot, so multiple downstream bin/tick/range
/// thresholds reuse the same intermediate exact quotes.
fn cached_prefix_output(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_mint: Pubkey,
    prefix: &[PoolEdge],
    amount_in: u64,
    cache: &mut HashMap<u64, Option<u64>>,
) -> Option<u64> {
    if let Some(cached) = cache.get(&amount_in) {
        return *cached;
    }

    let mut amount = amount_in;
    let mut current_mint = loan_mint;
    let mut previous_pool = None;
    for edge in prefix {
        if edge.input_mint != current_mint {
            cache.insert(amount_in, None);
            return None;
        }
        let direction = match derive_leg_direction(
            dex,
            &edge.pool,
            view,
            &current_mint,
            Some(&edge.output_mint),
        ) {
            Ok(direction) if direction.swap_for_y == edge.swap_for_y => direction,
            _ => {
                cache.insert(amount_in, None);
                return None;
            }
        };
        if let Some(previous) = previous_pool {
            if require_same_mint_identity(dex, view, &current_mint, &previous, &edge.pool).is_err()
            {
                cache.insert(amount_in, None);
                return None;
            }
        }
        let quote = match dex.quote_exact_in(&edge.pool, view, amount, direction.swap_for_y) {
            Ok(quote)
                if quote
                    .validate_exact_in(
                        amount,
                        &direction.input_mint,
                        &direction.output_mint,
                        direction.swap_for_y,
                    )
                    .is_ok() =>
            {
                quote
            }
            _ => {
                cache.insert(amount_in, None);
                return None;
            }
        };
        amount = quote.amount_out;
        current_mint = edge.output_mint;
        previous_pool = Some(edge.pool);
    }
    cache.insert(amount_in, Some(amount));
    Some(amount)
}

/// Convert a downstream pool-input boundary back into the first pool's loan
/// units using exact quotes through the prefix. The inverse is found by
/// monotone integer bisection within the prefix's feasible input interval.
/// Unquotable prefixes are rejected, never converted using marginal-rate math.
fn map_depth_boundary_to_loan(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_mint: Pubkey,
    prefix: &[PoolEdge],
    target_input: u128,
    bounds: SizingBounds,
    cache: &mut HashMap<u64, Option<u64>>,
) -> Option<u64> {
    let target = u64::try_from(target_input).ok()?;
    if prefix.is_empty() {
        return (target >= bounds.min_loan_amount && target <= bounds.max_loan_amount)
            .then_some(target);
    }

    let probes = generate_candidates(bounds.min_loan_amount, bounds.max_loan_amount, 24);
    let seed = probes.into_iter().find(|amount| {
        cached_prefix_output(dex, view, loan_mint, prefix, *amount, cache).is_some()
    })?;
    let seed_output = cached_prefix_output(dex, view, loan_mint, prefix, seed, cache)?;

    let mut feasible_high = bounds.max_loan_amount;
    if cached_prefix_output(dex, view, loan_mint, prefix, feasible_high, cache).is_none() {
        // Exact quotes can reject inputs beyond the finite loaded range.
        // Find the top of the contiguous feasible interval above the seed.
        let mut low = seed;
        let mut high = feasible_high;
        while low.saturating_add(1) < high {
            let mid = low + (high - low) / 2;
            if cached_prefix_output(dex, view, loan_mint, prefix, mid, cache).is_some() {
                low = mid;
            } else {
                high = mid;
            }
        }
        feasible_high = low;
    }

    let high_output = cached_prefix_output(dex, view, loan_mint, prefix, feasible_high, cache)?;
    if high_output < target {
        return None;
    }
    if seed_output >= target {
        return Some(seed);
    }

    let mut low = seed;
    let mut high = feasible_high;
    while low < high {
        let mid = low + (high - low) / 2;
        match cached_prefix_output(dex, view, loan_mint, prefix, mid, cache) {
            Some(output) if output >= target => high = mid,
            Some(_) => low = mid.saturating_add(1),
            None => high = mid.saturating_sub(1),
        }
    }
    cached_prefix_output(dex, view, loan_mint, prefix, low, cache)
        .filter(|output| *output >= target)
        .map(|_| low)
}

#[allow(clippy::too_many_arguments)]
fn collect_depth_candidates_recursive(
    graph: &RouteGraph,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_mint: Pubkey,
    current_mint: Pubkey,
    bounds: SizingBounds,
    max_hops: usize,
    max_path_states: usize,
    prefix: &mut Vec<PoolEdge>,
    visited_pools: &mut HashSet<Pubkey>,
    visited_mints: &mut HashSet<Pubkey>,
    collection: &mut DepthCandidateCollection,
) {
    let mut prefix_cache = HashMap::new();
    for edge in graph.edges_from(&current_mint) {
        if collection.path_states_visited >= max_path_states {
            collection.truncated = true;
            return;
        }
        if prefix.len() >= max_hops
            || visited_pools.contains(&edge.pool)
            || (edge.output_mint != loan_mint && visited_mints.contains(&edge.output_mint))
            || edge.input_mint != current_mint
        {
            continue;
        }
        collection.path_states_visited += 1;

        let mut targets = Vec::new();
        if let Some(depth) = dex.depth_profile(&edge.pool, view, edge.swap_for_y) {
            if depth.first_step_depth > 0 {
                targets.push(u128::from(depth.first_step_depth));
            }
            // For CPMM this is a reserve-scale hint, not a hard cap. It is
            // sampled as a candidate only; Bellman enforces caps by mechanism.
            if depth.absorbable_input > 0 {
                targets.push(depth.absorbable_input);
            }
        }
        if let Some(boundaries) = dex.depth_boundaries(&edge.pool, view, edge.swap_for_y) {
            targets.extend(
                boundaries
                    .into_iter()
                    .map(|boundary| boundary.cumulative_input),
            );
        }
        let mut capacities = [0u128; 64];
        let fill =
            dex.swap_boundary_capacities_into(&edge.pool, view, edge.swap_for_y, &mut capacities);
        targets.extend(capacities.into_iter().take(fill.written.min(64)));
        targets.sort_unstable();
        targets.dedup();
        collection.boundaries_seen += targets.len();
        let convertible_targets = targets
            .into_iter()
            .filter_map(|target| u64::try_from(target).ok())
            .collect::<Vec<_>>();
        let sampled_targets = sample_evenly(&convertible_targets, 16);
        collection.boundaries_sampled += sampled_targets.len();
        collection.mapping_rejections += convertible_targets
            .len()
            .saturating_sub(sampled_targets.len());

        let mut mapped = Vec::with_capacity(sampled_targets.len());
        for target in sampled_targets {
            match map_depth_boundary_to_loan(
                dex,
                view,
                loan_mint,
                prefix,
                u128::from(target),
                bounds,
                &mut prefix_cache,
            ) {
                Some(amount) => mapped.push(amount),
                None => collection.mapping_rejections += 1,
            }
        }
        mapped.sort_unstable();
        mapped.dedup();
        collection.boundaries_mapped += mapped.len();
        if !mapped.is_empty() {
            // Keep every directed edge represented before the outer amount
            // budget is applied; threshold inversion is capped per edge above.
            collection.groups.push(mapped);
        }

        if prefix.len() + 1 < max_hops && edge.output_mint != loan_mint {
            prefix.push(edge.clone());
            visited_pools.insert(edge.pool);
            visited_mints.insert(edge.output_mint);
            collect_depth_candidates_recursive(
                graph,
                dex,
                view,
                loan_mint,
                edge.output_mint,
                bounds,
                max_hops,
                max_path_states,
                prefix,
                visited_pools,
                visited_mints,
                collection,
            );
            visited_mints.remove(&edge.output_mint);
            visited_pools.remove(&edge.pool);
            prefix.pop();
        }
    }
}

fn collect_depth_candidates(
    graph: &RouteGraph,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_mint: Pubkey,
    bounds: SizingBounds,
    max_hops: usize,
    max_path_states: usize,
) -> DepthCandidateCollection {
    let mut collection = DepthCandidateCollection::default();
    let mut prefix = Vec::with_capacity(max_hops);
    let mut visited_pools = HashSet::with_capacity(max_hops);
    let mut visited_mints = HashSet::with_capacity(max_hops);
    visited_mints.insert(loan_mint);
    collect_depth_candidates_recursive(
        graph,
        dex,
        view,
        loan_mint,
        loan_mint,
        bounds,
        max_hops,
        max_path_states.max(1),
        &mut prefix,
        &mut visited_pools,
        &mut visited_mints,
        &mut collection,
    );
    collection
}

fn select_stratified_boundary_centers(groups: &[Vec<u64>], max_centers: usize) -> Vec<u64> {
    if groups.is_empty() || max_centers == 0 {
        return Vec::new();
    }

    // Round-robin across path/edge groups so a dense DLMM boundary set cannot
    // consume every slot before a smaller CLMM tick or DAMM range group appears.
    let mut cursors = vec![0usize; groups.len()];
    let mut selected = Vec::with_capacity(max_centers);
    let mut selected_set = HashSet::with_capacity(max_centers);
    loop {
        let mut progressed = false;
        for (group_index, group) in groups.iter().enumerate() {
            while cursors[group_index] < group.len() {
                let candidate = group[cursors[group_index]];
                cursors[group_index] += 1;
                progressed = true;
                if selected_set.insert(candidate) {
                    selected.push(candidate);
                    break;
                }
            }
            if selected.len() >= max_centers {
                break;
            }
        }
        if selected.len() >= max_centers || !progressed {
            break;
        }
    }
    selected.sort_unstable();
    selected
}

/// Depth-aware Bellman sizing result over the generated exact-quote candidate set.
/// It is not a global integer optimum unless every candidate and graph state complete.
#[derive(Debug, Clone)]
pub struct BellmanSizingReport {
    pub plan: MultiHopArbPlan,
    pub min_profitable_input: Option<u64>,
    pub max_safe_input: u64,
    pub candidates_evaluated: usize,
    pub total_candidate_inputs: usize,
    pub skipped_by_budget: usize,
    pub states_visited: usize,
    pub quotes_attempted: usize,
    pub quote_rejections: usize,
    pub depth_rejections: usize,
    pub memoized_hits: usize,
    pub truncated_searches: usize,
    pub depth_boundary_candidates: usize,
    pub depth_boundaries_seen: usize,
    pub depth_boundaries_sampled: usize,
    pub depth_boundaries_mapped: usize,
    pub depth_boundary_mapping_rejections: usize,
    pub depth_path_states_visited: usize,
    pub depth_search_truncated: bool,
    pub depth_boundary_inputs: Vec<u64>,
    pub infeasible_inputs: usize,
    pub elapsed_ns: u64,
}

impl BellmanSizingReport {
    pub fn candidate_set_fully_evaluated(&self) -> bool {
        self.skipped_by_budget == 0 && self.truncated_searches == 0 && !self.depth_search_truncated
    }

    pub fn profitable_loan_amount(&self) -> Option<u64> {
        (self.plan.net_profit_raw > 0).then_some(self.plan.loan_amount)
    }
}

/// Outer Bellman sizing loop:
/// A* = argmax_A V_0(loan_mint, A, empty_path).
/// Amount candidates combine a bounded grid with per-pool first-step depth and
/// protocol-exposed bin/tick/range boundaries.
#[allow(clippy::too_many_arguments)]
fn select_budgeted_candidate_inputs(
    all_candidates: &[u64],
    boundary_centers: &[u64],
    interval_samples: &[u64],
    budget: usize,
) -> Vec<u64> {
    if all_candidates.len() <= budget {
        return all_candidates.to_vec();
    }
    let mut selected = HashSet::new();
    if let Some(&lo) = all_candidates.first() {
        selected.insert(lo);
    }
    if let Some(&hi) = all_candidates.last() {
        selected.insert(hi);
    }

    // Interval interiors keep a reserved share so a dense breakpoint ladder
    // cannot starve segment interiors, matching the two-pool optimizer.
    let interval_budget = if interval_samples.is_empty() {
        0
    } else {
        interval_samples
            .len()
            .min(MAX_INTERVAL_SAMPLES)
            .min((budget / 2).max(1))
            .min(budget.saturating_sub(selected.len()))
    };
    let mut intervals = interval_samples
        .iter()
        .copied()
        .filter(|amount| all_candidates.binary_search(amount).is_ok())
        .collect::<Vec<_>>();
    intervals.sort_unstable();
    intervals.dedup();
    for amount in sample_evenly(&intervals, interval_budget) {
        selected.insert(amount);
    }

    let mut boundary = HashSet::new();
    for center in boundary_centers {
        for amount in [center.saturating_sub(1), *center, center.saturating_add(1)] {
            if all_candidates.binary_search(&amount).is_ok() {
                boundary.insert(amount);
            }
        }
    }
    let mut boundary = boundary.into_iter().collect::<Vec<_>>();
    boundary.sort_unstable();
    let remaining_budget = budget.saturating_sub(selected.len());
    if remaining_budget == 0 {
        let mut selected = selected.into_iter().collect::<Vec<_>>();
        selected.sort_unstable();
        selected.truncate(budget);
        return selected;
    }
    let unused_boundaries = boundary
        .iter()
        .copied()
        .filter(|amount| !selected.contains(amount))
        .collect::<Vec<_>>();
    if unused_boundaries.len() >= remaining_budget {
        for amount in sample_evenly(&unused_boundaries, remaining_budget) {
            selected.insert(amount);
        }
    } else {
        for amount in unused_boundaries {
            selected.insert(amount);
        }
        let fill_budget = budget.saturating_sub(selected.len());
        let remaining = all_candidates
            .iter()
            .copied()
            .filter(|amount| !selected.contains(amount))
            .collect::<Vec<_>>();
        for amount in sample_evenly(&remaining, fill_budget) {
            selected.insert(amount);
        }
    }
    let mut selected = selected.into_iter().collect::<Vec<_>>();
    selected.sort_unstable();
    selected.dedup();
    selected.truncate(budget);
    selected
}

fn build_depth_aware_candidate_inputs(
    min_loan_amount: u64,
    max_loan_amount: u64,
    boundary_centers: &[u64],
    budget: usize,
) -> Vec<u64> {
    let mut boundary_neighborhood = HashSet::new();
    for center in boundary_centers {
        for amount in [center.saturating_sub(1), *center, center.saturating_add(1)] {
            if amount >= min_loan_amount && amount <= max_loan_amount {
                boundary_neighborhood.insert(amount);
            }
        }
    }

    let mut boundary_neighborhood = boundary_neighborhood.into_iter().collect::<Vec<_>>();
    boundary_neighborhood.sort_unstable();

    // Reserve budget for exact depth transitions before generating the coarse
    // grid. Otherwise the full grid consumes the budget and boundary inputs
    // are added only to be discarded by the outer selector.
    let grid_budget = budget.saturating_sub(boundary_neighborhood.len()).max(2);
    let mut candidates = generate_candidates(min_loan_amount, max_loan_amount, grid_budget);
    candidates.extend(boundary_neighborhood);
    candidates.sort_unstable();
    candidates.dedup();
    candidates
}

// This public orchestration boundary intentionally keeps execution context,
// sizing bounds, and bounded-search policy explicit for callers.
#[allow(clippy::too_many_arguments)]
pub fn optimize_bellman_loan_amount(
    graph: &RouteGraph,
    flash_reserve: Pubkey,
    loan_mint: Pubkey,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_hops: usize,
    max_candidates: usize,
    max_states_per_candidate: usize,
    max_accounts: usize,
    costs: &ExternalCosts,
) -> ArbResult<BellmanSizingReport> {
    if bounds.min_loan_amount == 0 || bounds.min_loan_amount > bounds.max_loan_amount {
        return Err(ArbError::Optimizer(format!(
            "invalid Bellman sizing bounds [{}, {}]",
            bounds.min_loan_amount, bounds.max_loan_amount
        )));
    }
    let started = Instant::now();
    let budget = if max_candidates == 0 {
        128
    } else {
        max_candidates.clamp(2, 512)
    };
    let depth_candidates = collect_depth_candidates(
        graph,
        dex,
        view,
        loan_mint,
        bounds,
        max_hops,
        max_states_per_candidate,
    );

    // Reserve a fixed portion of the evaluation budget for depth boundaries,
    // selected round-robin by directed edge/path. Their immediate integer
    // neighbours are retained to preserve rounding transitions; the coarse
    // grid uses only the remaining budget.
    let boundary_center_budget = if budget >= 6 { budget / 4 } else { 0 };
    let depth_boundary_inputs =
        select_stratified_boundary_centers(&depth_candidates.groups, boundary_center_budget);
    let interval_samples = interval_interior_samples(
        bounds.min_loan_amount,
        bounds.max_loan_amount,
        &depth_boundary_inputs,
        INTERVAL_SAMPLES_PER_INTERVAL,
        MAX_INTERVAL_SAMPLES,
    );
    // Interval-interior probes are part of the same exact-quote budget as
    // the global grid and boundary neighborhoods. Reserve their capacity
    // before building the coarse grid so a lower-overlap multiplicative grid
    // cannot silently create an over-budget proposal set.
    let grid_budget = budget.saturating_sub(interval_samples.len()).max(2);
    let mut all_candidates = build_depth_aware_candidate_inputs(
        bounds.min_loan_amount,
        bounds.max_loan_amount,
        &depth_boundary_inputs,
        grid_budget,
    );
    all_candidates.extend(interval_samples.iter().copied());
    all_candidates.sort_unstable();
    all_candidates.dedup();
    let total_candidate_inputs = all_candidates.len();
    let candidates = select_budgeted_candidate_inputs(
        &all_candidates,
        &depth_boundary_inputs,
        &interval_samples,
        budget,
    );
    let skipped_by_budget = total_candidate_inputs.saturating_sub(candidates.len());
    let mut best: Option<MultiHopArbPlan> = None;
    let mut min_profitable_input: Option<u64> = None;
    let mut max_safe_input = 0u64;
    let mut candidates_evaluated = 0usize;
    let mut states_visited = 0usize;
    let mut quotes_attempted = 0usize;
    let mut quote_rejections = 0usize;
    let mut depth_rejections = 0usize;
    let mut memoized_hits = 0usize;
    let mut truncated_searches = 0usize;
    let mut infeasible_inputs = 0usize;
    let mut first_error: Option<(u64, String)> = None;
    let mut error_counts: HashMap<String, usize> = HashMap::new();

    for amount in candidates {
        match bellman_best_cycle(
            graph,
            flash_reserve,
            loan_mint,
            flash_source,
            dex,
            view,
            amount,
            costs,
            BellmanSearchOptions {
                max_hops,
                max_states: max_states_per_candidate,
                max_accounts,
            },
        ) {
            Ok(report) => {
                candidates_evaluated += 1;
                states_visited += report.states_visited;
                quotes_attempted += report.quotes_attempted;
                quote_rejections += report.quote_rejections;
                depth_rejections += report.depth_rejections;
                memoized_hits += report.memoized_hits;
                truncated_searches += usize::from(report.truncated);

                if let Some(plan) = report.plan {
                    max_safe_input = max_safe_input.max(amount);
                    if plan.net_profit_raw > 0 {
                        min_profitable_input = Some(
                            min_profitable_input.map_or(amount, |current| current.min(amount)),
                        );
                    }
                    let is_better = best.as_ref().is_none_or(|current| {
                        plan.net_profit_raw > current.net_profit_raw
                            || (plan.net_profit_raw == current.net_profit_raw
                                && plan.ranking_score().hop_count
                                    < current.ranking_score().hop_count)
                    });
                    if is_better {
                        best = Some(plan);
                    }
                } else {
                    infeasible_inputs += 1;
                }
            }
            Err(error) => {
                candidates_evaluated += 1;
                infeasible_inputs += 1;
                let bounded = error.to_string().chars().take(512).collect::<String>();
                if first_error.is_none() {
                    first_error = Some((amount, bounded.clone()));
                }
                *error_counts.entry(bounded).or_default() += 1;
            }
        }
    }

    let plan = best.ok_or_else(|| {
        let first_detail = first_error
            .as_ref()
            .map(|(amount, reason)| format!("amount {amount}: {reason}"))
            .unwrap_or_else(|| "no quote error captured".into());
        let mut sorted = error_counts.into_iter().collect::<Vec<_>>();
        sorted.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let summary = sorted
            .into_iter()
            .take(5)
            .map(|(reason, count)| format!("{count}x {reason}"))
            .collect::<Vec<_>>()
            .join(" | ");
        ArbError::Optimizer(format!(
            "Bellman sizing found no feasible cycle across {candidates_evaluated} evaluated inputs (infeasible={infeasible_inputs}); first failure: {first_detail}; failure histogram: {summary}"
        ))
    })?;

    Ok(BellmanSizingReport {
        plan,
        min_profitable_input,
        max_safe_input,
        candidates_evaluated,
        total_candidate_inputs,
        skipped_by_budget,
        states_visited,
        quotes_attempted,
        quote_rejections,
        depth_rejections,
        memoized_hits,
        truncated_searches,
        depth_boundary_candidates: depth_candidates.boundaries_mapped,
        depth_boundaries_seen: depth_candidates.boundaries_seen,
        depth_boundaries_sampled: depth_candidates.boundaries_sampled,
        depth_boundaries_mapped: depth_candidates.boundaries_mapped,
        depth_boundary_mapping_rejections: depth_candidates.mapping_rejections,
        depth_path_states_visited: depth_candidates.path_states_visited,
        depth_search_truncated: depth_candidates.truncated,
        depth_boundary_inputs,
        infeasible_inputs,
        elapsed_ns: u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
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

/// Collect liquidity transition inputs only along the fixed route being
/// sized. This avoids exploring permutations of the route's pools and keeps
/// preselection bounded by hop count rather than the full graph search budget.
fn collect_fixed_route_depth_candidate_groups(
    route: &MultiHopRoute,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
) -> Vec<Vec<u64>> {
    const MAX_BOUNDARIES_PER_HOP: usize = 8;

    let mut groups = Vec::with_capacity(route.hops.len());
    let mut prefix = Vec::with_capacity(route.hops.len());

    for hop in &route.hops {
        let depth = dex.depth_profile(&hop.pool, view, hop.direction.swap_for_y);
        let mut raw_targets = Vec::new();

        if let Some(depth) = depth {
            if depth.first_step_depth > 0 {
                raw_targets.push(u128::from(depth.first_step_depth));
            }
            // For constant-product pools this is a reserve reference scale,
            // not a hard input cap. It remains only an advisory sample point.
            if depth.absorbable_input > 0 {
                raw_targets.push(depth.absorbable_input);
            }
        }
        if let Some(boundaries) = dex.depth_boundaries(&hop.pool, view, hop.direction.swap_for_y) {
            raw_targets.extend(
                boundaries
                    .into_iter()
                    .map(|boundary| boundary.cumulative_input),
            );
        }
        let mut capacities = [0u128; 64];
        let fill = dex.swap_boundary_capacities_into(
            &hop.pool,
            view,
            hop.direction.swap_for_y,
            &mut capacities,
        );
        raw_targets.extend(capacities.into_iter().take(fill.written.min(64)));

        let targets = raw_targets
            .into_iter()
            .filter_map(|target| u64::try_from(target).ok())
            .collect::<Vec<_>>();
        let sampled = sample_evenly(&targets, MAX_BOUNDARIES_PER_HOP);

        // The prefix changes at every hop. Its cache must not be shared with
        // another prefix, otherwise the same loan amount could reuse an
        // intermediate output computed from a different set of swaps.
        let mut prefix_cache = HashMap::new();
        let mut mapped = sampled
            .into_iter()
            .filter_map(|target| {
                map_depth_boundary_to_loan(
                    dex,
                    view,
                    route.loan_mint,
                    &prefix,
                    u128::from(target),
                    bounds,
                    &mut prefix_cache,
                )
            })
            .collect::<Vec<_>>();
        mapped.sort_unstable();
        mapped.dedup();
        if !mapped.is_empty() {
            groups.push(mapped);
        }

        prefix.push(PoolEdge {
            pool: hop.pool,
            input_mint: hop.direction.input_mint,
            output_mint: hop.direction.output_mint,
            swap_for_y: hop.direction.swap_for_y,
            mechanism: dex.mechanism(&hop.pool, view),
            marginal_rate: depth.and_then(|profile| profile.rate()),
        });
    }

    groups
}

/// Reject a fee-adjusted marginal rate at or below par, then return inverted
/// swap-boundary loan amounts as sizing candidates. The selected principal is
/// still the later exact-quote maximum of net profit after fees.
fn multi_hop_segment_candidates(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
) -> ArbResult<(Vec<u64>, bool)> {
    if route.hops.len() < 2 || route.hops.len() > MAX_ROUTE_HOPS {
        return Ok((Vec::new(), false));
    }
    let mut hops = [crate::segments::SegmentHop {
        pool: Pubkey::default(),
        swap_for_y: SwapForY::X_TO_Y,
    }; MAX_ROUTE_HOPS];
    for (index, hop) in route.hops.iter().enumerate() {
        hops[index] = crate::segments::SegmentHop {
            pool: hop.pool,
            swap_for_y: hop.direction.swap_for_y,
        };
    }
    let hop_count = route.hops.len();
    let available = flash_source
        .flash_loan_max_amount(&route.flash_reserve, view)
        .unwrap_or(bounds.max_loan_amount)
        .min(bounds.max_loan_amount);
    let flash_fee = flash_source.flash_fee_fraction(&route.flash_reserve, view);
    if available < bounds.min_loan_amount || bounds.min_loan_amount == 0 {
        return Ok((Vec::new(), false));
    }
    if crate::segments::route_marginal_verdict(dex, view, &hops[..hop_count], flash_fee, 0)
        == crate::evaluation::SpreadVerdict::Reject
    {
        return Err(ArbError::Optimizer(format!(
            "no feasible loan amount in [{}, {}]: evaluated 0, infeasible 0; marginal spread rejects the route before sizing",
            bounds.min_loan_amount, bounds.max_loan_amount
        )));
    }
    let mut collected = Vec::with_capacity(64);
    let collection = crate::segments::collect_breakpoints_into(
        dex,
        view,
        &hops[..hop_count],
        bounds.min_loan_amount,
        available,
        &mut collected,
    );
    crate::segments::augment_marginal_hint_vec(
        &mut collected,
        crate::segments::MarginalHintRequest {
            dex,
            view,
            hops: &hops[..hop_count],
            flash_fee,
            flash_fee_minimum: flash_source.flash_fee_minimum_raw(&route.flash_reserve, view),
            min_loan: bounds.min_loan_amount,
            max_loan: available,
            margin_bps: 0,
        },
    );
    Ok((collected, collection.is_complete()))
}

/// Generate a continuous-model maximizer as an extra exact-quote seed.
/// The seed is advisory only: the bounded optimizer still ranks actual protocol
/// quotes after the caller's complete cost scorer and price-impact constraints.
/// Note: this seed uses `tip_policy: None` with fixed external costs, so it
/// does not model piecewise dynamic-tip floor/cap kinks; exact quote scoring
/// remains authoritative for integer rounding and dynamic tip regimes.
fn analytical_multi_hop_seed(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    costs: &ExternalCosts,
) -> Option<u64> {
    let hops = route
        .hops
        .iter()
        .map(|hop| crate::analytical::AnalyticalHop {
            pool: hop.pool,
            swap_for_y: hop.direction.swap_for_y,
        })
        .collect::<Vec<_>>();
    let fixed_external_cost_raw = convert_costs_conservative(
        costs.total_lamports().ok()?,
        &route.loan_mint,
        costs.raw_per_lamport,
    )
    .ok()?;
    let sizing =
        crate::analytical::optimize_analytical_route(crate::analytical::AnalyticalRouteRequest {
            hops: &hops,
            flash_reserve: &route.flash_reserve,
            flash_source,
            dex,
            view,
            min_loan_amount: bounds.min_loan_amount,
            max_loan_amount: bounds.max_loan_amount,
            fixed_external_cost_raw,
            tip_policy: None,
        })
        .ok()?;
    sizing
        .continuous_model_maximum_proven
        .then_some(sizing.loan_amount)
}

/// Sizing result for a multi-hop route.
#[derive(Debug, Clone)]
pub struct MultiHopSizingReport {
    pub plan: MultiHopArbPlan,
    pub min_profitable_input: Option<u64>,
    pub max_profitable_input: Option<u64>,
    pub best_net_after_fees: i128,
    pub max_safe_input: u64,
    pub evaluated: usize,
    pub infeasible: usize,
    /// Exact-quoted candidates rejected because one or more hops exceeded the configured impact cap.
    pub price_impact_rejected: usize,
    /// Exact-quoted candidates rejected because one or more hops had no impact measurement.
    pub price_impact_unknown: usize,
    /// Exact-quote seed from the continuous segmented-curve optimizer, when
    /// every modeled interval was covered and a continuous maximum was proven.
    pub analytical_seed: Option<u64>,
    pub continuous_model_maximum_proven: bool,
    /// Full exact-quote evaluation budget for this sizing pass.
    pub evaluation_budget: usize,
    /// True when the bounded exact-quote evaluation budget was consumed.
    pub evaluation_budget_exhausted: bool,
    /// True when every hop supported boundary enumeration without truncation.
    pub boundaries_complete: bool,
}

const GOLDEN_LEFT_NUMERATOR: u128 = 381_966_011;
const GOLDEN_RIGHT_NUMERATOR: u128 = 618_033_989;
const GOLDEN_DENOMINATOR: u128 = 1_000_000_000;

/// Integer-only golden-section points. Returns None when the interval is too
/// narrow to represent two distinct interior u64 samples.
fn golden_section_integer_points(low: u64, high: u64) -> Option<(u64, u64)> {
    let width = u128::from(high.checked_sub(low)?);
    if width < 3 {
        return None;
    }
    let left_offset = width.checked_mul(GOLDEN_LEFT_NUMERATOR)? / GOLDEN_DENOMINATOR;
    let right_offset = width.checked_mul(GOLDEN_RIGHT_NUMERATOR)? / GOLDEN_DENOMINATOR;
    let x1 = low.checked_add(u64::try_from(left_offset).ok()?)?;
    let x2 = low.checked_add(u64::try_from(right_offset).ok()?)?;
    (low < x1 && x1 < x2 && x2 < high).then_some((x1, x2))
}

fn golden_section_left_point(low: u64, high: u64) -> Option<u64> {
    golden_section_integer_points(low, high).map(|points| points.0)
}

fn golden_section_right_point(low: u64, high: u64) -> Option<u64> {
    golden_section_integer_points(low, high).map(|points| points.1)
}

/// Quote traversal identity used only to constrain local refinement. It
/// captures the per-hop tick/bin landing and the auxiliary arrays actually
/// traversed. A change means the objective crossed a protocol segment boundary
/// and Golden Section Search must stop; exact boundary samples remain in the
/// global candidate set regardless.
fn multi_hop_quote_segment_signature(plan: &MultiHopArbPlan) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut mix = |value: u64| {
        hash ^= value;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };

    for (index, quote) in plan.legs.iter().enumerate() {
        mix(index as u64);
        mix(quote
            .next_initialized_tick
            .map(|tick| tick as u32 as u64)
            .unwrap_or(u64::MAX));
        mix(quote
            .end_bin
            .map(|bin| bin as u32 as u64)
            .unwrap_or(u64::MAX - 1));
        mix(u64::from(quote.swap_for_y.0));
        mix(quote.traversed_aux_accounts.len() as u64);
        for key in &quote.traversed_aux_accounts {
            let bytes = key.to_bytes();
            let (chunks, _) = bytes.as_chunks::<8>();
            for chunk in chunks {
                mix(u64::from_le_bytes(*chunk));
            }
        }
    }
    hash
}

/// Bounded integer sizing search (global coarse grid + discrete-boundary
/// sampling + segment-guarded Golden Section refinement) for a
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
    optimize_multi_hop_loan_amount_scored(
        route,
        flash_source,
        dex,
        view,
        bounds,
        max_candidates,
        costs,
        |plan| (plan.net_profit_raw, plan.net_profit_raw),
    )
}

/// Bounded multi-hop sizing with a caller-supplied tie-breaker and net score.
/// The callback returns (secondary_ev_score, net_profit_after_all_modeled_costs);
/// net profit is always the primary objective, while EV only breaks exact net ties.
#[allow(clippy::too_many_arguments)]
pub fn optimize_multi_hop_loan_amount_scored<F>(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    costs: &ExternalCosts,
    score: F,
) -> ArbResult<MultiHopSizingReport>
where
    F: Fn(&MultiHopArbPlan) -> (i128, i128),
{
    optimize_multi_hop_loan_amount_scored_with_impact_limit(
        route,
        flash_source,
        dex,
        view,
        bounds,
        max_candidates,
        costs,
        None,
        score,
    )
}

/// Bounded multi-hop sizing that applies a per-hop impact cap to every exact
/// candidate before scoring it. The quote remains authoritative: this is a
/// candidate admissibility constraint, not a continuous-curve extrapolation.
#[allow(clippy::too_many_arguments)]
pub fn optimize_multi_hop_loan_amount_scored_with_impact_limit<F>(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    costs: &ExternalCosts,
    price_impact_limit_bps: Option<u32>,
    score: F,
) -> ArbResult<MultiHopSizingReport>
where
    F: Fn(&MultiHopArbPlan) -> (i128, i128),
{
    if bounds.min_loan_amount == 0 || bounds.min_loan_amount > bounds.max_loan_amount {
        return Err(ArbError::Optimizer(format!(
            "invalid multi-hop sizing bounds [{}, {}]",
            bounds.min_loan_amount, bounds.max_loan_amount
        )));
    }
    let (segment_candidates, boundaries_complete) =
        multi_hop_segment_candidates(route, flash_source, dex, view, bounds)?;
    // Analytical curve composition provides a proven continuous maximizer
    // when the hydrated protocol profiles cover the whole feasible domain.
    // Always keep it as an additional exact-quote seed, never as the final plan.
    let analytical_seed = analytical_multi_hop_seed(route, flash_source, dex, view, bounds, costs)
        .filter(|amount| (bounds.min_loan_amount..=bounds.max_loan_amount).contains(amount));
    // `0` means the same adaptive exact-quote budget as two-pool sizing.
    // A fixed 64-point search can miss the loan whose full-cycle net profit
    // is highest, especially when the first hop's output keeps rising after
    // the cycle peak.
    let budget_total = if max_candidates == 0 {
        adaptive_candidate_budget(bounds.max_loan_amount - bounds.min_loan_amount)
    } else {
        max_candidates
    };
    // Reserve a bounded portion for refinement around the best globally
    // sampled amount and one exact quote at the analytical maximum seed.
    // Small budgets remain valid and never exceed the caller's total budget.
    let refinement_budget = if budget_total >= 8 {
        (budget_total / 4).max(1)
    } else {
        0
    };
    let seed_budget = if analytical_seed.is_some() && budget_total > refinement_budget + 1 {
        1
    } else {
        0
    };
    let coarse_budget = budget_total
        .saturating_sub(refinement_budget)
        .saturating_sub(seed_budget)
        .max(1);

    // Map only this route's hydrated pool/bin/tick/range boundaries back
    // into loan-mint inputs before sampling the coarse grid. The helper follows
    // the ordered route prefixes directly; exact quotes remain authoritative.
    let mut depth_groups = collect_fixed_route_depth_candidate_groups(route, dex, view, bounds);
    if !segment_candidates.is_empty() {
        depth_groups.push(segment_candidates.clone());
    }
    let boundary_center_budget = if coarse_budget >= 6 {
        coarse_budget / 4
    } else {
        0
    };
    let boundary_centers =
        select_stratified_boundary_centers(&depth_groups, boundary_center_budget);
    let mut all_candidate_inputs = build_depth_aware_candidate_inputs(
        bounds.min_loan_amount,
        bounds.max_loan_amount,
        &boundary_centers,
        coarse_budget,
    );
    let mut interval_knots = boundary_centers.clone();
    interval_knots.extend(segment_candidates.iter().copied());
    let interval_samples = interval_interior_samples(
        bounds.min_loan_amount,
        bounds.max_loan_amount,
        &interval_knots,
        INTERVAL_SAMPLES_PER_INTERVAL,
        MAX_INTERVAL_SAMPLES,
    );
    all_candidate_inputs.extend(interval_samples.iter().copied());
    all_candidate_inputs.sort_unstable();
    all_candidate_inputs.dedup();
    let mut grid = select_budgeted_candidate_inputs(
        &all_candidate_inputs,
        &boundary_centers,
        &interval_samples,
        coarse_budget,
    );
    if seed_budget > 0 {
        if let Some(seed) = analytical_seed {
            grid.push(seed);
            grid.sort_unstable();
            grid.dedup();
        }
    }

    struct SearchState {
        memo: HashMap<u64, Option<MultiHopArbPlan>>,
        best_amount: Option<u64>,
        best_score: Option<(bool, i128, i128)>,
        min_profitable_input: Option<u64>,
        max_profitable_input: Option<u64>,
        max_safe_input: u64,
        evaluated: usize,
        infeasible: usize,
        price_impact_rejected: usize,
        price_impact_unknown: usize,
        budget: usize,
    }
    let mut state = SearchState {
        memo: HashMap::with_capacity(budget_total),
        best_amount: None,
        best_score: None,
        min_profitable_input: None,
        max_profitable_input: None,
        max_safe_input: 0,
        evaluated: 0,
        infeasible: 0,
        price_impact_rejected: 0,
        price_impact_unknown: 0,
        // The coarse grid is capped at coarse_budget, leaving the remainder
        // of the total evaluation budget available for local refinement.
        budget: budget_total,
    };

    let topology_error = validate_multi_hop_route_topology(route, dex, view)
        .err()
        .map(|error| error.to_string());
    let mut first_infeasible_reason: Option<(u64, String)> = None;
    let mut infeasible_reason_counts: HashMap<String, usize> = HashMap::new();
    let mut probe = |amount: u64, st: &mut SearchState| {
        if st.budget == 0 || st.memo.contains_key(&amount) {
            return;
        }
        st.budget -= 1;
        if let Some(reason) = topology_error.as_ref() {
            st.budget = 0;
            st.infeasible += 1;
            if first_infeasible_reason.is_none() {
                first_infeasible_reason = Some((amount, reason.clone()));
            }
            *infeasible_reason_counts.entry(reason.clone()).or_default() += 1;
            st.memo.insert(amount, None);
            return;
        }
        match evaluate_multi_hop_route_validated(route, flash_source, dex, view, amount, costs) {
            Ok(plan) => {
                st.evaluated += 1;
                if let Some(limit_bps) = price_impact_limit_bps {
                    let impacts = plan
                        .legs
                        .iter()
                        .map(|leg| leg.price_impact_bps)
                        .collect::<Vec<_>>();
                    if let Err(rejection) = crate::risk::check_price_impact_bps(
                        &impacts,
                        plan.route.hops.len(),
                        limit_bps,
                    ) {
                        // Record the classified reason (RUN14): previously
                        // impact rejections were counted but never entered
                        // the histogram, so an all-impact-rejected search
                        // reported an empty `first failure` and classified
                        // as generic `no_feasible_loan_amount`.
                        let reason = match &rejection {
                            arb_errors::RiskRejection::PriceImpactLimit { .. } => {
                                st.price_impact_rejected += 1;
                                format!(
                                    "price impact limit exceeded at loan {amount}: impacts_bps={impacts:?} limit_bps={limit_bps}"
                                )
                            }
                            arb_errors::RiskRejection::PriceImpactUnavailable { .. } => {
                                st.price_impact_unknown += 1;
                                format!(
                                    "price impact unavailable at loan {amount}: impacts_bps={impacts:?}"
                                )
                            }
                            _ => rejection.to_string(),
                        };
                        if first_infeasible_reason.is_none() {
                            first_infeasible_reason = Some((amount, reason.clone()));
                        }
                        *infeasible_reason_counts.entry(reason).or_default() += 1;
                        st.infeasible += 1;
                        st.memo.insert(amount, None);
                        return;
                    }
                }
                st.max_safe_input = st.max_safe_input.max(amount);
                let (expected_value, scored_net_profit) = score(&plan);
                // The scorer's net value already reflects the candidate's own
                // modeled costs (for example, replacing a stale pass-1 Jito
                // tip with the candidate-specific dynamic tip). Requiring
                // `plan.net_profit_raw > 0` here would falsely reject a smaller
                // profitable candidate whenever `costs.tip_lamports` holds a
                // larger previous-pass tip.
                let is_profitable = scored_net_profit > 0;
                if is_profitable {
                    st.min_profitable_input =
                        Some(st.min_profitable_input.map_or(amount, |m| m.min(amount)));
                    st.max_profitable_input =
                        Some(st.max_profitable_input.map_or(amount, |m| m.max(amount)));
                }
                // Exact net profit after every modeled cost is the primary
                // sizing objective. Landing-adjusted EV is only a tie-breaker;
                // it must never select a smaller-profit principal over a
                // higher-profit exact quote. When the whole range loses,
                // retain the least-bad net result.
                let candidate_score = if is_profitable {
                    (true, scored_net_profit, expected_value)
                } else {
                    (false, i128::MIN, scored_net_profit)
                };
                if st.best_score.is_none_or(|best| candidate_score > best) {
                    st.best_score = Some(candidate_score);
                    st.best_amount = Some(amount);
                }
                st.memo.insert(amount, Some(plan));
            }
            Err(error) => {
                if crate::optimizer::is_size_invariant_quote_error(
                    &error,
                    amount,
                    bounds.min_loan_amount,
                ) {
                    st.budget = 0;
                }
                st.infeasible += 1;
                let reason = error.to_string();
                let bounded_reason = reason.chars().take(512).collect::<String>();
                if first_infeasible_reason.is_none() {
                    first_infeasible_reason = Some((amount, bounded_reason.clone()));
                }
                *infeasible_reason_counts.entry(bounded_reason).or_default() += 1;
                st.memo.insert(amount, None);
            }
        }
    };

    let score_key = |plan: &MultiHopArbPlan| {
        let (expected_value, scored_net_profit) = score(plan);
        let is_profitable = scored_net_profit > 0;
        if is_profitable {
            (true, scored_net_profit, expected_value)
        } else {
            (false, i128::MIN, scored_net_profit)
        }
    };

    // Stage 1: evaluate the complete bounded coarse/boundary candidate set.
    // The grid includes the immediate integer neighbours of mapped Bin/Tick
    // boundaries, so the coarse search does not rely on unimodality.
    for &amount in &grid {
        probe(amount, &mut state);
    }

    // Stage 2: multi-peak local Golden Section refinement. Collect every local
    // maximum bracket in the evaluated Stage-1 grid (highest-scoring first),
    // rather than assuming global unimodality and refining only one bracket.
    // Refinement on any bracket still stops immediately if the exact quote
    // traversal signature changes across a pool tick/bin boundary.
    if state.budget >= 2 && grid.len() >= 3 {
        let grid_scores: Vec<Option<(bool, i128, i128)>> = grid
            .iter()
            .map(|amount| {
                state
                    .memo
                    .get(amount)
                    .and_then(Option::as_ref)
                    .map(score_key)
            })
            .collect();
        let mut peak_indices: Vec<(usize, (bool, i128, i128))> = Vec::new();
        for idx in 0..grid.len() {
            let Some(center_score) = grid_scores[idx] else {
                continue;
            };
            let left_ok = idx == 0 || grid_scores[idx - 1].is_none_or(|left| center_score >= left);
            let right_ok = idx + 1 == grid.len()
                || grid_scores[idx + 1].is_none_or(|right| center_score >= right);
            if left_ok && right_ok {
                peak_indices.push((idx, center_score));
            }
        }
        // Always include the overall best grid index first even on a flat tie,
        // then refine secondary local maxima in descending score order.
        peak_indices.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        for (peak_index, _) in peak_indices {
            if state.budget < 2 {
                break;
            }
            let peak_amount = grid[peak_index];
            let (mut low, mut high) = if peak_index == 0 {
                (grid[0], grid[2])
            } else if peak_index + 1 == grid.len() {
                (grid[grid.len() - 3], grid[grid.len() - 1])
            } else {
                (grid[peak_index - 1], grid[peak_index + 1])
            };

            let base_signature = state
                .memo
                .get(&peak_amount)
                .and_then(Option::as_ref)
                .map(multi_hop_quote_segment_signature);
            let endpoint_signatures_match = base_signature.is_some_and(|signature| {
                [low, high].into_iter().all(|amount| {
                    state
                        .memo
                        .get(&amount)
                        .and_then(Option::as_ref)
                        .is_some_and(|plan| multi_hop_quote_segment_signature(plan) == signature)
                })
            });

            if !endpoint_signatures_match {
                continue;
            }
            let (Some((mut x1, mut x2)), Some(signature)) =
                (golden_section_integer_points(low, high), base_signature)
            else {
                continue;
            };
            probe(x1, &mut state);
            probe(x2, &mut state);

            let mut samples_match = [x1, x2].into_iter().all(|amount| {
                state
                    .memo
                    .get(&amount)
                    .and_then(Option::as_ref)
                    .is_some_and(|plan| multi_hop_quote_segment_signature(plan) == signature)
            });

            if !samples_match {
                continue;
            }
            let mut f1 = state.memo.get(&x1).and_then(Option::as_ref).map(score_key);
            let mut f2 = state.memo.get(&x2).and_then(Option::as_ref).map(score_key);

            // Spend the reserved refinement budget until the integer interval
            // is exhausted or a protocol segment transition invalidates the
            // current unimodal bracket.
            while state.budget > 0 && high.saturating_sub(low) > 3 {
                let (Some(left_score), Some(right_score)) = (f1, f2) else {
                    break;
                };

                if left_score < right_score {
                    let next_low = x1;
                    let next_x1 = x2;
                    let Some(next_x2) = golden_section_right_point(next_low, high) else {
                        break;
                    };
                    low = next_low;
                    x1 = next_x1;
                    f1 = f2;
                    x2 = next_x2;
                    probe(x2, &mut state);
                    samples_match = state
                        .memo
                        .get(&x2)
                        .and_then(Option::as_ref)
                        .is_some_and(|plan| multi_hop_quote_segment_signature(plan) == signature);
                    if !samples_match {
                        break;
                    }
                    f2 = state.memo.get(&x2).and_then(Option::as_ref).map(score_key);
                } else {
                    let next_high = x2;
                    let next_x2 = x1;
                    let Some(next_x1) = golden_section_left_point(low, next_high) else {
                        break;
                    };
                    high = next_high;
                    x2 = next_x2;
                    f2 = f1;
                    x1 = next_x1;
                    probe(x1, &mut state);
                    samples_match = state
                        .memo
                        .get(&x1)
                        .and_then(Option::as_ref)
                        .is_some_and(|plan| multi_hop_quote_segment_signature(plan) == signature);
                    if !samples_match {
                        break;
                    }
                    f1 = state.memo.get(&x1).and_then(Option::as_ref).map(score_key);
                }
            }
        }
    }

    // Golden-section refinement can stop one raw unit beside the integer
    // maximum. Walk the immediate neighbors by full-cycle scored net so the
    // selected loan is the cycle peak, not the size with the largest first hop.
    while state.budget > 0 {
        let Some(current) = state.best_amount else {
            break;
        };
        let before = state.best_score;
        for candidate in [
            current.saturating_sub(1).max(bounds.min_loan_amount),
            current.saturating_add(1).min(bounds.max_loan_amount),
        ] {
            probe(candidate, &mut state);
        }
        if state.best_score == before {
            break;
        }
    }

    let chosen = match state.best_amount {
        Some(amount) => amount,
        None => {
            let first_failure = first_infeasible_reason
                .as_ref()
                .map(|(amount, reason)| format!("amount {amount}: {reason}"))
                .unwrap_or_else(|| "no quote failure detail captured".into());
            let mut reasons = infeasible_reason_counts.into_iter().collect::<Vec<_>>();
            reasons.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let reason_summary = reasons
                .into_iter()
                .take(5)
                .map(|(reason, count)| format!("{count}x {reason}"))
                .collect::<Vec<_>>()
                .join(" | ");
            return Err(ArbError::Optimizer(format!(
                "no feasible multi-hop loan amount in [{}, {}]: evaluated {}, infeasible {}, impact_rejected {}, impact_unknown {}; first failure: {}; failure histogram: {}",
                bounds.min_loan_amount,
                bounds.max_loan_amount,
                state.evaluated,
                state.infeasible,
                state.price_impact_rejected,
                state.price_impact_unknown,
                first_failure,
                reason_summary
            )));
        }
    };
    let plan = evaluate_multi_hop_route_validated(route, flash_source, dex, view, chosen, costs)?;
    let (_, scored_net_profit) = score(&plan);
    if scored_net_profit > 0 {
        state.min_profitable_input =
            Some(state.min_profitable_input.map_or(chosen, |m| m.min(chosen)));
        state.max_profitable_input =
            Some(state.max_profitable_input.map_or(chosen, |m| m.max(chosen)));
    }

    Ok(MultiHopSizingReport {
        plan,
        min_profitable_input: state.min_profitable_input,
        max_profitable_input: state.max_profitable_input,
        best_net_after_fees: scored_net_profit,
        max_safe_input: state.max_safe_input.max(chosen),
        evaluated: state.evaluated,
        infeasible: state.infeasible,
        price_impact_rejected: state.price_impact_rejected,
        price_impact_unknown: state.price_impact_unknown,
        analytical_seed,
        continuous_model_maximum_proven: analytical_seed.is_some(),
        evaluation_budget: budget_total,
        evaluation_budget_exhausted: state.budget == 0,
        boundaries_complete,
    })
}

/// Result of [`converge_multi_hop_tip_with_sizing`].
#[derive(Debug, Clone)]
pub struct MultiHopTipConvergence {
    pub plan: MultiHopArbPlan,
    pub tip_lamports: u64,
    /// Candidates evaluated by the last sizing pass.
    pub candidates_evaluated: usize,
    /// Infeasible candidates in the last sizing pass.
    pub candidates_infeasible: usize,
    /// Exact candidates rejected by the configured per-hop price-impact cap.
    pub price_impact_rejected: usize,
    /// Exact candidates rejected because one or more hop impact values were unknown.
    pub price_impact_unknown: usize,
    /// Re-sizing passes executed (0 when the initial sizing already converged).
    pub passes: usize,
    /// Number of exact adapter curve segments composed by the analytical solver.
    pub analytical_curve_segments: usize,
    /// Exact-quote seed from the segmented analytical maximizer, when proven.
    pub analytical_seed: Option<u64>,
    /// True only when the analytical solver proved the continuous-model maximum.
    /// Does not assert exhaustive optimality across integer quote-rounding plateaus.
    pub continuous_model_maximum_proven: bool,
    /// Full exact-quote evaluation budget for the last sizing pass.
    pub evaluation_budget: usize,
    /// True when the exact-quote evaluation budget was consumed.
    pub evaluation_budget_exhausted: bool,
}

/// State and policy inputs for one bounded exact-quote multi-hop sizing pass.
pub struct MultiHopAnalyticalRequest<'a> {
    pub route: &'a MultiHopRoute,
    pub flash_source: &'a dyn FlashLoanSource,
    pub dex: &'a dyn DexAdapter,
    pub view: &'a SnapshotView,
    pub bounds: SizingBounds,
    pub costs: &'a mut ExternalCosts,
    pub tip_policy: Option<crate::analytical::ProfitSharePolicy>,
}

/// Fast multi-hop sizing: proven analytical maximizer plus at most 9 exact
/// route quotes at its raw-unit neighbors, ranked by the caller's score and
/// per-hop price-impact cap with exactly the legacy search's semantics.
/// Falls back to the bounded legacy search capped at
/// `FAST_SIZING_FALLBACK_BUDGET` evaluations when the analytical solver
/// cannot prove a maximum or every neighbor quote is infeasible/rejected.
#[allow(clippy::too_many_arguments)]
pub fn optimize_multi_hop_loan_amount_fast_scored_with_impact_limit<F>(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    costs: &ExternalCosts,
    price_impact_limit_bps: Option<u32>,
    score: F,
) -> ArbResult<MultiHopSizingReport>
where
    F: Fn(&MultiHopArbPlan) -> (i128, i128),
{
    if bounds.min_loan_amount == 0 || bounds.min_loan_amount > bounds.max_loan_amount {
        return Err(ArbError::Optimizer(format!(
            "invalid multi-hop sizing bounds [{}, {}]",
            bounds.min_loan_amount, bounds.max_loan_amount
        )));
    }
    let lo = bounds.min_loan_amount;
    let hi = match flash_source.flash_loan_max_amount(&route.flash_reserve, view) {
        Some(avail) => avail.min(bounds.max_loan_amount),
        None => bounds.max_loan_amount,
    };
    if hi >= lo {
        let hops = route
            .hops
            .iter()
            .map(|hop| crate::analytical::AnalyticalHop {
                pool: hop.pool,
                swap_for_y: hop.direction.swap_for_y,
            })
            .collect::<Vec<_>>();
        let analytic = costs
            .total_lamports()
            .ok()
            .and_then(|total| {
                convert_costs_conservative(total, &route.loan_mint, costs.raw_per_lamport).ok()
            })
            .and_then(|fixed_external_cost_raw| {
                crate::analytical::optimize_analytical_route_best_effort(
                    crate::analytical::AnalyticalRouteRequest {
                        hops: &hops,
                        flash_reserve: &route.flash_reserve,
                        flash_source,
                        dex,
                        view,
                        min_loan_amount: lo,
                        max_loan_amount: hi,
                        fixed_external_cost_raw,
                        tip_policy: None,
                    },
                )
                .ok()
            });
        if let Some(sizing) = analytic {
            let root = sizing.loan_amount;
            if (lo..=hi).contains(&root) {
                let mut best_plan: Option<MultiHopArbPlan> = None;
                let mut best_key: Option<(bool, i128, i128)> = None;
                let mut evaluated = 0usize;
                let mut infeasible = 0usize;
                let mut price_impact_rejected = 0usize;
                let mut price_impact_unknown = 0usize;
                let mut min_profitable: Option<u64> = None;
                let mut max_profitable: Option<u64> = None;
                let mut max_safe = 0u64;
                for amount in crate::optimizer::neighbor_amounts(root, lo, hi) {
                    let plan = match evaluate_multi_hop_route_validated(
                        route,
                        flash_source,
                        dex,
                        view,
                        amount,
                        costs,
                    ) {
                        Ok(plan) => plan,
                        Err(_) => {
                            infeasible += 1;
                            continue;
                        }
                    };
                    evaluated += 1;
                    if let Some(limit_bps) = price_impact_limit_bps {
                        let impacts = plan
                            .legs
                            .iter()
                            .map(|leg| leg.price_impact_bps)
                            .collect::<Vec<_>>();
                        match crate::risk::check_price_impact_bps(
                            &impacts,
                            plan.route.hops.len(),
                            limit_bps,
                        ) {
                            Err(arb_errors::RiskRejection::PriceImpactLimit { .. }) => {
                                price_impact_rejected += 1;
                                infeasible += 1;
                                continue;
                            }
                            Err(arb_errors::RiskRejection::PriceImpactUnavailable { .. }) => {
                                price_impact_unknown += 1;
                                infeasible += 1;
                                continue;
                            }
                            Err(_) => {
                                infeasible += 1;
                                continue;
                            }
                            Ok(_) => {}
                        }
                    }
                    max_safe = max_safe.max(amount);
                    let (expected_value, scored_net) = score(&plan);
                    if scored_net > 0 {
                        min_profitable = Some(min_profitable.map_or(amount, |m| m.min(amount)));
                        max_profitable = Some(max_profitable.map_or(amount, |m| m.max(amount)));
                    }
                    let key = if scored_net > 0 {
                        (true, scored_net, expected_value)
                    } else {
                        (false, i128::MIN, scored_net)
                    };
                    let better = match (best_key, best_plan.as_ref()) {
                        (Some(best), Some(plan_best)) => {
                            key > best || (key == best && amount < plan_best.loan_amount)
                        }
                        _ => true,
                    };
                    if better {
                        best_key = Some(key);
                        best_plan = Some(plan);
                    }
                }
                if let Some(plan) = best_plan {
                    let (_, scored_net_profit) = score(&plan);
                    return Ok(MultiHopSizingReport {
                        plan,
                        min_profitable_input: min_profitable,
                        max_profitable_input: max_profitable,
                        best_net_after_fees: scored_net_profit,
                        max_safe_input: max_safe,
                        evaluated,
                        infeasible,
                        price_impact_rejected,
                        price_impact_unknown,
                        analytical_seed: Some(root),
                        continuous_model_maximum_proven: sizing.continuous_model_maximum_proven,
                        evaluation_budget: crate::optimizer::FAST_SIZING_MAX_QUOTES,
                        evaluation_budget_exhausted: false,
                        boundaries_complete: false,
                    });
                }
            }
        }
    }
    let fallback_budget = if max_candidates == 0 {
        crate::optimizer::FAST_SIZING_FALLBACK_BUDGET
    } else {
        max_candidates
            .min(crate::optimizer::FAST_SIZING_FALLBACK_BUDGET)
            .max(1)
    };
    optimize_multi_hop_loan_amount_scored_with_impact_limit(
        route,
        flash_source,
        dex,
        view,
        bounds,
        fallback_budget,
        costs,
        price_impact_limit_bps,
        score,
    )
}

/// Analytical multi-hop sizing followed by exactly one authoritative route
/// quote. The tip is computed from analytical gross profit; it is a monotone
/// function of profit (bounded bps with a floor/cap), so it cannot change the
/// maximizing principal. Network and priority fees are fixed for this built
/// transaction and likewise do not move the derivative root.
pub fn converge_multi_hop_tip_analytical(
    request: MultiHopAnalyticalRequest<'_>,
    compute_tip: impl Fn(i128) -> ArbResult<u64>,
) -> ArbResult<MultiHopTipConvergence> {
    let MultiHopAnalyticalRequest {
        route,
        flash_source,
        dex,
        view,
        bounds,
        costs,
        tip_policy,
    } = request;
    if bounds.min_loan_amount == 0 || bounds.min_loan_amount > bounds.max_loan_amount {
        return Err(ArbError::Optimizer(format!(
            "invalid analytical multi-hop bounds [{}, {}]",
            bounds.min_loan_amount, bounds.max_loan_amount
        )));
    }
    let hops = route
        .hops
        .iter()
        .map(|hop| crate::analytical::AnalyticalHop {
            pool: hop.pool,
            swap_for_y: hop.direction.swap_for_y,
        })
        .collect::<Vec<_>>();
    let modeled_dynamic_tip = if tip_policy.is_some() {
        costs.tip_lamports
    } else {
        0
    };
    let fixed_external_lamports = costs
        .total_lamports()?
        .checked_sub(modeled_dynamic_tip)
        .ok_or_else(|| ArbError::Optimizer("dynamic tip exceeds modeled external costs".into()))?;
    let fixed_external_cost_raw = convert_costs_conservative(
        fixed_external_lamports,
        &route.loan_mint,
        costs.raw_per_lamport,
    )?;
    let sizing =
        crate::analytical::optimize_analytical_route(crate::analytical::AnalyticalRouteRequest {
            hops: &hops,
            flash_reserve: &route.flash_reserve,
            flash_source,
            dex,
            view,
            min_loan_amount: bounds.min_loan_amount,
            max_loan_amount: bounds.max_loan_amount,
            fixed_external_cost_raw,
            tip_policy,
        })?;
    let modeled_tip_lamports = compute_tip(sizing.modeled_gross_profit_raw)?;
    costs.tip_lamports = modeled_tip_lamports;
    let mut plan =
        evaluate_multi_hop_route(route, flash_source, dex, view, sizing.loan_amount, costs)?;
    // Correct an integer-rounding difference using the exact selected-size
    // quote. This reprices a fixed cost; it never re-sizes or re-quotes.
    let tip_lamports = compute_tip(plan.gross_profit_raw)?;
    if tip_lamports != costs.tip_lamports {
        costs.tip_lamports = tip_lamports;
        plan.reprice_external_costs(costs)?;
    }
    Ok(MultiHopTipConvergence {
        plan,
        tip_lamports,
        candidates_evaluated: 1,
        candidates_infeasible: 0,
        price_impact_rejected: 0,
        price_impact_unknown: 0,
        passes: 0,
        analytical_curve_segments: sizing.curve_segments,
        analytical_seed: Some(sizing.loan_amount),
        continuous_model_maximum_proven: sizing.continuous_model_maximum_proven,
        evaluation_budget: 1,
        evaluation_budget_exhausted: false,
    })
}

/// Re-size a multi-hop plan under tip-inclusive costs until the tip implied by
/// the plan's gross profit equals the modeled tip in `costs.tip_lamports`.
///
/// The caller sizes initially with its current `costs.tip_lamports` (usually 0),
/// then each pass derives the tip from the re-sized plan's gross profit, stores
/// it in `costs`, and re-sizes. The tip depends only on gross profit, so the
/// ordinary case converges in one or two passes; `max_passes` bounds the loop
/// and non-convergence fails closed instead of returning a plan whose cost
/// model disagrees with the charged tip. The returned plan is re-evaluated at
/// the winning amount under the final costs.
#[allow(clippy::too_many_arguments)]
pub fn converge_multi_hop_tip_with_sizing(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    costs: &mut ExternalCosts,
    compute_tip: impl Fn(i128) -> ArbResult<u64>,
    max_passes: usize,
) -> ArbResult<MultiHopTipConvergence> {
    converge_multi_hop_tip_with_sizing_scored(
        route,
        flash_source,
        dex,
        view,
        bounds,
        max_candidates,
        costs,
        compute_tip,
        max_passes,
        |plan, _modeled_tip| (plan.net_profit_raw, plan.net_profit_raw),
    )
}

/// Dynamic-tip convergence with a caller-supplied score. The current modeled
/// tip is passed to the scorer so it can compare a candidate tip without
/// double-subtracting the tip already included in the quote's net profit.
#[allow(clippy::too_many_arguments)]
pub fn converge_multi_hop_tip_with_sizing_scored<F>(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    costs: &mut ExternalCosts,
    compute_tip: impl Fn(i128) -> ArbResult<u64>,
    max_passes: usize,
    score: F,
) -> ArbResult<MultiHopTipConvergence>
where
    F: Fn(&MultiHopArbPlan, u64) -> (i128, i128),
{
    converge_multi_hop_tip_with_sizing_scored_and_impact_limit(
        route,
        flash_source,
        dex,
        view,
        bounds,
        max_candidates,
        costs,
        compute_tip,
        max_passes,
        None,
        score,
    )
}

/// Dynamic-tip convergence with an exact-quote per-hop price-impact constraint.
/// Each sizing pass re-applies the same cap after repricing tip-inclusive costs.
#[allow(clippy::too_many_arguments)]
pub fn converge_multi_hop_tip_with_sizing_scored_and_impact_limit<F>(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    costs: &mut ExternalCosts,
    compute_tip: impl Fn(i128) -> ArbResult<u64>,
    max_passes: usize,
    price_impact_limit_bps: Option<u32>,
    score: F,
) -> ArbResult<MultiHopTipConvergence>
where
    F: Fn(&MultiHopArbPlan, u64) -> (i128, i128),
{
    let size = |costs: &ExternalCosts| {
        let modeled_tip_lamports = costs.tip_lamports;
        optimize_multi_hop_loan_amount_fast_scored_with_impact_limit(
            route,
            flash_source,
            dex,
            view,
            bounds,
            max_candidates,
            costs,
            price_impact_limit_bps,
            |plan| score(plan, modeled_tip_lamports),
        )
    };
    let mut sizing = size(costs)?;
    let mut plan = sizing.plan;
    let mut tip = compute_tip(plan.gross_profit_raw)?;
    let mut passes = 0usize;
    while tip != costs.tip_lamports {
        if passes >= max_passes {
            return Err(ArbError::Optimizer(format!(
                "dynamic tip did not converge with multi-hop sizing after {passes} passes (tip {} -> {tip})",
                costs.tip_lamports
            )));
        }
        passes += 1;
        costs.tip_lamports = tip;
        sizing = size(costs)?;
        plan = sizing.plan;
        tip = compute_tip(plan.gross_profit_raw)?;
    }
    // Reuse `plan` directly: `optimize_multi_hop_loan_amount_scored_with_impact_limit`
    // already re-quoted the winning loan amount against the converged `costs`,
    // and `tip == costs.tip_lamports` holds upon loop exit. Avoiding a third
    // full-route quote removes redundant latency with identical semantics.
    Ok(MultiHopTipConvergence {
        plan,
        tip_lamports: tip,
        candidates_evaluated: sizing.evaluated,
        candidates_infeasible: sizing.infeasible,
        price_impact_rejected: sizing.price_impact_rejected,
        price_impact_unknown: sizing.price_impact_unknown,
        passes,
        analytical_curve_segments: 0,
        analytical_seed: sizing.analytical_seed,
        continuous_model_maximum_proven: sizing.continuous_model_maximum_proven,
        evaluation_budget: sizing.evaluation_budget,
        evaluation_budget_exhausted: sizing.evaluation_budget_exhausted,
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
        boundaries: HashMap<(Pubkey, bool), Vec<arb_protocol_interface::DepthBoundary>>,
        impact_threshold: Option<(u64, i32, i32)>,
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
        fn depth_boundaries(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
            swap_for_y: SwapForY,
        ) -> Option<Vec<arb_protocol_interface::DepthBoundary>> {
            self.boundaries.get(&(*pool, swap_for_y.0)).cloned()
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
                spot_price_x64: None,
                price_impact_bps: Some(self.impact_threshold.map_or(
                    10,
                    |(threshold, within, beyond)| {
                        if amount_in <= threshold {
                            within
                        } else {
                            beyond
                        }
                    },
                )),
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

    /// First hop doubles the loan. The closing hop returns at most 1_000.
    /// First-swap output is therefore largest at the maximum loan, while
    /// full-cycle net profit peaks at loan 500.
    struct CyclePeakDex {
        program: Pubkey,
        first_pool: Pubkey,
        closing_pool: Pubkey,
        mint_a: Pubkey,
        mint_b: Pubkey,
    }

    impl DexAdapter for CyclePeakDex {
        fn program_id(&self) -> Pubkey {
            self.program
        }
        fn pool_mints(&self, pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
            if pool == &self.first_pool || pool == &self.closing_pool {
                Ok(TokenPair {
                    x: self.mint_a,
                    y: self.mint_b,
                })
            } else {
                Err(ArbError::Routing(format!("unknown test pool {pool}")))
            }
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
            let amount_out = if pool == &self.first_pool {
                amount_in.saturating_mul(2)
            } else if pool == &self.closing_pool {
                amount_in.min(1_000)
            } else {
                return Err(ArbError::Routing(format!("unknown test pool {pool}")));
            };
            Ok(ProtocolQuote {
                amount_out,
                consumed_input: amount_in,
                fee: 0,
                fee_mint: self.mint_a,
                protocol_fee: 0,
                creator_fee: 0,
                creator_fee_mint: self.mint_a,
                creator_fee_on_output: false,
                input_transfer_fee: 0,
                output_transfer_fee: 0,
                execution_price_x64: Some(1u128 << 64),
                spot_price_x64: None,
                price_impact_bps: Some(0),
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
            _pool: &Pubkey,
            _view: &SnapshotView,
            _quote: &ProtocolQuote,
            _min_out: u64,
            _user: &Pubkey,
            _in: &Pubkey,
            _out: &Pubkey,
        ) -> ArbResult<Instruction> {
            Ok(Instruction::new_with_bytes(self.program, &[0], vec![]))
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
    fn golden_section_points_are_integer_bounded_and_strictly_ordered() {
        let (x1, x2) = golden_section_integer_points(1, 1_000_000).expect("wide interval");
        assert!(1 < x1);
        assert!(x1 < x2);
        assert!(x2 < 1_000_000);

        let (max_x1, max_x2) =
            golden_section_integer_points(0, u64::MAX).expect("u64-wide interval");
        assert!(max_x1 < max_x2);
        assert!(max_x2 < u64::MAX);
        assert!(golden_section_integer_points(10, 12).is_none());
    }

    #[test]
    fn bellman_budget_evaluates_complete_union_when_it_fits() {
        let all = (1u64..=12).collect::<Vec<_>>();
        assert_eq!(
            select_budgeted_candidate_inputs(&all, &[6, 10], &[], 12),
            all
        );
    }

    #[test]
    fn bellman_budget_preserves_depth_boundaries_when_sampling() {
        let all = (1u64..=20).collect::<Vec<_>>();
        let selected = select_budgeted_candidate_inputs(&all, &[8, 15], &[], 8);
        assert_eq!(selected.len(), 8);
        for boundary in [7, 8, 9, 14, 15, 16] {
            assert!(
                selected.contains(&boundary),
                "missing boundary input {boundary}"
            );
        }
    }

    #[test]
    fn bellman_candidate_union_reserves_budget_for_depth_boundaries() {
        let candidates = build_depth_aware_candidate_inputs(2, 1_000, &[100, 900], 8);

        assert!(candidates.len() <= 8);
        for boundary in [99, 100, 101, 899, 900, 901] {
            assert!(
                candidates.contains(&boundary),
                "missing depth boundary neighbour {boundary}"
            );
        }
        assert_eq!(
            select_budgeted_candidate_inputs(&candidates, &[100, 900], &[], 8),
            candidates
        );
    }

    #[test]
    fn multi_hop_budget_keeps_interval_interiors_apart_from_breakpoints() {
        let all = (1u64..=40).collect::<Vec<_>>();
        let boundaries: Vec<u64> = (2..=38).collect();
        let interval_samples = [5, 10, 15, 20, 25, 30, 35];
        let selected = select_budgeted_candidate_inputs(&all, &boundaries, &interval_samples, 16);
        assert!(selected.len() <= 16);
        for sample in interval_samples {
            assert!(
                selected.contains(&sample),
                "interval interior {sample} was starved by breakpoints: {selected:?}"
            );
        }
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
    fn impact_limited_multi_hop_sizing_rejects_oversized_exact_quotes() {
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let mint_c = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let p_ab = Pubkey::new_unique();
        let p_bc = Pubkey::new_unique();
        let p_ca = Pubkey::new_unique();

        let mut pools = HashMap::new();
        pools.insert(p_ab, (mint_a, mint_b, 11_000, 9_000));
        pools.insert(p_bc, (mint_b, mint_c, 11_000, 9_000));
        pools.insert(p_ca, (mint_c, mint_a, 10_000, 9_000));
        let dex = GraphMockDex {
            program,
            impact_threshold: Some((120_000, 100, 1_200)),
            pools,
            boundaries: HashMap::new(),
        };
        let flash = ZeroFlash {
            program,
            mint: mint_a,
        };
        let view = view_for(&[p_ab, p_bc, p_ca], program);

        let mut graph = RouteGraph::new();
        graph.add_pool_from_view(p_ab, &dex, &view).unwrap();
        graph.add_pool_from_view(p_bc, &dex, &view).unwrap();
        graph.add_pool_from_view(p_ca, &dex, &view).unwrap();
        let route = graph
            .discover_cycles(reserve, mint_a, 3, 10)
            .into_iter()
            .find(|route| route.hops[0].pool == p_ab)
            .expect("forward A->B->C->A route");
        let mut costs = ExternalCosts {
            network_fee_lamports: 5_000,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            raw_per_lamport: Some((1, 1)),
        };

        let report = converge_multi_hop_tip_with_sizing_scored_and_impact_limit(
            &route,
            &flash,
            &dex,
            &view,
            SizingBounds {
                min_loan_amount: 10_000,
                max_loan_amount: 200_000,
            },
            64,
            &mut costs,
            |_| Ok(0),
            1,
            Some(500),
            |plan, _modeled_tip| (plan.net_profit_raw, plan.net_profit_raw),
        )
        .expect("smaller impact-safe quote should remain searchable");

        assert!(report.plan.net_profit_raw > 0);
        assert!(report.plan.loan_amount < 100_000);
        assert!(report.price_impact_rejected > 0);
        assert_eq!(report.price_impact_unknown, 0);
        assert!(report.plan.legs.iter().all(|leg| {
            leg.price_impact_bps
                .is_some_and(|impact| (0..=500).contains(&impact))
        }));
    }

    #[test]
    fn tip_convergence_resizes_under_tip_inclusive_costs_and_stays_consistent() {
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let mint_c = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let p_ab = Pubkey::new_unique();
        let p_bc = Pubkey::new_unique();
        let p_ca = Pubkey::new_unique();

        // Same profitable 1.21x triangle as the evaluation test above.
        let mut pools = HashMap::new();
        pools.insert(p_ab, (mint_a, mint_b, 11_000, 9_000));
        pools.insert(p_bc, (mint_b, mint_c, 11_000, 9_000));
        pools.insert(p_ca, (mint_c, mint_a, 10_000, 9_000));
        let dex = GraphMockDex {
            program,
            impact_threshold: None,
            pools,
            boundaries: HashMap::new(),
        };
        let flash = ZeroFlash {
            program,
            mint: mint_a,
        };
        let view = view_for(&[p_ab, p_bc, p_ca], program);

        let mut graph = RouteGraph::new();
        graph.add_pool_from_view(p_ab, &dex, &view).unwrap();
        graph.add_pool_from_view(p_bc, &dex, &view).unwrap();
        graph.add_pool_from_view(p_ca, &dex, &view).unwrap();
        let route = graph
            .discover_cycles(reserve, mint_a, 3, 10)
            .into_iter()
            .find(|r| r.hops[0].pool == p_ab)
            .expect("forward A->B->C->A route");

        let bounds = SizingBounds {
            min_loan_amount: 10_000,
            max_loan_amount: 200_000,
        };
        let mut costs = ExternalCosts {
            network_fee_lamports: 5_000,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            raw_per_lamport: Some((1, 1)),
        };

        // Tip policy: 25% of gross profit (2_500 bps), raw_per_lamport 1:1.
        let compute_tip = |gross: i128| -> ArbResult<u64> {
            if gross <= 0 {
                return Ok(0);
            }
            u64::try_from(gross)
                .ok()
                .and_then(|g| g.checked_mul(2_500))
                .map(|scaled| scaled / 10_000)
                .ok_or(ArbError::Math(MathError::MulOverflow))
        };

        let report = converge_multi_hop_tip_with_sizing(
            &route,
            &flash,
            &dex,
            &view,
            bounds,
            16,
            &mut costs,
            compute_tip,
            3,
        )
        .unwrap();

        // The modeled tip equals the policy applied to the final plan's gross.
        let expected_tip = u64::try_from(report.plan.gross_profit_raw).unwrap() * 2_500 / 10_000;
        assert_eq!(report.tip_lamports, expected_tip);
        assert_eq!(costs.tip_lamports, report.tip_lamports);
        assert!(
            report.tip_lamports > 0,
            "profitable triangle must price a tip"
        );

        // Net profit is gross minus the network fee minus the modeled tip
        // (raw_per_lamport is 1:1, conservative ceiling conversion is exact).
        assert_eq!(
            report.plan.net_profit_raw,
            report.plan.gross_profit_raw
                - i128::from(costs.network_fee_lamports)
                - i128::from(report.tip_lamports)
        );

        let mut repriced = report.plan.clone();
        let repriced_costs = ExternalCosts {
            network_fee_lamports: 5_000,
            priority_fee_lamports: 254_520,
            tip_lamports: report.tip_lamports,
            raw_per_lamport: Some((1, 1)),
        };
        repriced.reprice_external_costs(&repriced_costs).unwrap();
        assert_eq!(
            repriced.net_profit_raw,
            repriced.gross_profit_raw
                - i128::from(
                    repriced_costs.network_fee_lamports
                        + repriced_costs.priority_fee_lamports
                        + repriced_costs.tip_lamports
                )
        );
        let repriced_fee_entry_count = repriced.fee_ledger.entries().len();
        repriced.reprice_external_costs(&repriced_costs).unwrap();
        assert_eq!(
            repriced.fee_ledger.entries().len(),
            repriced_fee_entry_count,
            "repeated repricing must not duplicate external fee ledger entries"
        );

        // The plan was sized under tip-inclusive costs: its net profit must be
        // positive and its amount must sit at the bounded optimum.
        assert!(report.plan.net_profit_raw > 0);
        assert_eq!(report.plan.loan_amount, 200_000);
        assert!(report.passes <= 3);
    }

    #[test]
    fn tip_convergence_fails_closed_when_the_policy_oscillates() {
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let mint_c = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let p_ab = Pubkey::new_unique();
        let p_bc = Pubkey::new_unique();
        let p_ca = Pubkey::new_unique();

        let mut pools = HashMap::new();
        pools.insert(p_ab, (mint_a, mint_b, 11_000, 9_000));
        pools.insert(p_bc, (mint_b, mint_c, 11_000, 9_000));
        pools.insert(p_ca, (mint_c, mint_a, 10_000, 9_000));
        let dex = GraphMockDex {
            program,
            impact_threshold: None,
            pools,
            boundaries: HashMap::new(),
        };
        let flash = ZeroFlash {
            program,
            mint: mint_a,
        };
        let view = view_for(&[p_ab, p_bc, p_ca], program);

        let mut graph = RouteGraph::new();
        graph.add_pool_from_view(p_ab, &dex, &view).unwrap();
        graph.add_pool_from_view(p_bc, &dex, &view).unwrap();
        graph.add_pool_from_view(p_ca, &dex, &view).unwrap();
        let route = graph
            .discover_cycles(reserve, mint_a, 3, 10)
            .into_iter()
            .find(|r| r.hops[0].pool == p_ab)
            .expect("forward A->B->C->A route");

        let bounds = SizingBounds {
            min_loan_amount: 10_000,
            max_loan_amount: 200_000,
        };
        let mut costs = ExternalCosts {
            network_fee_lamports: 5_000,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            raw_per_lamport: Some((1, 1)),
        };

        // Deliberately non-convergent policy: alternate the tip every call.
        let oscillating = |gross: i128| -> ArbResult<u64> {
            static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let base = if gross > 0 { gross as u64 / 4 } else { 0 };
            Ok(if n.is_multiple_of(2) { base } else { base + 7 })
        };

        let error = converge_multi_hop_tip_with_sizing(
            &route,
            &flash,
            &dex,
            &view,
            bounds,
            16,
            &mut costs,
            oscillating,
            3,
        )
        .expect_err("oscillating tip policy must fail closed");
        assert!(error.to_string().contains("did not converge"));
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
        let dex = GraphMockDex {
            program,
            impact_threshold: None,
            pools,
            boundaries: HashMap::new(),
        };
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

        let bellman = bellman_best_cycle(
            &graph,
            reserve,
            mint_a,
            &flash,
            &dex,
            &view,
            100_000,
            &ExternalCosts {
                network_fee_lamports: 5_000,
                priority_fee_lamports: 0,
                tip_lamports: 0,
                raw_per_lamport: Some((1, 1)),
            },
            BellmanSearchOptions {
                max_hops: 3,
                max_states: 64,
                max_accounts: 16,
            },
        )
        .unwrap();
        let bellman_plan = bellman.plan.unwrap();
        assert_eq!(bellman_plan.route.hops.len(), 3);
        assert_eq!(bellman_plan.net_profit_raw, 15_999);
        assert!(!bellman.truncated);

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

        // The lower bound is feasible but unprofitable after fixed network
        // fees. Even a deliberately adversarial score must not let that loss
        // outrank any profitable candidate.
        let losing_probe =
            evaluate_multi_hop_route(forward_route, &flash, &dex, &view, 10_000, &costs).unwrap();
        assert!(losing_probe.net_profit_raw <= 0);

        // Landing-adjusted EV is a tie-breaker only. It must not select a
        // smaller principal when another exact quote has higher net profit.
        let ev_sizing = optimize_multi_hop_loan_amount_scored(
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
            |candidate| {
                if candidate.net_profit_raw <= 0 {
                    // This score intentionally rewards losing candidates. The
                    // optimizer must still enforce positive net profit first.
                    return (i128::MAX, candidate.net_profit_raw);
                }
                let probability = if candidate.loan_amount > 100_000 {
                    (1, 100)
                } else {
                    (1, 1)
                };
                (
                    crate::evaluation::expected_value(candidate.net_profit_raw, probability)
                        .unwrap(),
                    candidate.net_profit_raw,
                )
            },
        )
        .unwrap();
        assert_eq!(ev_sizing.plan.loan_amount, sizing.plan.loan_amount);
        assert_eq!(ev_sizing.plan.net_profit_raw, sizing.plan.net_profit_raw);
        assert!(ev_sizing.plan.net_profit_raw > 0);

        // A high pre-tip profit is not enough: the candidate tip can still
        // make the fully scored result negative. Even a maximal EV must not
        // let that candidate outrank a smaller, post-tip-profitable size.
        let post_tip_sizing = optimize_multi_hop_loan_amount_scored(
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
            |candidate| {
                if candidate.loan_amount > 100_000 {
                    (i128::MAX, -1)
                } else {
                    (0, candidate.net_profit_raw)
                }
            },
        )
        .unwrap();
        assert!(post_tip_sizing.plan.loan_amount <= 100_000);
        assert!(post_tip_sizing.plan.net_profit_raw > 0);

        let mut plans = vec![plan, sizing.plan];
        rank_multi_hop_plans(&mut plans);
        assert!(plans[0].net_profit_raw >= plans[1].net_profit_raw);
    }

    #[test]
    fn depth_boundary_sampler_represents_each_path_group_before_oversampling_dense_groups() {
        let groups = vec![
            vec![10, 20, 30, 40, 50, 60],
            vec![1_000],
            vec![2_000, 3_000],
        ];
        let selected = select_stratified_boundary_centers(&groups, 3);
        assert_eq!(selected, vec![10, 1_000, 2_000]);
    }

    #[test]
    fn downstream_depth_boundary_is_inverted_through_exact_prefix_quotes() {
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let first_pool = Pubkey::new_unique();
        let closing_pool = Pubkey::new_unique();

        let pools = HashMap::from([
            (first_pool, (mint_a, mint_b, 20_000, 5_000)),
            (closing_pool, (mint_a, mint_b, 5_000, 6_000)),
        ]);
        let boundaries = HashMap::from([(
            (closing_pool, false),
            vec![arb_protocol_interface::DepthBoundary {
                cumulative_input: 500,
                segment_input: 500,
                segment_output: 300,
                marginal_rate: (6, 10),
            }],
        )]);
        let dex = GraphMockDex {
            program,
            impact_threshold: None,
            pools,
            boundaries,
        };
        let view = view_for(&[first_pool, closing_pool], program);
        let prefix = vec![PoolEdge {
            pool: first_pool,
            input_mint: mint_a,
            output_mint: mint_b,
            swap_for_y: SwapForY::X_TO_Y,
            mechanism: PoolMechanism::SingleBinLadder,
            marginal_rate: Some((2, 1)),
        }];
        let mut cache = HashMap::new();

        let mapped = map_depth_boundary_to_loan(
            &dex,
            &view,
            mint_a,
            &prefix,
            500,
            SizingBounds {
                min_loan_amount: 100,
                max_loan_amount: 1_000,
            },
            &mut cache,
        );

        assert_eq!(mapped, Some(250));
        assert_eq!(
            cached_prefix_output(&dex, &view, mint_a, &prefix, 249, &mut cache),
            Some(498)
        );
        assert_eq!(
            cached_prefix_output(&dex, &view, mint_a, &prefix, 250, &mut cache),
            Some(500)
        );
        assert_eq!(
            cached_prefix_output(&dex, &view, mint_a, &prefix, 251, &mut cache),
            Some(502)
        );

        let mut graph = RouteGraph::new();
        graph.add_bidirectional_pool(
            first_pool,
            mint_a,
            mint_b,
            PoolMechanism::SingleBinLadder,
            Some((20_000, 5_000)),
            Some((5_000, 20_000)),
        );
        graph.add_bidirectional_pool(
            closing_pool,
            mint_a,
            mint_b,
            PoolMechanism::SingleBinLadder,
            Some((5_000, 6_000)),
            Some((6_000, 5_000)),
        );
        let collected = collect_depth_candidates(
            &graph,
            &dex,
            &view,
            mint_a,
            SizingBounds {
                min_loan_amount: 100,
                max_loan_amount: 1_000,
            },
            2,
            128,
        );
        assert!(collected.boundaries_seen >= 1);
        assert!(collected.boundaries_mapped >= 1);
        assert!(collected
            .groups
            .iter()
            .flatten()
            .any(|amount| *amount == 250));

        let reserve = Pubkey::new_unique();
        let flash = ZeroFlash {
            program,
            mint: mint_a,
        };
        let costs = ExternalCosts {
            network_fee_lamports: 10,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            raw_per_lamport: Some((1, 1)),
        };
        let sizing = optimize_bellman_loan_amount(
            &graph,
            reserve,
            mint_a,
            &flash,
            &dex,
            &view,
            SizingBounds {
                min_loan_amount: 100,
                max_loan_amount: 1_000,
            },
            2,
            16,
            64,
            16,
            &costs,
        )
        .unwrap();
        assert!(sizing.depth_boundary_inputs.contains(&250));
        assert!(sizing.depth_boundaries_mapped >= 1);
        assert!(!sizing.depth_search_truncated);
        assert!(sizing.candidates_evaluated <= 16);
    }

    #[test]
    fn bellman_search_selects_the_best_exact_pool_path_and_sizes_by_depth_candidates() {
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let p_ab_fast = Pubkey::new_unique();
        let p_ab_slow = Pubkey::new_unique();

        let mut pools = HashMap::new();
        // A->B on fast pool: 1.10x. B->A on slow pool: 1.05x.
        // The opposite order returns only 0.90x * 0.90x.
        pools.insert(p_ab_fast, (mint_a, mint_b, 11_000, 9_000));
        pools.insert(p_ab_slow, (mint_a, mint_b, 9_000, 10_500));
        let dex = GraphMockDex {
            program,
            impact_threshold: None,
            pools,
            boundaries: HashMap::new(),
        };
        let flash = ZeroFlash {
            program,
            mint: mint_a,
        };
        let view = view_for(&[p_ab_fast, p_ab_slow], program);

        let mut graph = RouteGraph::new();
        graph.add_bidirectional_pool(
            p_ab_fast,
            mint_a,
            mint_b,
            PoolMechanism::SingleBinLadder,
            Some((11_000, 10_000)),
            Some((9_000, 10_000)),
        );
        graph.add_bidirectional_pool(
            p_ab_slow,
            mint_a,
            mint_b,
            PoolMechanism::SingleBinLadder,
            Some((9_000, 10_000)),
            Some((10_500, 10_000)),
        );

        let costs = ExternalCosts {
            network_fee_lamports: 10,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            raw_per_lamport: Some((1, 1)),
        };
        let report = bellman_best_cycle(
            &graph,
            reserve,
            mint_a,
            &flash,
            &dex,
            &view,
            1_000,
            &costs,
            BellmanSearchOptions {
                max_hops: 3,
                max_states: 64,
                max_accounts: 16,
            },
        )
        .unwrap();

        let plan = report.plan.unwrap();
        assert_eq!(plan.route.hops.len(), 2);
        assert_eq!(plan.route.hops[0].pool, p_ab_fast);
        assert_eq!(plan.route.hops[1].pool, p_ab_slow);
        assert_eq!(plan.legs[0].amount_out, 1_100);
        assert_eq!(plan.legs[1].amount_out, 1_155);
        assert_eq!(plan.net_profit_raw, 144);
        assert!(!report.truncated);

        let bounded = bellman_best_cycle(
            &graph,
            reserve,
            mint_a,
            &flash,
            &dex,
            &view,
            1_000,
            &costs,
            BellmanSearchOptions {
                max_hops: 3,
                max_states: 1,
                max_accounts: 16,
            },
        )
        .unwrap();
        assert!(bounded.plan.is_none());
        assert!(bounded.truncated);
        assert_eq!(bounded.states_visited, 1);

        let sized = optimize_bellman_loan_amount(
            &graph,
            reserve,
            mint_a,
            &flash,
            &dex,
            &view,
            SizingBounds {
                min_loan_amount: 100,
                max_loan_amount: 1_000,
            },
            3,
            32,
            64,
            16,
            &costs,
        )
        .unwrap();
        assert_eq!(sized.plan.loan_amount, 1_000);
        assert!(sized.plan.net_profit_raw > 0);
        assert!(sized.candidate_set_fully_evaluated());
        assert_eq!(sized.infeasible_inputs, 0);
    }

    #[test]
    fn fixed_route_depth_boundaries_map_to_loan_inputs_through_exact_prefix() {
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let first_pool = Pubkey::new_unique();
        let closing_pool = Pubkey::new_unique();

        let dex = GraphMockDex {
            program,
            impact_threshold: None,
            pools: HashMap::from([
                (first_pool, (mint_a, mint_b, 20_000, 5_000)),
                (closing_pool, (mint_a, mint_b, 5_000, 6_000)),
            ]),
            boundaries: HashMap::from([(
                (closing_pool, false),
                vec![arb_protocol_interface::DepthBoundary {
                    cumulative_input: 500,
                    segment_input: 500,
                    segment_output: 300,
                    marginal_rate: (6, 10),
                }],
            )]),
        };
        let view = view_for(&[first_pool, closing_pool], program);
        let route = MultiHopRoute {
            flash_reserve: reserve,
            loan_mint: mint_a,
            hops: vec![
                RouteHop {
                    pool: first_pool,
                    direction: LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: mint_a,
                        output_mint: mint_b,
                    },
                },
                RouteHop {
                    pool: closing_pool,
                    direction: LegDirection {
                        swap_for_y: SwapForY::Y_TO_X,
                        input_mint: mint_b,
                        output_mint: mint_a,
                    },
                },
            ],
        };

        let groups = collect_fixed_route_depth_candidate_groups(
            &route,
            &dex,
            &view,
            SizingBounds {
                min_loan_amount: 100,
                max_loan_amount: 1_000,
            },
        );

        assert!(
            groups.iter().flatten().any(|amount| *amount == 250),
            "the 500-unit downstream boundary must map through the 2x first hop to 250 loan units: {groups:?}"
        );
    }

    #[test]
    fn multi_hop_sizing_finds_profit_above_unprofitable_minimum() {
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let mint_c = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let pool_ab = Pubkey::new_unique();
        let pool_bc = Pubkey::new_unique();
        let pool_ca = Pubkey::new_unique();

        let dex = GraphMockDex {
            program,
            impact_threshold: None,
            pools: HashMap::from([
                (pool_ab, (mint_a, mint_b, 11_000, 9_000)),
                (pool_bc, (mint_b, mint_c, 11_000, 9_000)),
                (pool_ca, (mint_c, mint_a, 9_000, 11_000)),
            ]),
            boundaries: HashMap::new(),
        };
        let flash = ZeroFlash {
            program,
            mint: mint_a,
        };
        let view = view_for(&[pool_ab, pool_bc, pool_ca], program);
        let hop = |pool, input_mint, output_mint| RouteHop {
            pool,
            direction: LegDirection {
                swap_for_y: SwapForY::X_TO_Y,
                input_mint,
                output_mint,
            },
        };
        let route = MultiHopRoute {
            flash_reserve: reserve,
            loan_mint: mint_a,
            hops: vec![
                hop(pool_ab, mint_a, mint_b),
                hop(pool_bc, mint_b, mint_c),
                hop(pool_ca, mint_c, mint_a),
            ],
        };
        let costs = ExternalCosts {
            network_fee_lamports: 100,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            raw_per_lamport: Some((1, 1)),
        };

        let minimum_plan =
            evaluate_multi_hop_route(&route, &flash, &dex, &view, 100, &costs).unwrap();
        assert!(
            minimum_plan.net_profit_raw < 0,
            "the minimum-size probe must be unprofitable, got {}",
            minimum_plan.net_profit_raw
        );

        let sized = optimize_multi_hop_loan_amount(
            &route,
            &flash,
            &dex,
            &view,
            SizingBounds {
                min_loan_amount: 100,
                max_loan_amount: 10_000,
            },
            16,
            &costs,
        )
        .unwrap();

        assert!(sized.plan.loan_amount > 100);
        assert!(sized.plan.net_profit_raw > 0);
        assert!(sized.evaluated >= 2);
    }

    #[test]
    fn two_pool_sizing_maximizes_cycle_net_not_first_swap_output() {
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let pool_ab = Pubkey::new_unique();
        let pool_ba = Pubkey::new_unique();
        let dex = CyclePeakDex {
            program,
            first_pool: pool_ab,
            closing_pool: pool_ba,
            mint_a,
            mint_b,
        };
        let flash = ZeroFlash {
            program,
            mint: mint_a,
        };
        let view = view_for(&[pool_ab, pool_ba], program);
        let route = MultiHopRoute {
            flash_reserve: reserve,
            loan_mint: mint_a,
            hops: vec![
                RouteHop {
                    pool: pool_ab,
                    direction: LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: mint_a,
                        output_mint: mint_b,
                    },
                },
                RouteHop {
                    pool: pool_ba,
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
            raw_per_lamport: Some((1, 1)),
        };
        let max_first_swap = evaluate_multi_hop_route(&route, &flash, &dex, &view, 5_000, &costs)
            .expect("max loan quotes");
        let sized = optimize_multi_hop_loan_amount_scored(
            &route,
            &flash,
            &dex,
            &view,
            SizingBounds {
                min_loan_amount: 100,
                max_loan_amount: 5_000,
            },
            0,
            &costs,
            |plan| {
                // Deliberately make the landing-EV-like score prefer smaller
                // profitable loans. Exact net profit must still win first.
                let ev_tiebreak = 1_000_000 / i128::from(plan.loan_amount);
                (ev_tiebreak, plan.net_profit_raw)
            },
        )
        .expect("cycle-net sizing");

        let mut exhaustive_best_net = i128::MIN;
        let mut exhaustive_best_loan = 0u64;
        for amount in 100..=5_000 {
            let plan = evaluate_multi_hop_route(&route, &flash, &dex, &view, amount, &costs)
                .expect("exhaustive quote");
            if plan.net_profit_raw > exhaustive_best_net {
                exhaustive_best_net = plan.net_profit_raw;
                exhaustive_best_loan = amount;
            }
        }

        assert!(
            max_first_swap.legs[0].amount_out > sized.plan.legs[0].amount_out,
            "the largest loan must produce more first-swap output than the cycle-net winner"
        );
        assert_eq!(exhaustive_best_loan, 500);
        assert_eq!(sized.plan.loan_amount, exhaustive_best_loan);
        assert_eq!(sized.plan.net_profit_raw, exhaustive_best_net);
        assert_eq!(
            sized.plan.legs[1].consumed_input,
            sized.plan.legs[0].amount_out
        );
        assert!(sized.plan.net_profit_raw > max_first_swap.net_profit_raw);
        assert!(sized.evaluated > 64);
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
        let dex = GraphMockDex {
            program,
            impact_threshold: None,
            pools,
            boundaries: HashMap::new(),
        };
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
            spot_price_x64: None,
            price_impact_bps: Some(0),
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

        assert_eq!(plan.ranking_score().max_price_impact_bps, 12);
        let mut unknown_impact_plan = plan.clone();
        unknown_impact_plan.max_price_impact_bps = None;
        assert_eq!(
            unknown_impact_plan.ranking_score().max_price_impact_bps,
            i32::MAX,
            "unknown price impact must not rank as a perfect zero-impact route"
        );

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
