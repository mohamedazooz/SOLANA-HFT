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

    /// Pair-fair two-hop cycle discovery (Phase 21 P0-1).
    ///
    /// Plain DFS over the loan mint's adjacency exhausts its budget on the
    /// first few intermediate mints: with pools inserted deepest-first,
    /// every return edge of the deepest pair is emitted before the next
    /// pair is ever visited (Phase 20 measured 265 routes covering 270 of
    /// 9,258 monitored pools). This variant groups first hops by
    /// intermediate mint (pair), caps each group at `max_routes` collected
    /// cycles (memory bound), deduplicates the reversed traversal of the
    /// same unordered pool pair, and merges groups round-robin so group
    /// counts differ by at most one whenever the budget binds. Output is
    /// deterministic for a deterministic adjacency order. When the budget
    /// covers every cycle, the returned set equals the deduplicated DFS
    /// two-hop set.
    pub fn discover_two_hop_cycles_fair(
        &self,
        flash_reserve: Pubkey,
        loan_mint: Pubkey,
        max_routes: usize,
    ) -> Vec<MultiHopRoute> {
        if max_routes == 0 {
            return Vec::new();
        }
        let mut group_order: Vec<Pubkey> = Vec::new();
        let mut groups: Vec<Vec<MultiHopRoute>> = Vec::new();
        let mut seen_pairs: HashSet<(Pubkey, Pubkey)> = HashSet::new();
        for first in self.edges_from(&loan_mint).to_vec() {
            if first.output_mint == loan_mint {
                continue;
            }
            let mid = first.output_mint;
            let group_index = match group_order.iter().position(|m| *m == mid) {
                Some(index) => index,
                None => {
                    group_order.push(mid);
                    groups.push(Vec::new());
                    groups.len() - 1
                }
            };
            if groups[group_index].len() >= max_routes {
                continue;
            }
            for second in self.edges_from(&mid) {
                if groups[group_index].len() >= max_routes {
                    break;
                }
                if second.output_mint != loan_mint || second.pool == first.pool {
                    continue;
                }
                let canonical = if first.pool <= second.pool {
                    (first.pool, second.pool)
                } else {
                    (second.pool, first.pool)
                };
                if !seen_pairs.insert(canonical) {
                    continue;
                }
                groups[group_index].push(MultiHopRoute {
                    flash_reserve,
                    loan_mint,
                    hops: vec![
                        RouteHop {
                            pool: first.pool,
                            direction: LegDirection {
                                swap_for_y: first.swap_for_y,
                                input_mint: first.input_mint,
                                output_mint: first.output_mint,
                            },
                        },
                        RouteHop {
                            pool: second.pool,
                            direction: LegDirection {
                                swap_for_y: second.swap_for_y,
                                input_mint: second.input_mint,
                                output_mint: second.output_mint,
                            },
                        },
                    ],
                });
            }
        }
        round_robin_merge(groups.iter().map(Vec::as_slice), max_routes)
    }

    /// Pair-fair three-hop cycle discovery (Phase 21 P0-1).
    ///
    /// Collects exact three-hop completions per first hop, groups them by
    /// first intermediate mint, and merges groups round-robin under the
    /// same budget contract as [`Self::discover_two_hop_cycles_fair`].
    /// Collection passes escalate the per-first-edge cap (starting at a
    /// fair share of the budget) and stop as soon as the budget fills or
    /// no group was truncated by its cap. A deterministic edge-visit
    /// budget bounds total DFS work independent of graph size.
    pub fn discover_three_hop_cycles_fair(
        &self,
        flash_reserve: Pubkey,
        loan_mint: Pubkey,
        max_routes: usize,
    ) -> Vec<MultiHopRoute> {
        if max_routes == 0 {
            return Vec::new();
        }
        let first_edges: Vec<PoolEdge> = self
            .edges_from(&loan_mint)
            .iter()
            .filter(|edge| edge.output_mint != loan_mint)
            .cloned()
            .collect();
        if first_edges.is_empty() {
            return Vec::new();
        }
        let mut group_order: Vec<Pubkey> = Vec::new();
        for edge in &first_edges {
            if !group_order.contains(&edge.output_mint) {
                group_order.push(edge.output_mint);
            }
        }
        let fair_share = (max_routes / group_order.len().max(1)).max(1);
        let mut visit_budget = max_routes
            .saturating_mul(1024)
            .max(65_536)
            .saturating_mul(3);
        let mut per_edge_cap = fair_share;
        for _pass in 0..3 {
            let mut groups: Vec<Vec<MultiHopRoute>> = vec![Vec::new(); group_order.len()];
            let mut any_group_capped = false;
            for first in &first_edges {
                let group_index = group_order
                    .iter()
                    .position(|mid| *mid == first.output_mint)
                    .expect("group registered above");
                let before = groups[group_index].len();
                self.collect_exact_hop_routes(
                    flash_reserve,
                    loan_mint,
                    first,
                    3,
                    per_edge_cap,
                    &mut visit_budget,
                    &mut groups[group_index],
                );
                if groups[group_index].len() >= before.saturating_add(per_edge_cap) {
                    any_group_capped = true;
                }
                if visit_budget == 0 {
                    break;
                }
            }
            let out = round_robin_merge(groups.iter().map(Vec::as_slice), max_routes);
            if out.len() >= max_routes || !any_group_capped || visit_budget == 0 {
                return out;
            }
            per_edge_cap = per_edge_cap.saturating_mul(4);
        }
        Vec::new()
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_exact_hop_routes(
        &self,
        flash_reserve: Pubkey,
        loan_mint: Pubkey,
        first: &PoolEdge,
        exact_hops: usize,
        cap: usize,
        visit_budget: &mut usize,
        out: &mut Vec<MultiHopRoute>,
    ) {
        let first_hop = RouteHop {
            pool: first.pool,
            direction: LegDirection {
                swap_for_y: first.swap_for_y,
                input_mint: first.input_mint,
                output_mint: first.output_mint,
            },
        };
        let mut path = vec![first_hop];
        let mut used_pools: HashSet<Pubkey> = HashSet::from([first.pool]);
        let mut visited_mints: HashSet<Pubkey> = HashSet::from([loan_mint, first.output_mint]);
        self.collect_exact_hop_dfs(
            flash_reserve,
            loan_mint,
            first.output_mint,
            exact_hops,
            cap,
            visit_budget,
            &mut path,
            &mut used_pools,
            &mut visited_mints,
            out,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_exact_hop_dfs(
        &self,
        flash_reserve: Pubkey,
        loan_mint: Pubkey,
        current_mint: Pubkey,
        exact_hops: usize,
        cap: usize,
        visit_budget: &mut usize,
        path: &mut Vec<RouteHop>,
        used_pools: &mut HashSet<Pubkey>,
        visited_mints: &mut HashSet<Pubkey>,
        out: &mut Vec<MultiHopRoute>,
    ) {
        if out.len() >= cap || *visit_budget == 0 {
            return;
        }
        for edge in self.edges_from(&current_mint).to_vec() {
            if out.len() >= cap || *visit_budget == 0 {
                return;
            }
            *visit_budget = visit_budget.saturating_sub(1);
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
                if path.len() + 1 == exact_hops {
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
            if path.len() + 1 >= exact_hops || visited_mints.contains(&edge.output_mint) {
                continue;
            }
            used_pools.insert(edge.pool);
            visited_mints.insert(edge.output_mint);
            path.push(hop);
            self.collect_exact_hop_dfs(
                flash_reserve,
                loan_mint,
                edge.output_mint,
                exact_hops,
                cap,
                visit_budget,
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

/// Merge per-group route lists round-robin (one route per group per round)
/// until `max_routes` is reached or every group is exhausted.
fn round_robin_merge<'a>(
    groups: impl Iterator<Item = &'a [MultiHopRoute]>,
    max_routes: usize,
) -> Vec<MultiHopRoute> {
    let groups: Vec<&[MultiHopRoute]> = groups.collect();
    let mut out: Vec<MultiHopRoute> = Vec::with_capacity(max_routes);
    let mut cursors = vec![0usize; groups.len()];
    loop {
        let mut progressed = false;
        for (index, group) in groups.iter().enumerate() {
            if out.len() >= max_routes {
                return out;
            }
            if let Some(route) = group.get(cursors[index]) {
                out.push(route.clone());
                cursors[index] = cursors[index].saturating_add(1);
                progressed = true;
            }
        }
        if !progressed {
            return out;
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

#[cfg(test)]
mod phase21_fair_discovery_tests {
    use super::*;

    fn pk(byte: u8) -> Pubkey {
        Pubkey::new_from_array([byte; 32])
    }

    #[test]
    fn phase21_two_hop_fair_search_does_not_starve_later_pairs() {
        // Phase 20 RC-01: plain DFS spends the whole budget on the first
        // intermediate mint. With three intermediates x three pools each
        // and a budget of 4, every intermediate must be represented and
        // per-pair counts must differ by at most one.
        let loan = pk(1);
        let reserve = pk(250);
        let mut graph = RouteGraph::new();
        let mut next_pool = 10u8;
        for mid_byte in [2u8, 3, 4] {
            for _ in 0..3 {
                graph.add_bidirectional_pool(
                    pk(next_pool),
                    loan,
                    pk(mid_byte),
                    PoolMechanism::ConstantProduct,
                    None,
                    None,
                );
                next_pool += 1;
            }
        }
        let routes = graph.discover_two_hop_cycles_fair(reserve, loan, 4);
        assert_eq!(routes.len(), 4);
        let mut per_mid: Vec<usize> = vec![0; 3];
        let mut canonical_pairs: HashSet<(Pubkey, Pubkey)> = HashSet::new();
        for route in &routes {
            assert_eq!(route.hops.len(), 2);
            assert_ne!(route.hops[0].pool, route.hops[1].pool);
            let mid = route.hops[0].direction.output_mint;
            per_mid[(mid.to_bytes()[0] - 2) as usize] += 1;
            let pair = if route.hops[0].pool <= route.hops[1].pool {
                (route.hops[0].pool, route.hops[1].pool)
            } else {
                (route.hops[1].pool, route.hops[0].pool)
            };
            assert!(canonical_pairs.insert(pair), "duplicate reversed pair");
        }
        assert!(per_mid.iter().all(|count| *count >= 1), "{per_mid:?}");
        assert!(
            per_mid.iter().max().unwrap() - per_mid.iter().min().unwrap() <= 1,
            "{per_mid:?}"
        );
        // Deterministic: identical repeat call.
        let again = graph.discover_two_hop_cycles_fair(reserve, loan, 4);
        assert_eq!(routes, again);
        // Full budget covers every canonical pair exactly once:
        // 3 mids x C(3,2) distinct-pool pairs (reversed traversals deduped).
        let full = graph.discover_two_hop_cycles_fair(reserve, loan, 100);
        assert_eq!(full.len(), 9);
    }

    #[test]
    fn phase21_three_hop_fair_search_returns_exact_three_hop_cycles() {
        let loan = pk(1);
        let reserve = pk(250);
        let mut graph = RouteGraph::new();
        // Two pools per leg of loan->X->Y->loan so multiple cycles exist.
        for pool_byte in [20u8, 21] {
            graph.add_bidirectional_pool(
                pk(pool_byte),
                loan,
                pk(2),
                PoolMechanism::ConstantProduct,
                None,
                None,
            );
        }
        for pool_byte in [30u8, 31] {
            graph.add_bidirectional_pool(
                pk(pool_byte),
                pk(2),
                pk(3),
                PoolMechanism::ConstantProduct,
                None,
                None,
            );
        }
        for pool_byte in [40u8, 41] {
            graph.add_bidirectional_pool(
                pk(pool_byte),
                pk(3),
                loan,
                PoolMechanism::ConstantProduct,
                None,
                None,
            );
        }
        let routes = graph.discover_three_hop_cycles_fair(reserve, loan, 5);
        assert_eq!(routes.len(), 5);
        for route in &routes {
            assert_eq!(route.hops.len(), 3);
            assert_eq!(route.hops[0].direction.input_mint, loan);
            assert_eq!(route.hops[2].direction.output_mint, loan);
            let mut pools: Vec<Pubkey> = route.hops.iter().map(|hop| hop.pool).collect();
            pools.sort();
            pools.dedup();
            assert_eq!(pools.len(), 3, "route repeats a pool: {route:?}");
        }
        let again = graph.discover_three_hop_cycles_fair(reserve, loan, 5);
        assert_eq!(routes, again);
    }
}
