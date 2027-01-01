//! Multi-pool directed graph arbitrage discovery, chained exact quoting,
//! composite route ranking, and bounded input optimization.
//!
//! Unlike the fixed 2-pool [`crate::ArbLoop`], [`RouteGraph`] models tokens as
//! nodes and directional pool swaps as edges so it discovers both 2-pool cycles
//! (`X -> Y -> X` and `Y -> X -> Y`) and multi-hop cycles (`A -> B -> C -> A`
//! up to `max_hops`). Every hop feeds the exact integer output of the previous
//! hop (`A_{i+1} = Q_{i+1}(A_i)`); a pool cannot appear twice in the same path.

mod depth_sizing;
mod discovery;
mod evaluation;
mod multi_hop_sizing;
mod ranking;
mod tip_convergence;
mod topology;

pub use depth_sizing::{optimize_bellman_loan_amount, BellmanSizingReport};
pub use discovery::{bellman_best_cycle, BellmanSearchOptions, BellmanSearchReport};
pub use evaluation::evaluate_multi_hop_route;
pub use multi_hop_sizing::{
    optimize_multi_hop_loan_amount, optimize_multi_hop_loan_amount_scored,
    optimize_multi_hop_loan_amount_scored_with_impact_limit, MultiHopSizingReport,
};
pub use ranking::{rank_multi_hop_plans, RouteRankingScore};
pub use tip_convergence::{
    converge_multi_hop_tip_analytical, converge_multi_hop_tip_with_sizing,
    converge_multi_hop_tip_with_sizing_scored,
    converge_multi_hop_tip_with_sizing_scored_and_impact_limit,
    optimize_multi_hop_loan_amount_fast_scored_with_impact_limit, MultiHopAnalyticalRequest,
    MultiHopTipConvergence,
};
pub use topology::{
    MultiHopArbPlan, MultiHopRoute, PoolEdge, RouteGraph, RouteHop, MAX_ROUTE_HOPS,
};

#[cfg(test)]
use crate::{optimizer::SizingBounds, ExternalCosts, LegDirection};
#[cfg(test)]
use arb_errors::{ArbError, ArbResult, MathError};
#[cfg(test)]
use arb_protocol_interface::{
    DexAdapter, FlashLoanSource, FlashLoanTerms, PoolMechanism, ProtocolQuote,
};
#[cfg(test)]
use arb_types::{FeeLedger, QuoteProvenance, SnapshotView, SwapForY, UnixTimestampNs};
#[cfg(test)]
use depth_sizing::{
    build_depth_aware_candidate_inputs, cached_prefix_output, collect_depth_candidates,
    map_depth_boundary_to_loan, select_budgeted_candidate_inputs,
    select_stratified_boundary_centers,
};
#[cfg(test)]
use multi_hop_sizing::{collect_fixed_route_depth_candidate_groups, golden_section_integer_points};
#[cfg(test)]
use solana_pubkey::Pubkey;
#[cfg(test)]
use std::collections::{HashMap, HashSet};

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
        infeasible_ranges: Vec<(u64, u64)>,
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
            if self
                .infeasible_ranges
                .iter()
                .any(|(low, high)| (*low..=*high).contains(&amount_in))
            {
                return Err(ArbError::Routing(format!(
                    "test quote intentionally infeasible at input {amount_in}"
                )));
            }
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
    fn multi_hop_topology_rejects_incoherent_snapshot_before_route_decode() {
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let provider = ProviderId::new("rpc-a");
        let view = SnapshotView::new(
            ClockContext {
                slot: Slot(10),
                epoch: 0,
                unix_timestamp: 0,
            },
            HashMap::from([
                (
                    pool_a,
                    AccountSnapshot {
                        pubkey: pool_a,
                        owner,
                        data: Arc::from(Vec::<u8>::new()),
                        slot: Slot(10),
                        write_version: WriteVersion(0),
                        provider: provider.clone(),
                        received_at_ns: UnixTimestampNs(0),
                    },
                ),
                (
                    pool_b,
                    AccountSnapshot {
                        pubkey: pool_b,
                        owner,
                        data: Arc::from(Vec::<u8>::new()),
                        slot: Slot(11),
                        write_version: WriteVersion(0),
                        provider,
                        received_at_ns: UnixTimestampNs(0),
                    },
                ),
            ]),
        );
        let dex = GraphMockDex {
            program: Pubkey::new_unique(),
            pools: HashMap::new(),
            boundaries: HashMap::new(),
            impact_threshold: None,
            infeasible_ranges: Vec::new(),
        };
        let route = super::topology::MultiHopRoute {
            flash_reserve: Pubkey::new_unique(),
            loan_mint: Pubkey::new_unique(),
            hops: Vec::new(),
        };

        let error =
            super::evaluation::validate_multi_hop_route_topology(&route, &dex, &view).unwrap_err();
        assert!(error.to_string().contains("snapshot incoherent"), "{error}");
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
            infeasible_ranges: Vec::new(),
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
    fn phase21_fast_sizing_honors_caller_budget_without_analytical_profile() {
        // Phase 21 regression (RC-02): the fast multi-hop sizer must honor
        // the caller's exact-evaluation budget instead of silently clamping
        // it to the 48-evaluation fallback, and must disclose that the
        // bounded legacy search produced the plan.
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
            infeasible_ranges: Vec::new(),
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
        let costs = ExternalCosts {
            network_fee_lamports: 5_000,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            raw_per_lamport: Some((1, 1)),
        };
        let report = optimize_multi_hop_loan_amount_fast_scored_with_impact_limit(
            &route,
            &flash,
            &dex,
            &view,
            SizingBounds {
                min_loan_amount: 10_000,
                max_loan_amount: 200_000,
            },
            300,
            &costs,
            None,
            |plan| (plan.net_profit_raw, plan.net_profit_raw),
        )
        .expect("bounded fallback must produce a plan");
        assert_eq!(report.evaluation_budget, 300);
        assert_eq!(report.selection_reason, "bounded_search");
        assert!(report.plan.net_profit_raw > 0);
        assert!(report.evaluated > crate::optimizer::FAST_SIZING_FALLBACK_BUDGET);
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
            infeasible_ranges: Vec::new(),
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
            infeasible_ranges: Vec::new(),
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
            infeasible_ranges: Vec::new(),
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
            infeasible_ranges: Vec::new(),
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
    fn depth_boundary_mapping_does_not_assume_contiguous_feasibility() {
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let pool = Pubkey::new_unique();
        let dex = GraphMockDex {
            program,
            pools: HashMap::from([(pool, (mint_a, mint_b, 20_000, 5_000))]),
            boundaries: HashMap::new(),
            impact_threshold: None,
            infeasible_ranges: vec![(200, 300)],
        };
        let view = view_for(&[pool], program);
        let prefix = vec![PoolEdge {
            pool,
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
            540,
            SizingBounds {
                min_loan_amount: 100,
                max_loan_amount: 1_000,
            },
            &mut cache,
        )
        .expect("a feasible sampled region exists on either side of the gap");

        assert!(
            !(200..=300).contains(&mapped),
            "mapping must never return an input in the deliberately infeasible interval"
        );
        assert!(
            cached_prefix_output(&dex, &view, mint_a, &prefix, mapped, &mut cache).is_some(),
            "mapped candidate must be supported by an exact prefix quote"
        );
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
            infeasible_ranges: Vec::new(),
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
            infeasible_ranges: Vec::new(),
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
            infeasible_ranges: Vec::new(),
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
            infeasible_ranges: Vec::new(),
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
