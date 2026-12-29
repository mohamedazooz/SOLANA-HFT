use crate::LegDirection;
use arb_errors::{ArbError, ArbResult};
use arb_protocol_interface::{DexAdapter, FlashLoanTerms, PoolMechanism, ProtocolQuote};
use arb_types::{FeeLedger, QuoteProvenance, SnapshotView, SwapForY};
use solana_pubkey::Pubkey;
use std::collections::{HashMap, HashSet};

/// Hard ceiling on cycle hops so graph DFS and transaction compilation remain
/// bounded in hot paths.
pub const MAX_ROUTE_HOPS: usize = 6;

/// One directed swap edge inside [`RouteGraph`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolEdge {
    /// Pool address of this directed edge.
    pub pool: Pubkey,
    /// Mint paid into the pool on this edge.
    pub input_mint: Pubkey,
    /// Mint received from the pool on this edge.
    pub output_mint: Pubkey,
    /// Direction swapped on `pool` for this edge.
    pub swap_for_y: SwapForY,
    /// Pool mechanism (for example CLMM, CPMM, or DLMM) of `pool`.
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
    /// Empty graph with no pools or vertices.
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

    /// Number of distinct token mints (vertices) in the graph.
    pub fn node_count(&self) -> usize {
        self.adjacency.len()
    }

    /// Number of distinct pools registered in the graph.
    pub fn pool_count(&self) -> usize {
        self.pool_count
    }

    /// Outgoing swap edges from `mint`; empty when the mint is not a vertex.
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
    /// Pool swapped on in this hop.
    pub pool: Pubkey,
    /// Input/output mints and swap direction of this hop.
    pub direction: LegDirection,
}

/// Ordered cycle of `N >= 2` swaps starting and ending at `loan_mint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiHopRoute {
    /// Kamino reserve the loan is borrowed from.
    pub flash_reserve: Pubkey,
    /// Mint borrowed and returned to at the end of the cycle.
    pub loan_mint: Pubkey,
    /// Swaps in execution order; the last hop returns to `loan_mint`.
    pub hops: Vec<RouteHop>,
}

/// Exact evaluated multi-hop flash-loan arbitrage plan.
#[derive(Debug, Clone)]
pub struct MultiHopArbPlan {
    /// Cycle evaluated by this plan.
    pub route: MultiHopRoute,
    /// Flash-loan principal borrowed, in raw `loan_mint` units.
    pub loan_amount: u64,
    /// Flash-loan terms for `loan_amount`.
    pub flash_terms: FlashLoanTerms,
    /// Exact quote of every hop, in `route.hops` order.
    pub legs: Vec<ProtocolQuote>,
    /// Principal plus origination fee to repay, in raw loan-mint units.
    pub total_repayment: u64,
    /// External lamport costs (network plus priority plus tip) priced into this plan.
    pub cost_lamports: u64,
    /// `final_out - total_repayment`, in raw loan-mint units.
    pub gross_profit_raw: i128,
    /// Conservative net profit after converted lamport costs, in raw loan-mint units.
    pub net_profit_raw: i128,
    /// Worst per-hop price impact in bps across `legs`; `None` when any hop's impact is unknown.
    pub max_price_impact_bps: Option<i32>,
    /// Distinct accounts required to execute the whole cycle.
    pub total_required_accounts: usize,
    /// Fee breakdown for observability and reconciliation only; never subtracted again from `net_profit_raw`.
    pub fee_ledger: FeeLedger,
    /// Combined snapshot provenance (slot and clock) the quotes were computed from.
    pub provenance: QuoteProvenance,
}
