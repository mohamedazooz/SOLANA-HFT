use super::evaluation::evaluate_multi_hop_route;
use super::topology::{MultiHopArbPlan, MultiHopRoute, RouteGraph, RouteHop, MAX_ROUTE_HOPS};
use crate::{
    convert_costs_conservative, derive_leg_direction, require_same_mint_identity, ExternalCosts,
    LegDirection,
};
use arb_errors::{ArbError, ArbResult, MathError};
use arb_protocol_interface::{DexAdapter, FlashLoanSource, PoolDepth, PoolMechanism};
use arb_types::SnapshotView;
use solana_pubkey::Pubkey;
use std::collections::{HashMap, HashSet};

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
    /// Maximum swaps allowed in one cycle search.
    pub max_hops: usize,
    /// Maximum Bellman states visited per loan amount before the search truncates.
    pub max_states: usize,
    /// Maximum distinct accounts a candidate route may require.
    pub max_accounts: usize,
}

/// Result of the bounded Bellman search for one borrow amount.
#[derive(Debug, Clone)]
pub struct BellmanSearchReport {
    /// Best feasible exact-quoted plan for this loan amount, if any was found.
    pub plan: Option<MultiHopArbPlan>,
    /// Bellman states expanded during this search.
    pub states_visited: usize,
    /// Exact-in quotes attempted during this search.
    pub quotes_attempted: usize,
    /// Quotes rejected by adapters (invalid, unsupported, or malformed).
    pub quote_rejections: usize,
    /// Transitions rejected because the pool depth profile could not absorb the amount.
    pub depth_rejections: usize,
    /// State lookups answered from memoization instead of re-quoting.
    pub memoized_hits: usize,
    /// Whether a bound (hops, states, or accounts) cut the search short, so `plan` may be suboptimal.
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
