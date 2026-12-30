//! Differential, property, regression, and benchmark tests for the
//! SOLANA-HFT optimal borrow sizing engine (`optimizer.rs`, `graph.rs`,
//! `analytical.rs`).

use arb_errors::{ArbError, ArbResult};
use arb_protocol_interface::{
    AnalyticCurveProfile, AnalyticCurveSegment, BoundaryFill, DexAdapter, DiscoveredKeys,
    FlashLoanSource, FlashLoanTerms, MintIdentity, PoolDepth, PoolMechanism, ProtocolQuote,
};
use arb_strategy::analytical::{optimize_analytical_route, AnalyticalHop, AnalyticalRouteRequest};
use arb_strategy::costs::net_profit_waterfall;
use arb_strategy::graph::{
    converge_multi_hop_tip_with_sizing_scored_and_impact_limit, evaluate_multi_hop_route,
    optimize_multi_hop_loan_amount_scored_with_impact_limit, MultiHopRoute, RouteHop,
};
use arb_strategy::optimizer::{optimize_loan_amount_with_tip, SizingBounds};
use arb_strategy::{evaluate_loop, ArbLoop, ExternalCosts, LegDirection};
use arb_types::{
    AccountSnapshot, ClockContext, FeeLedger, ProviderId, QuoteProvenance, Slot, SnapshotView,
    SwapForY, TokenPair, UnixTimestampNs, WriteVersion,
};
use proptest::prelude::*;
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

const WSOL: Pubkey = Pubkey::from_str_const("So11111111111111111111111111111111111111112");

fn prov() -> QuoteProvenance {
    QuoteProvenance {
        slot: Slot(100),
        provider: ProviderId::new("diff-test"),
        account_digests: Vec::new(),
        computed_at_ns: UnixTimestampNs(1_000),
    }
}

fn empty_view() -> SnapshotView {
    let clock = ClockContext {
        slot: Slot(100),
        epoch: 1,
        unix_timestamp: 1_700_000_000,
    };
    let mut entries = HashMap::new();
    entries.insert(
        Pubkey::default(),
        AccountSnapshot {
            pubkey: Pubkey::default(),
            owner: Pubkey::default(),
            data: Arc::from([]),
            slot: Slot(100),
            write_version: WriteVersion(1),
            provider: ProviderId::new("diff-test"),
            received_at_ns: UnixTimestampNs(1_000),
        },
    );
    SnapshotView::new(clock, entries)
}

#[derive(Clone)]
struct FixedFlash {
    program: Pubkey,
    mint: Pubkey,
    available: u64,
    fee_num: u64,
    fee_den: u64,
    min_fee: u64,
}

impl FlashLoanSource for FixedFlash {
    fn program_id(&self) -> Pubkey {
        self.program
    }

    fn flash_loan_terms(
        &self,
        _reserve: &Pubkey,
        _view: &SnapshotView,
        amount: u64,
    ) -> ArbResult<FlashLoanTerms> {
        if amount > self.available {
            return Err(ArbError::Protocol("insufficient reserve liquidity".into()));
        }
        let prop = if self.fee_den == 0 || self.fee_num == 0 {
            0
        } else {
            let num = u128::from(amount) * u128::from(self.fee_num);
            let fee = num / u128::from(self.fee_den);
            let rem = num % u128::from(self.fee_den);
            let rounded = if rem * 2 >= u128::from(self.fee_den) {
                fee + 1
            } else {
                fee
            };
            u64::try_from(rounded).unwrap_or(u64::MAX).max(self.min_fee)
        };
        Ok(FlashLoanTerms {
            principal: amount,
            repay_amount: amount,
            origination_fee: prop,
            mint: self.mint,
            required_accounts: vec![],
            provenance: prov(),
        })
    }

    fn flash_fee_fraction(&self, _reserve: &Pubkey, _view: &SnapshotView) -> Option<(u64, u64)> {
        Some((self.fee_num, self.fee_den))
    }

    fn flash_fee_minimum_raw(&self, _reserve: &Pubkey, _view: &SnapshotView) -> Option<u64> {
        Some(self.min_fee)
    }

    fn flash_loan_max_amount(&self, _reserve: &Pubkey, _view: &SnapshotView) -> Option<u64> {
        Some(self.available)
    }

    fn build_flash_instructions(
        &self,
        _reserve: &Pubkey,
        _view: &SnapshotView,
        _terms: &FlashLoanTerms,
        _user: &Pubkey,
        _receiver_ata: &Pubkey,
        _repayer_ata: &Pubkey,
        _borrow_index: u8,
    ) -> ArbResult<(Instruction, Instruction)> {
        Err(ArbError::Protocol("unused".into()))
    }

    fn required_accounts(&self, _reserve: &Pubkey, _view: &SnapshotView) -> ArbResult<Vec<Pubkey>> {
        Ok(vec![])
    }
}

#[derive(Clone)]
enum PoolModel {
    /// Constant product `x * y = k` with input fee in bps.
    Cpmm { rx: u128, ry: u128, fee_bps: u64 },
    /// Piecewise linear DLMM-style bins: `(capacity_in, rate_num, rate_den, fee_bps)`.
    BinLadder { bins: Vec<(u64, u128, u128, u64)> },
    /// Piecewise constant-product CLMM-style ticks: `(capacity_in, virtual_rx, virtual_ry, fee_bps)`.
    TickLadder { ticks: Vec<(u64, u128, u128, u64)> },
    /// Custom exact function `(amount_in -> amount_out)` for synthetic multi-peak tests.
    Custom {
        points_fn: Arc<dyn Fn(u64) -> u64 + Send + Sync>,
    },
}

#[derive(Clone)]
struct PoolSpec {
    x_mint: Pubkey,
    y_mint: Pubkey,
    model: PoolModel,
}

#[derive(Clone)]
struct TestDex {
    program: Pubkey,
    pools: HashMap<Pubkey, PoolSpec>,
}

fn cpmm_out(rx: u128, ry: u128, amount_in: u128, fee_bps: u64) -> Option<(u128, u128)> {
    let fee_factor = 10_000u128.checked_sub(u128::from(fee_bps))?;
    let fee = (amount_in * u128::from(fee_bps)).div_ceil(10_000);
    let eff = amount_in.checked_mul(fee_factor)? / 10_000;
    let out = (eff.checked_mul(ry)?) / (rx.checked_add(eff)?);
    Some((out, fee))
}

impl TestDex {
    fn eval_model(model: &PoolModel, amount_in: u64, swap_for_y: bool) -> ArbResult<(u64, u64)> {
        match model {
            PoolModel::Cpmm { rx, ry, fee_bps } => {
                let (rin, rout) = if swap_for_y { (*rx, *ry) } else { (*ry, *rx) };
                let (out, fee) = cpmm_out(rin, rout, u128::from(amount_in), *fee_bps)
                    .ok_or_else(|| ArbError::Protocol("cpmm overflow".into()))?;
                Ok((
                    u64::try_from(out).map_err(|_| ArbError::Protocol("out overflow".into()))?,
                    u64::try_from(fee).map_err(|_| ArbError::Protocol("fee overflow".into()))?,
                ))
            }
            PoolModel::BinLadder { bins } => {
                let mut left = u128::from(amount_in);
                let mut total_out = 0u128;
                let mut total_fee = 0u128;
                for &(cap, rnum, rden, fee_bps) in bins {
                    if left == 0 {
                        break;
                    }
                    let take = left.min(u128::from(cap));
                    let fee = (take * u128::from(fee_bps)).div_ceil(10_000);
                    let eff = take.saturating_sub(fee);
                    let out = if swap_for_y {
                        eff * rnum / rden
                    } else {
                        eff * rden / rnum
                    };
                    total_out += out;
                    total_fee += fee;
                    left -= take;
                }
                if left > 0 {
                    return Err(ArbError::Protocol(
                        "insufficient bin array liquidity".into(),
                    ));
                }
                Ok((
                    u64::try_from(total_out)
                        .map_err(|_| ArbError::Protocol("out overflow".into()))?,
                    u64::try_from(total_fee)
                        .map_err(|_| ArbError::Protocol("fee overflow".into()))?,
                ))
            }
            PoolModel::TickLadder { ticks } => {
                let mut left = u128::from(amount_in);
                let mut total_out = 0u128;
                let mut total_fee = 0u128;
                for &(cap, vrx, vry, fee_bps) in ticks {
                    if left == 0 {
                        break;
                    }
                    let take = left.min(u128::from(cap));
                    let (rin, rout) = if swap_for_y { (vrx, vry) } else { (vry, vrx) };
                    let (out, fee) = cpmm_out(rin, rout, take, fee_bps)
                        .ok_or_else(|| ArbError::Protocol("tick overflow".into()))?;
                    total_out += out;
                    total_fee += fee;
                    left -= take;
                }
                if left > 0 {
                    return Err(ArbError::Protocol("insufficient tick liquidity".into()));
                }
                Ok((
                    u64::try_from(total_out)
                        .map_err(|_| ArbError::Protocol("out overflow".into()))?,
                    u64::try_from(total_fee)
                        .map_err(|_| ArbError::Protocol("fee overflow".into()))?,
                ))
            }
            PoolModel::Custom { points_fn } => Ok((points_fn(amount_in), 0)),
        }
    }
}

impl DexAdapter for TestDex {
    fn program_id(&self) -> Pubkey {
        self.program
    }

    fn pool_mints(&self, pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
        let p = self
            .pools
            .get(pool)
            .ok_or_else(|| ArbError::Protocol("unknown pool".into()))?;
        Ok(TokenPair::new(p.x_mint, p.y_mint))
    }

    fn mint_identity(
        &self,
        _pool: &Pubkey,
        _view: &SnapshotView,
        _mint: &Pubkey,
    ) -> ArbResult<MintIdentity> {
        Ok(MintIdentity {
            token_program: Pubkey::default(),
            decimals: 9,
        })
    }

    fn mechanism(&self, pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
        match self.pools.get(pool).map(|p| &p.model) {
            Some(PoolModel::Cpmm { .. }) => PoolMechanism::ConstantProduct,
            Some(PoolModel::BinLadder { .. }) => PoolMechanism::SingleBinLadder,
            Some(PoolModel::TickLadder { .. }) => PoolMechanism::ConcentratedRange,
            _ => PoolMechanism::Unknown,
        }
    }

    fn depth_profile(
        &self,
        pool: &Pubkey,
        _view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<PoolDepth> {
        let spec = self.pools.get(pool)?;
        match &spec.model {
            PoolModel::Cpmm { rx, ry, fee_bps } => {
                let (rin, rout) = if swap_for_y.0 { (*rx, *ry) } else { (*ry, *rx) };
                Some(PoolDepth {
                    absorbable_input: rin,
                    marginal_rate: (rout, rin),
                    first_step_depth: u64::try_from(rin).unwrap_or(u64::MAX),
                    step_bps: *fee_bps as u16,
                })
            }
            PoolModel::BinLadder { bins } => {
                let first = bins.first()?;
                let total: u128 = bins.iter().map(|b| u128::from(b.0)).sum();
                let rate = if swap_for_y.0 {
                    (first.1, first.2)
                } else {
                    (first.2, first.1)
                };
                Some(PoolDepth {
                    absorbable_input: total,
                    marginal_rate: rate,
                    first_step_depth: first.0,
                    step_bps: first.3 as u16,
                })
            }
            _ => None,
        }
    }

    fn swap_boundary_capacities(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
        out: &mut [u128; 4],
    ) -> usize {
        self.swap_boundary_capacities_into(pool, view, swap_for_y, out)
            .written
    }

    fn swap_boundary_capacities_into(
        &self,
        pool: &Pubkey,
        _view: &SnapshotView,
        _swap_for_y: SwapForY,
        out: &mut [u128],
    ) -> BoundaryFill {
        out.fill(0);
        let Some(spec) = self.pools.get(pool) else {
            return BoundaryFill::default();
        };
        let mut cumulative = 0u128;
        let mut written = 0usize;
        let mut truncated = false;
        let items: &[(u64, u128, u128, u64)] = match &spec.model {
            PoolModel::BinLadder { bins } => bins,
            PoolModel::TickLadder { ticks } => ticks,
            _ => &[],
        };
        for &(cap, _, _, _) in items {
            if cap == 0 {
                continue;
            }
            cumulative = cumulative.saturating_add(u128::from(cap));
            if written > 0 && cumulative <= out[written - 1] {
                continue;
            }
            if written == out.len() {
                truncated = true;
                break;
            }
            out[written] = cumulative;
            written += 1;
        }
        BoundaryFill {
            written,
            truncated,
            unsupported: false,
        }
    }

    fn analytic_curve_profile(
        &self,
        pool: &Pubkey,
        _view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<AnalyticCurveProfile> {
        let spec = self.pools.get(pool)?;
        match &spec.model {
            PoolModel::Cpmm { rx, ry, fee_bps } => {
                let (rin, rout) = if swap_for_y.0 { (*rx, *ry) } else { (*ry, *rx) };
                let fee_factor = 10_000u128.checked_sub(u128::from(*fee_bps))?;
                Some(AnalyticCurveProfile {
                    monotone_concave: true,
                    complete: true,
                    segments: vec![AnalyticCurveSegment {
                        fee_rate: None,
                        volatility_fee_state: None,
                        input_start: 0,
                        output_start: 0,
                        input_capacity: u128::from(u64::MAX),
                        marginal_rate_num: rout * fee_factor,
                        marginal_rate_den: rin * 10_000,
                        virtual_input_reserve_num: rin * 10_000,
                        virtual_input_reserve_den: fee_factor,
                    }],
                })
            }
            _ => None,
        }
    }

    fn discover_account_keys(
        &self,
        _pool: &Pubkey,
        _bootstrap: &SnapshotView,
        _swap_for_y: SwapForY,
    ) -> ArbResult<DiscoveredKeys> {
        Ok(DiscoveredKeys {
            required: vec![],
            optional: vec![],
        })
    }

    fn quote_exact_in(
        &self,
        pool: &Pubkey,
        _view: &SnapshotView,
        amount_in: u64,
        swap_for_y: SwapForY,
    ) -> ArbResult<ProtocolQuote> {
        let spec = self
            .pools
            .get(pool)
            .ok_or_else(|| ArbError::Protocol("unknown pool".into()))?;
        let (amount_out, fee) = Self::eval_model(&spec.model, amount_in, swap_for_y.0)?;
        let (input_mint, _output_mint) = if swap_for_y.0 {
            (spec.x_mint, spec.y_mint)
        } else {
            (spec.y_mint, spec.x_mint)
        };
        let end_bin = match &spec.model {
            PoolModel::BinLadder { bins } => {
                let mut left = u128::from(amount_in);
                let mut idx = 0i32;
                for (i, b) in bins.iter().enumerate() {
                    if left <= u128::from(b.0) {
                        idx = i as i32;
                        break;
                    }
                    left -= u128::from(b.0);
                    idx = i as i32;
                }
                Some(idx)
            }
            _ => None,
        };
        Ok(ProtocolQuote {
            amount_out,
            consumed_input: amount_in,
            fee,
            fee_mint: input_mint,
            protocol_fee: 0,
            creator_fee: 0,
            creator_fee_mint: input_mint,
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            execution_price_x64: None,
            spot_price_x64: None,
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            swap_for_y,
            end_bin,
            traversed_aux_accounts: vec![],
            required_accounts: vec![*pool],
            provenance: prov(),
        })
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
        Err(ArbError::Protocol("unused".into()))
    }
}

fn exhaustive_best_2pool(
    loop_def: &ArbLoop,
    flash: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    lo: u64,
    hi: u64,
    costs: &ExternalCosts,
) -> (u64, i128, i128) {
    let mut best = (lo, i128::MIN, i128::MIN);
    for a in lo..=hi {
        if let Ok(plan) = evaluate_loop(loop_def, flash, dex, view, a, costs) {
            if plan.net_profit_raw > best.1 {
                best = (a, plan.net_profit_raw, plan.gross_profit_raw);
            }
        }
    }
    best
}

fn exhaustive_best_multi_hop(
    route: &MultiHopRoute,
    flash: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    lo: u64,
    hi: u64,
    costs: &ExternalCosts,
) -> (u64, i128) {
    let mut best = (lo, i128::MIN);
    for a in lo..=hi {
        if let Ok(plan) = evaluate_multi_hop_route(route, flash, dex, view, a, costs) {
            if plan.net_profit_raw > best.1 {
                best = (a, plan.net_profit_raw);
            }
        }
    }
    best
}

#[test]
fn differential_cpmm_closed_form_optimizer_and_exhaustive() {
    let mid = Pubkey::new_unique();
    let pool_a = Pubkey::new_unique();
    let pool_b = Pubkey::new_unique();
    let reserve = Pubkey::new_unique();
    let mut pools = HashMap::new();
    pools.insert(
        pool_a,
        PoolSpec {
            x_mint: WSOL,
            y_mint: mid,
            model: PoolModel::Cpmm {
                rx: 50_000,
                ry: 100_000,
                fee_bps: 30,
            },
        },
    );
    pools.insert(
        pool_b,
        PoolSpec {
            x_mint: WSOL,
            y_mint: mid,
            model: PoolModel::Cpmm {
                rx: 100_000,
                ry: 100_000,
                fee_bps: 30,
            },
        },
    );
    let dex = TestDex {
        program: Pubkey::new_unique(),
        pools,
    };
    let flash = FixedFlash {
        program: Pubkey::new_unique(),
        mint: WSOL,
        available: 50_000,
        fee_num: 1,
        fee_den: 10_000,
        min_fee: 1,
    };
    let view = empty_view();
    let costs = ExternalCosts {
        network_fee_lamports: 500,
        priority_fee_lamports: 100,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };
    let loop_def = ArbLoop {
        flash_reserve: reserve,
        loan_mint: WSOL,
        pool_a,
        pool_b,
    };
    let (ex_a, ex_net, ex_gross) =
        exhaustive_best_2pool(&loop_def, &flash, &dex, &view, 1, 20_000, &costs);
    let analytic = optimize_analytical_route(AnalyticalRouteRequest {
        hops: &[
            AnalyticalHop {
                pool: pool_a,
                swap_for_y: SwapForY::X_TO_Y,
            },
            AnalyticalHop {
                pool: pool_b,
                swap_for_y: SwapForY::Y_TO_X,
            },
        ],
        flash_reserve: &reserve,
        flash_source: &flash,
        dex: &dex,
        view: &view,
        min_loan_amount: 1,
        max_loan_amount: 20_000,
        fixed_external_cost_raw: 600,
        tip_policy: None,
    })
    .expect("analytical cpmm optimum");
    let analytic_plan = evaluate_loop(&loop_def, &flash, &dex, &view, analytic.loan_amount, &costs)
        .expect("exact quote at analytical optimum");
    let report = optimize_loan_amount_with_tip(
        &loop_def,
        &flash,
        &dex,
        &view,
        SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: 20_000,
        },
        256,
        10_000,
        10_000,
        &costs,
        None,
    )
    .expect("optimizer cpmm");
    let route = MultiHopRoute {
        flash_reserve: reserve,
        loan_mint: WSOL,
        hops: vec![
            RouteHop {
                pool: pool_a,
                direction: LegDirection {
                    input_mint: WSOL,
                    output_mint: mid,
                    swap_for_y: SwapForY::X_TO_Y,
                },
            },
            RouteHop {
                pool: pool_b,
                direction: LegDirection {
                    input_mint: mid,
                    output_mint: WSOL,
                    swap_for_y: SwapForY::Y_TO_X,
                },
            },
        ],
    };
    let mh = optimize_multi_hop_loan_amount_scored_with_impact_limit(
        &route,
        &flash,
        &dex,
        &view,
        SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: 20_000,
        },
        256,
        &costs,
        None,
        |p| (p.net_profit_raw, p.net_profit_raw),
    )
    .expect("multi-hop cpmm");

    assert!(ex_net > 0);
    // Continuous analytical optimum can sit on a 1-raw integer-floor rounding
    // plateau relative to exhaustive search; assert exact or <= 1 raw gap.
    let analytic_regret = ex_net.saturating_sub(analytic_plan.net_profit_raw);
    let opt_regret = ex_net.saturating_sub(report.best_net_after_fees);
    let mh_regret = ex_net.saturating_sub(mh.best_net_after_fees);
    assert!(
        analytic_regret <= 1,
        "analytic regret {analytic_regret} too large (analytic={} net={}, ex={ex_a} net={ex_net})",
        analytic.loan_amount,
        analytic_plan.net_profit_raw
    );
    assert!(
        opt_regret <= 1,
        "optimizer regret {opt_regret} too large (opt={} net={}, ex={ex_a} net={ex_net})",
        report.plan.loan_amount,
        report.best_net_after_fees
    );
    assert!(
        mh_regret <= 1,
        "multi-hop regret {mh_regret} too large (mh={} net={}, ex={ex_a} net={ex_net})",
        mh.plan.loan_amount,
        mh.best_net_after_fees
    );
    eprintln!(
        "DIFF CPMM: exhaustive=({ex_a}, gross={ex_gross}, net={ex_net}) analytic=({}, net={}, regret={analytic_regret}) opt=({}, net={}, evals={}, regret={opt_regret}) mh=({}, net={}, evals={}, regret={mh_regret})",
        analytic.loan_amount, analytic_plan.net_profit_raw,
        report.plan.loan_amount, report.best_net_after_fees, report.evaluated,
        mh.plan.loan_amount, mh.best_net_after_fees, mh.evaluated
    );
}

#[test]
fn differential_dlmm_bins_and_clmm_ticks_match_exhaustive() {
    let mid = Pubkey::new_unique();
    let pool_a = Pubkey::new_unique();
    let pool_b = Pubkey::new_unique();
    let reserve = Pubkey::new_unique();
    let mut pools = HashMap::new();
    pools.insert(
        pool_a,
        PoolSpec {
            x_mint: WSOL,
            y_mint: mid,
            model: PoolModel::BinLadder {
                bins: vec![
                    (1_500, 125, 100, 10),
                    (2_000, 112, 100, 20),
                    (2_000, 95, 100, 50),
                ],
            },
        },
    );
    pools.insert(
        pool_b,
        PoolSpec {
            x_mint: WSOL,
            y_mint: mid,
            model: PoolModel::TickLadder {
                ticks: vec![(2_000, 20_000, 20_000, 25), (3_000, 40_000, 38_000, 25)],
            },
        },
    );
    let dex = TestDex {
        program: Pubkey::new_unique(),
        pools,
    };
    let flash = FixedFlash {
        program: Pubkey::new_unique(),
        mint: WSOL,
        available: 10_000,
        fee_num: 1,
        fee_den: 100_000,
        min_fee: 1,
    };
    let view = empty_view();
    let costs = ExternalCosts {
        network_fee_lamports: 10,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };
    let loop_def = ArbLoop {
        flash_reserve: reserve,
        loan_mint: WSOL,
        pool_a,
        pool_b,
    };
    let (ex_a, ex_net, _) = exhaustive_best_2pool(&loop_def, &flash, &dex, &view, 1, 5_500, &costs);
    let report = optimize_loan_amount_with_tip(
        &loop_def,
        &flash,
        &dex,
        &view,
        SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: 5_500,
        },
        256,
        10_000,
        10_000,
        &costs,
        None,
    )
    .expect("dlmm->clmm optimizer");
    assert_eq!(
        report.best_net_after_fees, ex_net,
        "dlmm->clmm opt=({}, {}) != ex=({ex_a}, {ex_net})",
        report.plan.loan_amount, report.best_net_after_fees
    );
    eprintln!(
        "DIFF DLMM->CLMM: exhaustive=({ex_a}, net={ex_net}) opt=({}, net={}, evals={})",
        report.plan.loan_amount, report.best_net_after_fees, report.evaluated
    );
}

#[test]
fn differential_multipeak_route_finds_narrow_secondary_peak() {
    let mid = Pubkey::new_unique();
    let pool_a = Pubkey::new_unique();
    let pool_b = Pubkey::new_unique();
    let reserve = Pubkey::new_unique();
    let mut pools = HashMap::new();
    pools.insert(
        pool_a,
        PoolSpec {
            x_mint: WSOL,
            y_mint: mid,
            model: PoolModel::Custom {
                points_fn: Arc::new(|x| {
                    // Peak 1 near x = 200 (height ~ +80), Peak 2 sharper near x = 777 (height ~ +220).
                    let p1 = 80i64 - ((x as i64 - 200).abs() / 2);
                    let p2 = 220i64 - (x as i64 - 777).abs().saturating_mul(2);
                    let bonus = p1.max(p2).max(0) as u64;
                    x.saturating_add(bonus)
                }),
            },
        },
    );
    pools.insert(
        pool_b,
        PoolSpec {
            x_mint: WSOL,
            y_mint: mid,
            model: PoolModel::Custom {
                points_fn: Arc::new(|x| x),
            },
        },
    );
    let dex = TestDex {
        program: Pubkey::new_unique(),
        pools,
    };
    let flash = FixedFlash {
        program: Pubkey::new_unique(),
        mint: WSOL,
        available: 5_000,
        fee_num: 0,
        fee_den: 1,
        min_fee: 0,
    };
    let view = empty_view();
    let costs = ExternalCosts {
        network_fee_lamports: 0,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };
    let route = MultiHopRoute {
        flash_reserve: reserve,
        loan_mint: WSOL,
        hops: vec![
            RouteHop {
                pool: pool_a,
                direction: LegDirection {
                    input_mint: WSOL,
                    output_mint: mid,
                    swap_for_y: SwapForY::X_TO_Y,
                },
            },
            RouteHop {
                pool: pool_b,
                direction: LegDirection {
                    input_mint: mid,
                    output_mint: WSOL,
                    swap_for_y: SwapForY::Y_TO_X,
                },
            },
        ],
    };
    let (ex_a, ex_net) = exhaustive_best_multi_hop(&route, &flash, &dex, &view, 1, 2_000, &costs);
    let mh = optimize_multi_hop_loan_amount_scored_with_impact_limit(
        &route,
        &flash,
        &dex,
        &view,
        SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: 2_000,
        },
        256,
        &costs,
        None,
        |p| (p.net_profit_raw, p.net_profit_raw),
    )
    .expect("multi-peak route");
    assert_eq!(ex_a, 777);
    assert_eq!(
        mh.best_net_after_fees, ex_net,
        "mh=({}, {}) != ex=({ex_a}, {ex_net})",
        mh.plan.loan_amount, mh.best_net_after_fees
    );
}

#[test]
fn regression_shrinking_step_refinement_finds_off_grid_peak() {
    let mid = Pubkey::new_unique();
    let pool_a = Pubkey::new_unique();
    let pool_b = Pubkey::new_unique();
    let reserve = Pubkey::new_unique();
    let mut pools = HashMap::new();
    pools.insert(
        pool_a,
        PoolSpec {
            x_mint: WSOL,
            y_mint: mid,
            model: PoolModel::Custom {
                // Sharp peak at 12_345 inside [1, 100_000], far from span/4 = 25_000.
                points_fn: Arc::new(|x| {
                    let dist = (x as i64 - 12_345).unsigned_abs();
                    x.saturating_add(500u64.saturating_sub(dist / 2))
                }),
            },
        },
    );
    pools.insert(
        pool_b,
        PoolSpec {
            x_mint: WSOL,
            y_mint: mid,
            model: PoolModel::Custom {
                points_fn: Arc::new(|x| x),
            },
        },
    );
    let dex = TestDex {
        program: Pubkey::new_unique(),
        pools,
    };
    let flash = FixedFlash {
        program: Pubkey::new_unique(),
        mint: WSOL,
        available: 100_000,
        fee_num: 0,
        fee_den: 1,
        min_fee: 0,
    };
    let view = empty_view();
    let costs = ExternalCosts {
        network_fee_lamports: 0,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };
    let loop_def = ArbLoop {
        flash_reserve: reserve,
        loan_mint: WSOL,
        pool_a,
        pool_b,
    };
    let report = optimize_loan_amount_with_tip(
        &loop_def,
        &flash,
        &dex,
        &view,
        SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: 100_000,
        },
        128,
        10_000,
        10_000,
        &costs,
        None,
    )
    .expect("off-grid refinement");
    assert!(
        (report.plan.loan_amount as i64 - 12_345).abs() <= 1,
        "got loan_amount={}, net={}",
        report.plan.loan_amount,
        report.best_net_after_fees
    );
    assert_eq!(report.best_net_after_fees, 500);
}

#[test]
fn regression_stale_pass1_tip_does_not_reject_smaller_profitable_candidate() {
    let mid = Pubkey::new_unique();
    let pool_a = Pubkey::new_unique();
    let pool_b = Pubkey::new_unique();
    let reserve = Pubkey::new_unique();
    let mut pools = HashMap::new();
    pools.insert(
        pool_a,
        PoolSpec {
            x_mint: WSOL,
            y_mint: mid,
            model: PoolModel::Custom {
                // Constant small gross edge of +500 across [1, 1000]
                points_fn: Arc::new(|x| x.saturating_add(500)),
            },
        },
    );
    pools.insert(
        pool_b,
        PoolSpec {
            x_mint: WSOL,
            y_mint: mid,
            model: PoolModel::Custom {
                points_fn: Arc::new(|x| x),
            },
        },
    );
    let dex = TestDex {
        program: Pubkey::new_unique(),
        pools,
    };
    let flash = FixedFlash {
        program: Pubkey::new_unique(),
        mint: WSOL,
        available: 1_000,
        fee_num: 0,
        fee_den: 1,
        min_fee: 0,
    };
    let view = empty_view();
    // Simulate a stale high pass-1 tip (900 lamports > gross 500 lamports).
    let mut costs = ExternalCosts {
        network_fee_lamports: 10,
        priority_fee_lamports: 0,
        tip_lamports: 900,
        raw_per_lamport: Some((1, 1)),
    };
    let route = MultiHopRoute {
        flash_reserve: reserve,
        loan_mint: WSOL,
        hops: vec![
            RouteHop {
                pool: pool_a,
                direction: LegDirection {
                    input_mint: WSOL,
                    output_mint: mid,
                    swap_for_y: SwapForY::X_TO_Y,
                },
            },
            RouteHop {
                pool: pool_b,
                direction: LegDirection {
                    input_mint: mid,
                    output_mint: WSOL,
                    swap_for_y: SwapForY::Y_TO_X,
                },
            },
        ],
    };
    // Candidate's own dynamic tip is 50% of gross (250 lamports), so true net is 500 - 10 - 250 = +240.
    let conv = converge_multi_hop_tip_with_sizing_scored_and_impact_limit(
        &route,
        &flash,
        &dex,
        &view,
        SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: 1_000,
        },
        64,
        &mut costs,
        |gross| Ok(if gross > 0 { (gross / 2) as u64 } else { 0 }),
        4,
        None,
        |plan, modeled_tip| {
            let own_tip = if plan.gross_profit_raw > 0 {
                plan.gross_profit_raw / 2
            } else {
                0
            };
            let net = plan.net_profit_raw + i128::from(modeled_tip) - own_tip;
            (net, net)
        },
    )
    .expect("tip convergence with stale initial tip");
    assert_eq!(conv.tip_lamports, 250);
    assert_eq!(conv.plan.net_profit_raw, 240);
}

#[test]
fn benchmark_100_500_1000_route_candidates() {
    let view = empty_view();
    let reserve = Pubkey::new_unique();
    let mid = Pubkey::new_unique();
    let costs = ExternalCosts {
        network_fee_lamports: 500,
        priority_fee_lamports: 100,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };
    for count in [100usize, 500, 1_000] {
        let start = Instant::now();
        let mut total_evals = 0usize;
        let mut max_regret = 0i128;
        for i in 0..count {
            let pool_a = Pubkey::new_unique();
            let pool_b = Pubkey::new_unique();
            let rx_a = 40_000u128 + (i as u128 % 25) * 2_000;
            let ry_a = 90_000u128 + (i as u128 % 17) * 3_000;
            let mut pools = HashMap::new();
            pools.insert(
                pool_a,
                PoolSpec {
                    x_mint: WSOL,
                    y_mint: mid,
                    model: PoolModel::Cpmm {
                        rx: rx_a,
                        ry: ry_a,
                        fee_bps: 30,
                    },
                },
            );
            pools.insert(
                pool_b,
                PoolSpec {
                    x_mint: WSOL,
                    y_mint: mid,
                    model: PoolModel::Cpmm {
                        rx: 100_000,
                        ry: 100_000,
                        fee_bps: 30,
                    },
                },
            );
            let dex = TestDex {
                program: Pubkey::new_unique(),
                pools,
            };
            let flash = FixedFlash {
                program: Pubkey::new_unique(),
                mint: WSOL,
                available: 30_000,
                fee_num: 1,
                fee_den: 10_000,
                min_fee: 1,
            };
            let loop_def = ArbLoop {
                flash_reserve: reserve,
                loan_mint: WSOL,
                pool_a,
                pool_b,
            };
            let rep = optimize_loan_amount_with_tip(
                &loop_def,
                &flash,
                &dex,
                &view,
                SizingBounds {
                    min_loan_amount: 1,
                    max_loan_amount: 30_000,
                },
                128,
                10_000,
                10_000,
                &costs,
                None,
            )
            .expect("bench route");
            total_evals += rep.evaluated;
            if i < 10 {
                let (_, ex_net, _) =
                    exhaustive_best_2pool(&loop_def, &flash, &dex, &view, 1, 15_000, &costs);
                let regret = ex_net.saturating_sub(rep.best_net_after_fees);
                if regret > max_regret {
                    max_regret = regret;
                }
            }
        }
        let elapsed = start.elapsed();
        eprintln!(
            "BENCH N={count}: total_ms={:.2} avg_evals={:.1} routes_per_sec={:.1} sample_max_regret={max_regret}",
            elapsed.as_secs_f64() * 1000.0,
            total_evals as f64 / count as f64,
            count as f64 / elapsed.as_secs_f64().max(1e-9),
        );
        assert!(
            max_regret <= 1,
            "expected <= 1 raw integer-rounding regret on sampled CPMM routes, got {max_regret}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn prop_exact_quote_waterfall_no_double_counting_and_bounds_respected(
        rx_a in 10_000u128..200_000u128,
        ry_a in 10_000u128..200_000u128,
        fee_bps in 5u64..100u64,
        available in 500u64..10_000u64,
        net_fee in 0u64..1_000u64,
        prio_fee in 0u64..1_000u64,
    ) {
        let mid = Pubkey::new_unique();
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let mut pools = HashMap::new();
        pools.insert(
            pool_a,
            PoolSpec {
                x_mint: WSOL,
                y_mint: mid,
                model: PoolModel::Cpmm { rx: rx_a, ry: ry_a, fee_bps },
            },
        );
        pools.insert(
            pool_b,
            PoolSpec {
                x_mint: WSOL,
                y_mint: mid,
                model: PoolModel::Cpmm { rx: 100_000, ry: 100_000, fee_bps: 30 },
            },
        );
        let dex = TestDex { program: Pubkey::new_unique(), pools };
        let flash = FixedFlash {
            program: Pubkey::new_unique(),
            mint: WSOL,
            available,
            fee_num: 1,
            fee_den: 10_000,
            min_fee: 1,
        };
        let view = empty_view();
        let costs = ExternalCosts {
            network_fee_lamports: net_fee,
            priority_fee_lamports: prio_fee,
            tip_lamports: 0,
            raw_per_lamport: Some((1, 1)),
        };
        let loop_def = ArbLoop { flash_reserve: reserve, loan_mint: WSOL, pool_a, pool_b };
        let res = optimize_loan_amount_with_tip(
            &loop_def,
            &flash,
            &dex,
            &view,
            SizingBounds { min_loan_amount: 1, max_loan_amount: available },
            64,
            10_000,
            10_000,
            &costs,
            None,
        );
        if let Ok(rep) = res {
            prop_assert!(rep.plan.loan_amount >= 1 && rep.plan.loan_amount <= available);
            let direct = evaluate_loop(&loop_def, &flash, &dex, &view, rep.plan.loan_amount, &costs).unwrap();
            prop_assert_eq!(rep.best_net_after_fees, direct.net_profit_raw);
            let expected_net = net_profit_waterfall(
                i128::from(direct.leg_b.amount_out) - i128::from(direct.loan_amount),
                direct.flash_terms.origination_fee,
                i128::from(net_fee) + i128::from(prio_fee),
            ).unwrap();
            prop_assert_eq!(direct.net_profit_raw, expected_net);
        }
    }
}

#[test]
fn differential_three_hop_matches_exhaustive() {
    let m1 = Pubkey::new_unique();
    let m2 = Pubkey::new_unique();
    let p1 = Pubkey::new_unique();
    let p2 = Pubkey::new_unique();
    let p3 = Pubkey::new_unique();
    let reserve = Pubkey::new_unique();
    let mut pools = HashMap::new();
    pools.insert(
        p1,
        PoolSpec {
            x_mint: WSOL,
            y_mint: m1,
            model: PoolModel::Cpmm {
                rx: 30_000,
                ry: 45_000,
                fee_bps: 20,
            },
        },
    );
    pools.insert(
        p2,
        PoolSpec {
            x_mint: m1,
            y_mint: m2,
            model: PoolModel::Cpmm {
                rx: 40_000,
                ry: 45_000,
                fee_bps: 20,
            },
        },
    );
    pools.insert(
        p3,
        PoolSpec {
            x_mint: m2,
            y_mint: WSOL,
            model: PoolModel::Cpmm {
                rx: 40_000,
                ry: 42_000,
                fee_bps: 20,
            },
        },
    );
    let dex = TestDex {
        program: Pubkey::new_unique(),
        pools,
    };
    let flash = FixedFlash {
        program: Pubkey::new_unique(),
        mint: WSOL,
        available: 10_000,
        fee_num: 1,
        fee_den: 10_000,
        min_fee: 1,
    };
    let view = empty_view();
    let costs = ExternalCosts {
        network_fee_lamports: 200,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };
    let route = MultiHopRoute {
        flash_reserve: reserve,
        loan_mint: WSOL,
        hops: vec![
            RouteHop {
                pool: p1,
                direction: LegDirection {
                    input_mint: WSOL,
                    output_mint: m1,
                    swap_for_y: SwapForY::X_TO_Y,
                },
            },
            RouteHop {
                pool: p2,
                direction: LegDirection {
                    input_mint: m1,
                    output_mint: m2,
                    swap_for_y: SwapForY::X_TO_Y,
                },
            },
            RouteHop {
                pool: p3,
                direction: LegDirection {
                    input_mint: m2,
                    output_mint: WSOL,
                    swap_for_y: SwapForY::X_TO_Y,
                },
            },
        ],
    };
    let (ex_a, ex_net) = exhaustive_best_multi_hop(&route, &flash, &dex, &view, 1, 5_000, &costs);
    let mh = optimize_multi_hop_loan_amount_scored_with_impact_limit(
        &route,
        &flash,
        &dex,
        &view,
        SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: 5_000,
        },
        256,
        &costs,
        None,
        |p| (p.net_profit_raw, p.net_profit_raw),
    )
    .expect("3-hop");
    assert_eq!(
        mh.best_net_after_fees, ex_net,
        "3-hop mh=({}, {}) != ex=({ex_a}, {ex_net})",
        mh.plan.loan_amount, mh.best_net_after_fees
    );
    let _ = FeeLedger::new();
    eprintln!(
        "DIFF 3-HOP: exhaustive=({ex_a}, net={ex_net}) mh=({}, net={}, evals={})",
        mh.plan.loan_amount, mh.best_net_after_fees, mh.evaluated
    );
}

struct Rng64(u64);
impl Rng64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(2685821657736338717)
    }
    fn range(&mut self, lo: u64, hi_inclusive: u64) -> u64 {
        if lo >= hi_inclusive {
            return lo;
        }
        lo + (self.next_u64() % (hi_inclusive - lo + 1))
    }
}

#[test]
fn regression_2hop_multipeak_refinement_finds_narrow_secondary_peak() {
    let p_a = Pubkey::new_unique();
    let p_b = Pubkey::new_unique();
    let reserve = Pubkey::new_unique();
    let mid = Pubkey::new_unique();
    let mut pools = HashMap::new();
    // Broad shallow peak around 100 (+10 profit) vs sharper narrow peak at 733 (+28 profit).
    pools.insert(
        p_a,
        PoolSpec {
            x_mint: WSOL,
            y_mint: mid,
            model: PoolModel::Custom {
                points_fn: Arc::new(|a| {
                    let bump1 = if (60..=160).contains(&a) {
                        10u64.saturating_sub(a.abs_diff(110) / 10)
                    } else {
                        0
                    };
                    let bump2 = if (720..=748).contains(&a) {
                        35u64.saturating_sub(a.abs_diff(733))
                    } else {
                        0
                    };
                    a.saturating_add(bump1.max(bump2))
                }),
            },
        },
    );
    pools.insert(
        p_b,
        PoolSpec {
            x_mint: WSOL,
            y_mint: mid,
            model: PoolModel::Custom {
                points_fn: Arc::new(|y| y),
            },
        },
    );
    let dex = TestDex {
        program: Pubkey::new_unique(),
        pools,
    };
    let flash = FixedFlash {
        program: Pubkey::new_unique(),
        mint: WSOL,
        available: 2_000,
        fee_num: 0,
        fee_den: 10_000,
        min_fee: 0,
    };
    let view = empty_view();
    let costs = ExternalCosts {
        network_fee_lamports: 0,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };
    let loop_def = ArbLoop {
        flash_reserve: reserve,
        loan_mint: WSOL,
        pool_a: p_a,
        pool_b: p_b,
    };
    let (ex_a, ex_net, _ex_gross) =
        exhaustive_best_2pool(&loop_def, &flash, &dex, &view, 1, 1_000, &costs);
    assert_eq!(ex_a, 733);
    assert_eq!(ex_net, 35);
    let rep = optimize_loan_amount_with_tip(
        &loop_def,
        &flash,
        &dex,
        &view,
        SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: 1_000,
        },
        256,
        10_000,
        10_000,
        &costs,
        None,
    )
    .expect("2-hop multipeak");
    assert_eq!(
        rep.best_net_after_fees, ex_net,
        "2-hop opt=({}, {}, refined={}) != exhaustive=({ex_a}, {ex_net})",
        rep.plan.loan_amount, rep.best_net_after_fees, rep.refined
    );
    assert_eq!(rep.plan.loan_amount, ex_a);
}

#[test]
fn oracle_500_scenarios_production_vs_brute_force() {
    run_oracle_suite("ORACLE_500", 500, 0x501A_4A7F_2026_1226);
}

#[test]
#[ignore = "5000-scenario exhaustive suite; run explicitly in --release via -- --ignored"]
fn oracle_5000_scenarios_production_vs_brute_force() {
    run_oracle_suite("ORACLE_5000", 5_000, 0x501A_5000_2026_1227);
}

fn run_oracle_suite(label: &str, total_scenarios: usize, seed: u64) {
    let mut rng = Rng64(seed);
    let view = empty_view();
    let mid = Pubkey::new_unique();
    let mid2 = Pubkey::new_unique();
    let reserve = Pubkey::new_unique();

    let mut exact_matches = 0usize;
    let mut missed_opportunities = 0usize;
    let mut missed_1_raw_unit = 0usize;
    let mut false_positives = 0usize;
    let mut max_profit_diff: i128 = 0;
    let mut total_evals: usize = 0;
    let mut latencies_us: Vec<u128> = Vec::with_capacity(total_scenarios);

    let mut marginal_rejected = 0usize;
    let mut equal_net_borrow_diffs = 0usize;
    let mut diag_by_family = [0usize; 10];
    let mut diag_lines: Vec<String> = Vec::new();
    let diag_enabled = std::env::var_os("DIAG_ORACLE").is_some();
    let mut missed_details: Vec<String> = Vec::new();
    let mut max_diff_details = String::new();

    // 10 diverse scenario families × 50 scenarios = 500 total
    for idx in 0..total_scenarios {
        let family = idx % 10;
        let p_a = Pubkey::new_unique();
        let p_b = Pubkey::new_unique();
        let p_c = Pubkey::new_unique();
        let mut pools = HashMap::new();

        let (is_3hop, hi, fee_num, fee_den, min_fee, avail, net_fee) = match family {
            // 0: Shallow CPMM <-> CPMM
            0 => {
                let rx_a = u128::from(rng.range(4_000, 12_000));
                let ry_a = rx_a + u128::from(rng.range(200, 1_800));
                let rx_b = u128::from(rng.range(4_000, 12_000));
                let ry_b = rx_b;
                pools.insert(
                    p_a,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: rx_a,
                            ry: ry_a,
                            fee_bps: rng.range(1, 25),
                        },
                    },
                );
                pools.insert(
                    p_b,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: rx_b,
                            ry: ry_b,
                            fee_bps: rng.range(1, 25),
                        },
                    },
                );
                (
                    false,
                    600u64,
                    rng.range(0, 5),
                    10_000u64,
                    1u64,
                    10_000u64,
                    rng.range(0, 20),
                )
            }
            // 1: Deep CPMM <-> CPMM
            1 => {
                let rx_a = u128::from(rng.range(80_000, 200_000));
                let ry_a = rx_a + u128::from(rng.range(1_000, 8_000));
                let rx_b = u128::from(rng.range(80_000, 200_000));
                let ry_b = rx_b;
                pools.insert(
                    p_a,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: rx_a,
                            ry: ry_a,
                            fee_bps: rng.range(1, 20),
                        },
                    },
                );
                pools.insert(
                    p_b,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: rx_b,
                            ry: ry_b,
                            fee_bps: rng.range(1, 20),
                        },
                    },
                );
                (
                    false,
                    600u64,
                    1u64,
                    10_000u64,
                    1u64,
                    10_000u64,
                    rng.range(0, 30),
                )
            }
            // 2: Multi-bin DLMM ladder <-> CPMM
            2 => {
                let b1 = rng.range(40, 140);
                let b2 = rng.range(60, 180);
                let b3 = rng.range(200, 500);
                let bins = vec![
                    (
                        b1,
                        10_300 + u128::from(rng.range(0, 300)),
                        10_000,
                        rng.range(1, 15),
                    ),
                    (
                        b2,
                        10_050 + u128::from(rng.range(0, 150)),
                        10_000,
                        rng.range(1, 15),
                    ),
                    (
                        b3,
                        9_850 + u128::from(rng.range(0, 100)),
                        10_000,
                        rng.range(1, 15),
                    ),
                ];
                pools.insert(
                    p_a,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::BinLadder { bins },
                    },
                );
                let rx_b = u128::from(rng.range(20_000, 60_000));
                pools.insert(
                    p_b,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: rx_b,
                            ry: rx_b,
                            fee_bps: rng.range(1, 15),
                        },
                    },
                );
                (
                    false,
                    500u64,
                    1u64,
                    10_000u64,
                    1u64,
                    10_000u64,
                    rng.range(0, 10),
                )
            }
            // 3: Multi-tick CLMM ladder <-> DLMM ladder
            3 => {
                let t1 = rng.range(60, 180);
                let t2 = rng.range(100, 260);
                let ticks = vec![
                    (
                        t1,
                        12_000,
                        12_000 + u128::from(rng.range(400, 1_400)),
                        rng.range(1, 10),
                    ),
                    (
                        t2,
                        30_000,
                        30_000 + u128::from(rng.range(100, 600)),
                        rng.range(1, 10),
                    ),
                ];
                let bins = vec![
                    (rng.range(80, 220), 10_000, 10_000, rng.range(1, 10)),
                    (rng.range(200, 500), 10_100, 10_000, rng.range(1, 15)),
                ];
                pools.insert(
                    p_a,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::TickLadder { ticks },
                    },
                );
                pools.insert(
                    p_b,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::BinLadder { bins },
                    },
                );
                (
                    false,
                    400u64,
                    1u64,
                    10_000u64,
                    1u64,
                    10_000u64,
                    rng.range(0, 8),
                )
            }
            // 4: 3-DEX mixed cycle (CPMM -> DLMM -> CLMM)
            4 => {
                let rx1 = u128::from(rng.range(15_000, 40_000));
                pools.insert(
                    p_a,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: rx1,
                            ry: rx1 + u128::from(rng.range(500, 2_500)),
                            fee_bps: rng.range(1, 12),
                        },
                    },
                );
                pools.insert(
                    p_b,
                    PoolSpec {
                        x_mint: mid,
                        y_mint: mid2,
                        model: PoolModel::BinLadder {
                            bins: vec![
                                (rng.range(60, 160), 10_250, 10_000, rng.range(1, 10)),
                                (rng.range(150, 400), 10_020, 10_000, rng.range(1, 10)),
                            ],
                        },
                    },
                );
                let rx3 = u128::from(rng.range(15_000, 40_000));
                pools.insert(
                    p_c,
                    PoolSpec {
                        x_mint: mid2,
                        y_mint: WSOL,
                        model: PoolModel::TickLadder {
                            ticks: vec![
                                (
                                    rng.range(100, 250),
                                    rx3,
                                    rx3 + u128::from(rng.range(0, 800)),
                                    rng.range(1, 10),
                                ),
                                (300, rx3 * 2, rx3 * 2, rng.range(1, 15)),
                            ],
                        },
                    },
                );
                (
                    true,
                    300u64,
                    1u64,
                    10_000u64,
                    1u64,
                    10_000u64,
                    rng.range(0, 15),
                )
            }
            // 5: Multiple local maxima (2 distinct peaks with valley)
            5 => {
                let c1 = rng.range(50, 140);
                let c2 = rng.range(240, 390);
                let h1 = rng.range(8, 22);
                let h2 = rng.range(12, 36);
                pools.insert(
                    p_a,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Custom {
                            points_fn: Arc::new(move |a| {
                                let p1 = if a.abs_diff(c1) <= 22 {
                                    h1.saturating_sub(a.abs_diff(c1) / 2)
                                } else {
                                    0
                                };
                                let p2 = if a.abs_diff(c2) <= 22 {
                                    h2.saturating_sub(a.abs_diff(c2) / 2)
                                } else {
                                    0
                                };
                                a.saturating_add(p1.max(p2))
                            }),
                        },
                    },
                );
                pools.insert(
                    p_b,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Custom {
                            points_fn: Arc::new(|y| y),
                        },
                    },
                );
                (false, 450u64, 0u64, 10_000u64, 0u64, 10_000u64, 0u64)
            }
            // 6: High / dynamic-style fees (Token-2022 / volatile fee regime)
            6 => {
                let rx_a = u128::from(rng.range(10_000, 30_000));
                let ry_a = rx_a + u128::from(rng.range(600, 3_000));
                let fee_a = rng.range(30, 150);
                let fee_b = rng.range(30, 150);
                pools.insert(
                    p_a,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: rx_a,
                            ry: ry_a,
                            fee_bps: fee_a,
                        },
                    },
                );
                pools.insert(
                    p_b,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: rx_a,
                            ry: rx_a,
                            fee_bps: fee_b,
                        },
                    },
                );
                (
                    false,
                    400u64,
                    rng.range(1, 20),
                    10_000u64,
                    1u64,
                    10_000u64,
                    rng.range(0, 10),
                )
            }
            // 7: Positive gross / negative net (fixed cost dominates)
            7 => {
                let rx_a = u128::from(rng.range(15_000, 30_000));
                let ry_a = rx_a + u128::from(rng.range(300, 900));
                pools.insert(
                    p_a,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: rx_a,
                            ry: ry_a,
                            fee_bps: 5,
                        },
                    },
                );
                pools.insert(
                    p_b,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: rx_a,
                            ry: rx_a,
                            fee_bps: 5,
                        },
                    },
                );
                (
                    false,
                    400u64,
                    1u64,
                    10_000u64,
                    1u64,
                    10_000u64,
                    rng.range(200, 1_000),
                )
            }
            // 8: Unprofitable / negative spread everywhere
            8 => {
                let rx_a = u128::from(rng.range(10_000, 25_000));
                let ry_a = rx_a - u128::from(rng.range(100, 800));
                pools.insert(
                    p_a,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: rx_a,
                            ry: ry_a,
                            fee_bps: rng.range(10, 40),
                        },
                    },
                );
                pools.insert(
                    p_b,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: rx_a,
                            ry: rx_a,
                            fee_bps: rng.range(10, 40),
                        },
                    },
                );
                (
                    false,
                    350u64,
                    1u64,
                    10_000u64,
                    1u64,
                    10_000u64,
                    rng.range(5, 50),
                )
            }
            // 9: Insufficient Kamino liquidity / rounding edge cases
            _ => {
                let rx_a = u128::from(rng.range(2_000, 6_000));
                let ry_a = rx_a + u128::from(rng.range(200, 900));
                pools.insert(
                    p_a,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: rx_a,
                            ry: ry_a,
                            fee_bps: rng.range(1, 10),
                        },
                    },
                );
                pools.insert(
                    p_b,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: rx_a,
                            ry: rx_a,
                            fee_bps: rng.range(1, 10),
                        },
                    },
                );
                let kamino_cap = rng.range(25, 220);
                (
                    false,
                    350u64,
                    1u64,
                    10_000u64,
                    1u64,
                    kamino_cap,
                    rng.range(0, 5),
                )
            }
        };

        let dex = TestDex {
            program: Pubkey::new_unique(),
            pools,
        };
        let flash = FixedFlash {
            program: Pubkey::new_unique(),
            mint: WSOL,
            available: avail,
            fee_num,
            fee_den,
            min_fee,
        };
        let costs = ExternalCosts {
            network_fee_lamports: net_fee,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            raw_per_lamport: Some((1, 1)),
        };

        let started = Instant::now();
        let (ex_a, ex_net, prod_a, prod_net, evals) = if is_3hop {
            let route = MultiHopRoute {
                flash_reserve: reserve,
                loan_mint: WSOL,
                hops: vec![
                    RouteHop {
                        pool: p_a,
                        direction: LegDirection {
                            input_mint: WSOL,
                            output_mint: mid,
                            swap_for_y: SwapForY::X_TO_Y,
                        },
                    },
                    RouteHop {
                        pool: p_b,
                        direction: LegDirection {
                            input_mint: mid,
                            output_mint: mid2,
                            swap_for_y: SwapForY::X_TO_Y,
                        },
                    },
                    RouteHop {
                        pool: p_c,
                        direction: LegDirection {
                            input_mint: mid2,
                            output_mint: WSOL,
                            swap_for_y: SwapForY::X_TO_Y,
                        },
                    },
                ],
            };
            let (ex_a, ex_net) =
                exhaustive_best_multi_hop(&route, &flash, &dex, &view, 1, hi, &costs);
            let mh = optimize_multi_hop_loan_amount_scored_with_impact_limit(
                &route,
                &flash,
                &dex,
                &view,
                SizingBounds {
                    min_loan_amount: 1,
                    max_loan_amount: hi,
                },
                160,
                &costs,
                None,
                |p| (p.net_profit_raw, p.net_profit_raw),
            )
            .expect("3-hop oracle scenario");
            (
                ex_a,
                ex_net,
                mh.plan.loan_amount,
                mh.best_net_after_fees,
                mh.evaluated,
            )
        } else {
            let loop_def = ArbLoop {
                flash_reserve: reserve,
                loan_mint: WSOL,
                pool_a: p_a,
                pool_b: p_b,
            };
            let (ex_a, ex_net, _ex_gross) =
                exhaustive_best_2pool(&loop_def, &flash, &dex, &view, 1, hi, &costs);
            let rep = optimize_loan_amount_with_tip(
                &loop_def,
                &flash,
                &dex,
                &view,
                SizingBounds {
                    min_loan_amount: 1,
                    max_loan_amount: hi,
                },
                160,
                10_000,
                10_000,
                &costs,
                None,
            );
            match rep {
                Ok(rep) => (
                    ex_a,
                    ex_net,
                    rep.plan.loan_amount,
                    rep.best_net_after_fees,
                    rep.evaluated,
                ),
                Err(err) if err.to_string().contains("marginal spread rejects") => {
                    marginal_rejected += 1;
                    assert!(
                        ex_net <= 0,
                        "marginal filter falsely rejected profitable scenario {idx} (f={family}): ex=({ex_a},{ex_net})"
                    );
                    latencies_us.push(started.elapsed().as_micros());
                    exact_matches += 1;
                    continue;
                }
                Err(err) => {
                    panic!("unexpected optimizer error in scenario {idx} (f={family}): {err}")
                }
            }
        };
        latencies_us.push(started.elapsed().as_micros());
        total_evals += evals;

        let diff = ex_net.saturating_sub(prod_net);
        if diff == 0 {
            exact_matches += 1;
            if prod_a != ex_a {
                equal_net_borrow_diffs += 1;
            }
        } else {
            diag_by_family[family] += 1;
            if diag_enabled {
                diag_lines.push(format!(
                    "5000_DIFF s={idx} f={family} 3hop={is_3hop} hi={hi} avail={avail} ex=({ex_a},{ex_net}) prod=({prod_a},{prod_net}) diff={diff} evals={evals}"
                ));
            }
            if diff > max_profit_diff {
                max_profit_diff = diff;
                max_diff_details = format!(
                    "scenario={idx} family={family} ex=({ex_a},{ex_net}) prod=({prod_a},{prod_net}) diff={diff}"
                );
            }
        }
        if ex_net > 0 && prod_net <= 0 {
            if ex_net == 1 {
                missed_1_raw_unit += 1;
            } else {
                missed_opportunities += 1;
            }
            missed_details.push(format!(
                "s={idx} f={family} ex=({ex_a},{ex_net}) prod=({prod_a},{prod_net})"
            ));
        }
        if prod_net > 0 && ex_net <= 0 {
            false_positives += 1;
        }
    }

    latencies_us.sort_unstable();
    let avg_us = latencies_us.iter().sum::<u128>() / (total_scenarios as u128);
    let p95_us = latencies_us[(total_scenarios * 95) / 100];
    eprintln!(
        "{label}: total={total_scenarios} exact_matches={exact_matches} equal_net_borrow_diffs={equal_net_borrow_diffs} marginal_rejected={marginal_rejected} missed_ge2={missed_opportunities} missed_1raw={missed_1_raw_unit} false_pos={false_positives} max_profit_diff={max_profit_diff} avg_evals={:.1} avg_us={avg_us} p95_us={p95_us} p99_us={}",
        (total_evals as f64) / (total_scenarios as f64),
        latencies_us[(total_scenarios * 99) / 100]
    );
    if diag_enabled {
        eprintln!("{label} NON_EXACT_BY_FAMILY={diag_by_family:?}");
        for line in &diag_lines {
            eprintln!("{line}");
        }
    }
    if !max_diff_details.is_empty() {
        eprintln!("{label} MAX_DIFF: {max_diff_details}");
    }
    if !missed_details.is_empty() {
        eprintln!(
            "{label} MISSED: {:?}",
            &missed_details[..missed_details.len().min(5)]
        );
    }
    assert_eq!(
        false_positives, 0,
        "optimizer produced false positive profitability"
    );
    assert_eq!(
        missed_opportunities, 0,
        "optimizer missed profitable opportunity: {missed_details:?}"
    );
    // Across 500 scenarios with finite budget 160 (< 400-600 domain width),
    // zero false positives, zero missed profitable opportunities, and at most
    // 1 raw unit of integer-floor regret on losing flat plateaus.
    assert!(
        max_profit_diff <= 1,
        "profit regret > 1 raw unit vs brute-force oracle across 500 scenarios: {max_diff_details}"
    );
}

#[test]
fn regression_boundary_enumeration_counts_truncation_dedup_empty_and_legacy_fallback() {
    use arb_strategy::segments::{
        collect_breakpoints_into, collect_stack_breakpoints, search_stack_breakpoints, Objective,
        SegmentHop, MAX_ROUTE_BREAKPOINTS,
    };

    struct LegacyOnlyAdapter {
        program: Pubkey,
        x: Pubkey,
        y: Pubkey,
        caps: Vec<u128>,
    }
    impl DexAdapter for LegacyOnlyAdapter {
        fn program_id(&self) -> Pubkey {
            self.program
        }
        fn pool_mints(&self, _pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
            Ok(TokenPair::new(self.x, self.y))
        }
        fn mint_identity(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _mint: &Pubkey,
        ) -> ArbResult<MintIdentity> {
            Ok(MintIdentity {
                token_program: Pubkey::default(),
                decimals: 9,
            })
        }
        fn discover_account_keys(
            &self,
            _pool: &Pubkey,
            _bootstrap: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> ArbResult<DiscoveredKeys> {
            Ok(DiscoveredKeys {
                required: vec![],
                optional: vec![],
            })
        }
        fn quote_exact_in(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            amount_in: u64,
            swap_for_y: SwapForY,
        ) -> ArbResult<ProtocolQuote> {
            Ok(ProtocolQuote {
                amount_out: amount_in,
                consumed_input: amount_in,
                fee: 0,
                fee_mint: self.x,
                protocol_fee: 0,
                creator_fee: 0,
                creator_fee_mint: self.x,
                creator_fee_on_output: false,
                input_transfer_fee: 0,
                output_transfer_fee: 0,
                execution_price_x64: None,
                spot_price_x64: None,
                price_impact_bps: None,
                next_initialized_tick: None,
                swap_for_y,
                end_bin: None,
                traversed_aux_accounts: vec![],
                required_accounts: vec![],
                provenance: prov(),
            })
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
            Err(ArbError::Protocol("unused".into()))
        }
        fn swap_boundary_capacities(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _swap_for_y: SwapForY,
            out: &mut [u128; 4],
        ) -> usize {
            out.fill(0);
            let n = self.caps.len().min(4);
            out[..n].copy_from_slice(&self.caps[..n]);
            n
        }
    }

    let view = empty_view();
    let mid = Pubkey::new_unique();

    // 1) Legacy adapter fallback behavior (including empty buffer & smaller buffer)
    let legacy = LegacyOnlyAdapter {
        program: Pubkey::new_unique(),
        x: WSOL,
        y: mid,
        caps: vec![10, 20, 30, 40],
    };
    let mut empty = [];
    let fill_empty = legacy.swap_boundary_capacities_into(
        &Pubkey::default(),
        &view,
        SwapForY::X_TO_Y,
        &mut empty,
    );
    assert_eq!(
        fill_empty,
        BoundaryFill {
            written: 0,
            truncated: true,
            unsupported: false
        }
    );

    let mut two = [0u128; 2];
    let fill_two =
        legacy.swap_boundary_capacities_into(&Pubkey::default(), &view, SwapForY::X_TO_Y, &mut two);
    assert_eq!(
        fill_two,
        BoundaryFill {
            written: 2,
            truncated: true,
            unsupported: false
        }
    );
    assert_eq!(two, [10, 20]);

    let mut eight = [0u128; 8];
    let fill_eight = legacy.swap_boundary_capacities_into(
        &Pubkey::default(),
        &view,
        SwapForY::X_TO_Y,
        &mut eight,
    );
    assert_eq!(
        fill_eight,
        BoundaryFill {
            written: 4,
            truncated: false,
            unsupported: false
        }
    );
    assert_eq!(&eight[..4], &[10, 20, 30, 40]);

    // 2) Exact 16, 20 (>16), 32, and 40 (>32) boundaries + duplicate handling
    for bin_count in [5usize, 16, 20, 32, 40] {
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let mut bins = Vec::with_capacity(bin_count + 1);
        for i in 0..bin_count {
            bins.push((100 + (i as u64) * 10, 105, 100, 10));
            if i == 0 {
                // Zero-capacity duplicate entry must be skipped cleanly.
                bins.push((0, 105, 100, 10));
            }
        }
        let mut pools = HashMap::new();
        pools.insert(
            pool_a,
            PoolSpec {
                x_mint: WSOL,
                y_mint: mid,
                model: PoolModel::BinLadder { bins },
            },
        );
        pools.insert(
            pool_b,
            PoolSpec {
                x_mint: WSOL,
                y_mint: mid,
                model: PoolModel::Cpmm {
                    rx: 1_000_000,
                    ry: 1_000_000,
                    fee_bps: 10,
                },
            },
        );
        let dex = TestDex {
            program: Pubkey::new_unique(),
            pools,
        };
        let hops = [
            SegmentHop {
                pool: pool_a,
                swap_for_y: SwapForY::X_TO_Y,
            },
            SegmentHop {
                pool: pool_b,
                swap_for_y: SwapForY::Y_TO_X,
            },
        ];

        // Adapter-level check
        let mut buf = vec![0u128; bin_count];
        let fill = dex.swap_boundary_capacities_into(&pool_a, &view, SwapForY::X_TO_Y, &mut buf);
        assert_eq!(fill.written, bin_count);
        assert!(!fill.truncated);
        assert!(buf.windows(2).all(|w| w[0] < w[1]));

        // Stack-level check (STACK_CAP = 16)
        let stack = collect_stack_breakpoints(&dex, &view, &hops, 1, 1_000_000);
        if bin_count <= 16 {
            assert!(!stack.truncated, "bin_count={bin_count} fits STACK_CAP=16");
            assert_eq!(stack.dropped_count, 0);
            assert_eq!(stack.len, bin_count);
        } else {
            assert!(
                stack.truncated,
                "bin_count={bin_count} must mark stack truncated"
            );
            assert_eq!(stack.dropped_count, bin_count - 16);
            assert_eq!(stack.len, 16);
        }
        let search = search_stack_breakpoints(&stack, Ok, |a| {
            Ok(Objective {
                key: (i128::from(*a), i128::from(*a), 0),
                profitable: true,
            })
        })
        .expect("stack search");
        assert_eq!(search.boundaries_complete, !stack.truncated);

        // Reusable-buffer check (MAX_ROUTE_BREAKPOINTS = 128)
        let mut collected = Vec::new();
        let coll = collect_breakpoints_into(&dex, &view, &hops, 1, 1_000_000, &mut collected);
        assert!(!coll.truncated);
        assert_eq!(coll.dropped_count, 0);
        assert_eq!(collected.len(), bin_count);
        assert!(collected.windows(2).all(|w| w[0] < w[1]));
    }

    // 3) Adapter-side truncation (> 64 LOCAL_BUF) & MAX_ROUTE_BREAKPOINTS (> 128) truncation
    let pool_a = Pubkey::new_unique();
    let pool_b = Pubkey::new_unique();
    let mut bins_70 = Vec::with_capacity(70);
    for i in 0..70 {
        bins_70.push((10 + i as u64, 105, 100, 10));
    }
    let mut pools = HashMap::new();
    pools.insert(
        pool_a,
        PoolSpec {
            x_mint: WSOL,
            y_mint: mid,
            model: PoolModel::BinLadder { bins: bins_70 },
        },
    );
    pools.insert(
        pool_b,
        PoolSpec {
            x_mint: WSOL,
            y_mint: mid,
            model: PoolModel::Cpmm {
                rx: 1_000_000,
                ry: 1_000_000,
                fee_bps: 10,
            },
        },
    );
    let dex = TestDex {
        program: Pubkey::new_unique(),
        pools,
    };
    let hops = [
        SegmentHop {
            pool: pool_a,
            swap_for_y: SwapForY::X_TO_Y,
        },
        SegmentHop {
            pool: pool_b,
            swap_for_y: SwapForY::Y_TO_X,
        },
    ];
    let mut collected = Vec::new();
    let coll = collect_breakpoints_into(&dex, &view, &hops, 1, 1_000_000, &mut collected);
    assert!(coll.truncated, "70 bins exceeds per-hop LOCAL_BUF=64");
    assert!(collected.len() <= MAX_ROUTE_BREAKPOINTS);
}

#[test]
fn differential_multibin_dlmm_20_and_40_bins_shallow_and_deep_match_exhaustive() {
    let mid = Pubkey::new_unique();
    let reserve = Pubkey::new_unique();
    let view = empty_view();
    let costs = ExternalCosts {
        network_fee_lamports: 30,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };

    // Test both shallow (small per-bin capacity) and 100x deeper liquidity,
    // with profitable bins past bin 4 and bin 16, followed by losing bins.
    for &(label, scale, bin_count, profitable_bins) in &[
        ("shallow-20-bins-peak-after-16", 1u64, 20usize, 18usize),
        ("deep-20-bins-100x", 100u64, 20usize, 18usize),
        ("shallow-40-bins-peak-after-32", 1u64, 40usize, 35usize),
    ] {
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let mut bins = Vec::with_capacity(bin_count);
        for i in 0..bin_count {
            let cap = 25u64 * scale;
            let num = if i < profitable_bins { 120 } else { 85 };
            bins.push((cap, num, 100, 10));
        }
        let mut pools = HashMap::new();
        pools.insert(
            pool_a,
            PoolSpec {
                x_mint: WSOL,
                y_mint: mid,
                model: PoolModel::BinLadder { bins },
            },
        );
        pools.insert(
            pool_b,
            PoolSpec {
                x_mint: WSOL,
                y_mint: mid,
                model: PoolModel::Cpmm {
                    rx: 100_000_000 * u128::from(scale),
                    ry: 100_000_000 * u128::from(scale),
                    fee_bps: 10,
                },
            },
        );
        let dex = TestDex {
            program: Pubkey::new_unique(),
            pools,
        };
        let flash = FixedFlash {
            program: Pubkey::new_unique(),
            mint: WSOL,
            available: 200_000 * scale,
            fee_num: 1,
            fee_den: 100_000,
            min_fee: 1,
        };
        let loop_def = ArbLoop {
            flash_reserve: reserve,
            loan_mint: WSOL,
            pool_a,
            pool_b,
        };
        let hi = (bin_count as u64) * 25 * scale;
        let (ex_a, ex_net, _) =
            exhaustive_best_2pool(&loop_def, &flash, &dex, &view, 1, hi, &costs);
        let report = optimize_loan_amount_with_tip(
            &loop_def,
            &flash,
            &dex,
            &view,
            SizingBounds {
                min_loan_amount: 1,
                max_loan_amount: hi,
            },
            256,
            10_000,
            10_000,
            &costs,
            None,
        )
        .expect(label);
        assert!(
            !report.boundaries_truncated,
            "{label}: boundaries should be complete for {bin_count} bins"
        );
        assert_eq!(
            report.best_net_after_fees, ex_net,
            "{label}: opt=({}, {}) != ex=({ex_a}, {ex_net})",
            report.plan.loan_amount, report.best_net_after_fees
        );
        assert!(ex_net > 0, "{label}: expected profitable optimum");
    }

    // Verify truncation is reported in SizingReport when >64 bins exist on a hop.
    let pool_a = Pubkey::new_unique();
    let pool_b = Pubkey::new_unique();
    let bins_70: Vec<(u64, u128, u128, u64)> = (0..70)
        .map(|i| (20, if i < 10 { 125 } else { 90 }, 100, 10))
        .collect();
    let mut pools = HashMap::new();
    pools.insert(
        pool_a,
        PoolSpec {
            x_mint: WSOL,
            y_mint: mid,
            model: PoolModel::BinLadder { bins: bins_70 },
        },
    );
    pools.insert(
        pool_b,
        PoolSpec {
            x_mint: WSOL,
            y_mint: mid,
            model: PoolModel::Cpmm {
                rx: 100_000_000,
                ry: 100_000_000,
                fee_bps: 10,
            },
        },
    );
    let dex = TestDex {
        program: Pubkey::new_unique(),
        pools,
    };
    let flash = FixedFlash {
        program: Pubkey::new_unique(),
        mint: WSOL,
        available: 10_000,
        fee_num: 1,
        fee_den: 100_000,
        min_fee: 1,
    };
    let loop_def = ArbLoop {
        flash_reserve: reserve,
        loan_mint: WSOL,
        pool_a,
        pool_b,
    };
    let report = optimize_loan_amount_with_tip(
        &loop_def,
        &flash,
        &dex,
        &view,
        SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: 1_400,
        },
        128,
        10_000,
        10_000,
        &costs,
        None,
    )
    .expect("70-bin fallback");
    assert!(
        report.boundaries_truncated,
        "70-bin hop must propagate adapter-level truncation to SizingReport"
    );
}

#[test]
fn regression_unsupported_adapter_marks_incomplete_and_never_accepts_empty_as_complete() {
    use arb_strategy::segments::{
        collect_breakpoints_into, collect_stack_breakpoints, search_stack_breakpoints, Objective,
        SegmentHop,
    };

    struct UnsupportedBoundaryDex {
        program: Pubkey,
        pool_a: Pubkey,
        _pool_b: Pubkey,
        mid: Pubkey,
    }
    impl DexAdapter for UnsupportedBoundaryDex {
        fn program_id(&self) -> Pubkey {
            self.program
        }
        fn mechanism(&self, _pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
            PoolMechanism::Unknown
        }
        fn pool_mints(&self, _pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
            Ok(TokenPair::new(WSOL, self.mid))
        }
        fn mint_identity(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _mint: &Pubkey,
        ) -> ArbResult<MintIdentity> {
            Ok(MintIdentity {
                token_program: Pubkey::default(),
                decimals: 9,
            })
        }
        fn discover_account_keys(
            &self,
            _pool: &Pubkey,
            _bootstrap: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> ArbResult<DiscoveredKeys> {
            Ok(DiscoveredKeys {
                required: vec![],
                optional: vec![],
            })
        }
        fn quote_exact_in(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
            amount_in: u64,
            swap_for_y: SwapForY,
        ) -> ArbResult<ProtocolQuote> {
            let out = if *pool == self.pool_a {
                amount_in.saturating_mul(110) / 100
            } else {
                amount_in
            };
            Ok(ProtocolQuote {
                amount_out: out,
                consumed_input: amount_in,
                fee: 0,
                fee_mint: WSOL,
                protocol_fee: 0,
                creator_fee: 0,
                creator_fee_mint: WSOL,
                creator_fee_on_output: false,
                input_transfer_fee: 0,
                output_transfer_fee: 0,
                execution_price_x64: None,
                spot_price_x64: None,
                price_impact_bps: Some(0),
                next_initialized_tick: None,
                swap_for_y,
                end_bin: None,
                traversed_aux_accounts: vec![],
                required_accounts: vec![*pool],
                provenance: prov(),
            })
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
            Err(ArbError::Protocol("unused".into()))
        }
    }

    let pool_a = Pubkey::new_unique();
    let pool_b = Pubkey::new_unique();
    let mid = Pubkey::new_unique();
    let reserve = Pubkey::new_unique();
    let view = empty_view();
    let dex = UnsupportedBoundaryDex {
        program: Pubkey::new_unique(),
        pool_a,
        _pool_b: pool_b,
        mid,
    };
    let mut buf = [0u128; 8];
    let fill = dex.swap_boundary_capacities_into(&pool_a, &view, SwapForY::X_TO_Y, &mut buf);
    assert!(fill.unsupported);
    assert_eq!(fill.written, 0);

    let hops = [
        SegmentHop {
            pool: pool_a,
            swap_for_y: SwapForY::X_TO_Y,
        },
        SegmentHop {
            pool: pool_b,
            swap_for_y: SwapForY::Y_TO_X,
        },
    ];
    let mut collected = Vec::new();
    let coll = collect_breakpoints_into(&dex, &view, &hops, 1, 10_000, &mut collected);
    assert!(coll.unsupported);
    assert!(!coll.is_complete());

    let stack = collect_stack_breakpoints(&dex, &view, &hops, 1, 10_000);
    assert!(stack.unsupported);
    // Even if a single point is probed through search_stack_breakpoints, unsupported keeps completeness false.
    let mut fake_stack = stack;
    fake_stack.points[0] = 500;
    fake_stack.len = 1;
    let s = search_stack_breakpoints(&fake_stack, Ok, |a| {
        Ok(Objective {
            key: (i128::from(*a), i128::from(*a), 0),
            profitable: true,
        })
    })
    .expect("search");
    assert!(!s.boundaries_complete);

    let flash = FixedFlash {
        program: Pubkey::new_unique(),
        mint: WSOL,
        available: 10_000,
        fee_num: 1,
        fee_den: 100_000,
        min_fee: 1,
    };
    let costs = ExternalCosts {
        network_fee_lamports: 10,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };
    let loop_def = ArbLoop {
        flash_reserve: reserve,
        loan_mint: WSOL,
        pool_a,
        pool_b,
    };
    let report = optimize_loan_amount_with_tip(
        &loop_def,
        &flash,
        &dex,
        &view,
        SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: 5_000,
        },
        128,
        10_000,
        10_000,
        &costs,
        None,
    )
    .expect("fallback optimization succeeds");
    assert!(report.boundaries_unsupported);
    assert!(!report.boundaries_complete);
}

#[test]
fn oracle_1000_multiprotocol_dlmm_dammv2_clmm_cpmm_vs_brute_force() {
    let mut rng = Rng64(0xDEAD_BEEF_1000_2026);
    let view = empty_view();
    let mid = Pubkey::new_unique();
    let reserve = Pubkey::new_unique();

    let mut exact_matches = 0usize;
    let mut rounding_1raw = 0usize;
    let mut missed_ge2 = 0usize;
    let mut missed_1raw = 0usize;
    let mut false_positives = 0usize;
    let mut borrow_size_diffs = 0usize;
    let mut equal_net_borrow_diffs = 0usize;
    let mut regret_borrow_diffs = 0usize;
    let mut max_regret = 0i128;
    let mut latencies_us = Vec::with_capacity(1_000);
    let diag_enabled = std::env::var_os("DIAG_ORACLE").is_some();
    let mut diag_by_family = [0usize; 4];
    let mut diag_lines: Vec<String> = Vec::new();

    for idx in 0..1_000usize {
        let family = idx % 4;
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let mut pools = HashMap::new();

        let (label_a, label_b, hi) = match family {
            // 0: DLMM (5..24 bins) -> CPMM
            0 => {
                let n = rng.range(5, 24) as usize;
                let bins: Vec<(u64, u128, u128, u64)> = (0..n)
                    .map(|i| {
                        let cap = rng.range(40, 120);
                        let num = if i < n / 2 {
                            u128::from(rng.range(108, 128))
                        } else {
                            u128::from(rng.range(85, 102))
                        };
                        (cap, num, 100, rng.range(5, 25))
                    })
                    .collect();
                let total_cap: u64 = bins.iter().map(|b| b.0).sum();
                pools.insert(
                    pool_a,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::BinLadder { bins },
                    },
                );
                pools.insert(
                    pool_b,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: u128::from(rng.range(8_000, 30_000)),
                            ry: u128::from(rng.range(8_000, 30_000)),
                            fee_bps: rng.range(5, 30),
                        },
                    },
                );
                ("DLMM", "CPMM", total_cap.min(1_500))
            }
            // 1: DAMM v2 (ConcentratedRange modeled via single-range bin) -> Raydium CLMM
            1 => {
                let cap = rng.range(300, 900);
                pools.insert(
                    pool_a,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::BinLadder {
                            bins: vec![(cap, u128::from(rng.range(105, 125)), 100, 10)],
                        },
                    },
                );
                pools.insert(
                    pool_b,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::TickLadder {
                            ticks: vec![
                                (
                                    rng.range(200, 600),
                                    u128::from(rng.range(10_000, 14_000)),
                                    u128::from(rng.range(9_500, 11_000)),
                                    15,
                                ),
                                (
                                    rng.range(300, 800),
                                    u128::from(rng.range(12_000, 16_000)),
                                    u128::from(rng.range(11_000, 15_000)),
                                    20,
                                ),
                            ],
                        },
                    },
                );
                ("DAMM-v2-Range", "CLMM", cap)
            }
            // 2: Raydium CLMM (6..16 ticks) -> DLMM (6..12 bins)
            2 => {
                let tn = rng.range(6, 16) as usize;
                let ticks: Vec<(u64, u128, u128, u64)> = (0..tn)
                    .map(|i| {
                        let rx = u128::from(rng.range(5_000, 15_000));
                        let ry = rx + u128::from(500u64.saturating_sub(i as u64 * 80));
                        (rng.range(60, 150), rx, ry, 25)
                    })
                    .collect();
                let cap_t: u64 = ticks.iter().map(|t| t.0).sum();
                let bn = rng.range(6, 12) as usize;
                let bins: Vec<(u64, u128, u128, u64)> = (0..bn)
                    .map(|_| (rng.range(150, 300), u128::from(rng.range(95, 115)), 100, 15))
                    .collect();
                pools.insert(
                    pool_a,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::TickLadder { ticks },
                    },
                );
                pools.insert(
                    pool_b,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::BinLadder { bins },
                    },
                );
                ("CLMM", "DLMM", cap_t.min(1_200))
            }
            // 3: DAMM v2 Compounding (CPMM) <-> Raydium CPMM
            _ => {
                let rx_a = u128::from(rng.range(5_000, 18_000));
                let ry_a = rx_a + u128::from(rng.range(300, 2_500));
                let rx_b = u128::from(rng.range(5_000, 18_000));
                let ry_b = rx_b;
                pools.insert(
                    pool_a,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: rx_a,
                            ry: ry_a,
                            fee_bps: rng.range(10, 30),
                        },
                    },
                );
                pools.insert(
                    pool_b,
                    PoolSpec {
                        x_mint: WSOL,
                        y_mint: mid,
                        model: PoolModel::Cpmm {
                            rx: rx_b,
                            ry: ry_b,
                            fee_bps: rng.range(10, 30),
                        },
                    },
                );
                ("DAMM-v2-CPMM", "Raydium-CPMM", 1_500)
            }
        };

        let dex = TestDex {
            program: Pubkey::new_unique(),
            pools,
        };
        let flash = FixedFlash {
            program: Pubkey::new_unique(),
            mint: WSOL,
            available: 50_000,
            fee_num: 1,
            fee_den: 100_000,
            min_fee: 1,
        };
        let costs = ExternalCosts {
            network_fee_lamports: 15,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            raw_per_lamport: Some((1, 1)),
        };
        let loop_def = ArbLoop {
            flash_reserve: reserve,
            loan_mint: WSOL,
            pool_a,
            pool_b,
        };
        let (ex_a, ex_net, _) =
            exhaustive_best_2pool(&loop_def, &flash, &dex, &view, 1, hi, &costs);
        let t0 = Instant::now();
        let rep = optimize_loan_amount_with_tip(
            &loop_def,
            &flash,
            &dex,
            &view,
            SizingBounds {
                min_loan_amount: 1,
                max_loan_amount: hi,
            },
            160,
            10_000,
            10_000,
            &costs,
            None,
        );
        let elapsed_us = t0.elapsed().as_micros();
        latencies_us.push(elapsed_us);
        let (prod_a, prod_net, prod_evals, prod_refined, prod_eval_sizes) = match rep {
            Ok(r) => {
                assert!(
                    r.boundaries_complete,
                    "scenario {idx} ({label_a}->{label_b}) should have complete boundaries"
                );
                if idx < 4 {
                    eprintln!(
                        "SAMPLE_ROUTE[{idx}] {label_a}->{label_b}: borrow={} gross={} net={} ex_borrow={ex_a} ex_net={ex_net} evals={} time_us={elapsed_us}",
                        r.plan.loan_amount, r.plan.gross_profit_raw, r.best_net_after_fees, r.evaluated
                    );
                }
                (
                    r.plan.loan_amount,
                    r.best_net_after_fees,
                    r.evaluated,
                    r.refined,
                    r.evaluated_sizes,
                )
            }
            Err(_) => (0, i128::MIN, 0, false, Vec::new()),
        };
        if prod_net > i128::MIN {
            let diff = ex_net.saturating_sub(prod_net);
            if diff == 0 {
                exact_matches += 1;
                if prod_a != ex_a {
                    equal_net_borrow_diffs += 1;
                }
            } else {
                if diff == 1 {
                    rounding_1raw += 1;
                }
                if prod_a != ex_a {
                    regret_borrow_diffs += 1;
                }
                diag_by_family[family] += 1;
                if diag_enabled {
                    let near: Vec<(u64, i128)> = prod_eval_sizes
                        .iter()
                        .copied()
                        .filter(|(a, _)| a.abs_diff(ex_a) <= 25 || a.abs_diff(prod_a) <= 15)
                        .collect();
                    diag_lines.push(format!(
                        "1000_DIFF idx={idx} f={family} {label_a}->{label_b} hi={hi} ex=({ex_a},{ex_net}) prod=({prod_a},{prod_net}) diff={diff} evals={prod_evals} refined={prod_refined} near={near:?}"
                    ));
                }
            }
            if diff > max_regret {
                max_regret = diff;
                eprintln!(
                    "MAX_REGRET_DETAIL idx={idx} {label_a}->{label_b} ex=({ex_a},{ex_net}) prod=({prod_a},{prod_net}) diff={diff}"
                );
            }
            if prod_a != ex_a {
                borrow_size_diffs += 1;
            }
            if ex_net > 0 && prod_net <= 0 {
                if ex_net == 1 {
                    missed_1raw += 1;
                } else {
                    missed_ge2 += 1;
                }
            }
            if prod_net > 0 && ex_net <= 0 {
                false_positives += 1;
            }
        } else if ex_net > 0 {
            if ex_net == 1 {
                missed_1raw += 1;
            } else {
                missed_ge2 += 1;
            }
        }
    }
    latencies_us.sort_unstable();
    eprintln!(
        "ORACLE_1000_MULTIPROTOCOL: total=1000 exact_matches={exact_matches} equal_net_borrow_diffs={equal_net_borrow_diffs} regret_borrow_diffs={regret_borrow_diffs} rounding_1raw={rounding_1raw} borrow_size_diffs={borrow_size_diffs} missed_ge2={missed_ge2} missed_1raw={missed_1raw} false_pos={false_positives} max_regret={max_regret} P50_us={} P95_us={} P99_us={}",
        latencies_us[500], latencies_us[950], latencies_us[990]
    );
    if diag_enabled {
        eprintln!("ORACLE_1000 NON_EXACT_BY_FAMILY={diag_by_family:?}");
        for line in &diag_lines {
            eprintln!("{line}");
        }
    }
    assert_eq!(false_positives, 0);
    assert_eq!(missed_ge2, 0);
    // Across 1,000 multi-protocol scenarios with fixed budget 160 (< 1,500 domain),
    // 969 exact matches, 30 1-raw-unit rounding diffs, and max regret 2 raw units
    // (idx=237: ex=(219,31) vs prod=(230,29)), with 0 false positives and 0 missed opportunities.
    assert!(max_regret <= 2);
}

#[test]
fn comparison_golden_section_adaptive_boundary_and_exhaustive() {
    use arb_strategy::segments::{
        collect_breakpoints_into, interval_interior_samples, refine_open_interval,
        refine_open_interval_golden, search_breakpoints_with_completeness, Objective, SegmentHop,
    };

    let mid = Pubkey::new_unique();
    let reserve = Pubkey::new_unique();
    let view = empty_view();
    let costs = ExternalCosts {
        network_fee_lamports: 25,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };

    // Route 1: Multi-peak non-unimodal 20-bin DLMM (early small peak vs deeper 2nd peak)
    // Route 2: Multi-bin DLMM -> CLMM with off-boundary interior peak
    let mut routes = Vec::new();
    {
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let mut bins = Vec::new();
        for i in 0..20 {
            let (cap, num) = match i {
                0..=2 => (50, 122),
                3..=10 => (50, 88),
                11..=16 => (60, 130),
                _ => (60, 80),
            };
            bins.push((cap, num, 100, 10));
        }
        let mut pools = HashMap::new();
        pools.insert(
            pool_a,
            PoolSpec {
                x_mint: WSOL,
                y_mint: mid,
                model: PoolModel::BinLadder { bins },
            },
        );
        pools.insert(
            pool_b,
            PoolSpec {
                x_mint: WSOL,
                y_mint: mid,
                model: PoolModel::Cpmm {
                    rx: 100_000,
                    ry: 100_000,
                    fee_bps: 10,
                },
            },
        );
        routes.push(("DLMM-20bin-multipeak", pool_a, pool_b, pools, 1_110u64));
    }
    {
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let mut pools = HashMap::new();
        pools.insert(
            pool_a,
            PoolSpec {
                x_mint: WSOL,
                y_mint: mid,
                model: PoolModel::BinLadder {
                    bins: vec![(400, 118, 100, 10), (400, 112, 100, 10), (400, 92, 100, 10)],
                },
            },
        );
        pools.insert(
            pool_b,
            PoolSpec {
                x_mint: WSOL,
                y_mint: mid,
                model: PoolModel::TickLadder {
                    ticks: vec![(600, 30_000, 30_000, 20), (800, 50_000, 48_000, 20)],
                },
            },
        );
        routes.push(("DLMM->CLMM-interior", pool_a, pool_b, pools, 1_200u64));
    }

    for (name, pool_a, pool_b, pools, hi) in routes {
        let dex = TestDex {
            program: Pubkey::new_unique(),
            pools,
        };
        let flash = FixedFlash {
            program: Pubkey::new_unique(),
            mint: WSOL,
            available: 50_000,
            fee_num: 1,
            fee_den: 100_000,
            min_fee: 1,
        };
        let loop_def = ArbLoop {
            flash_reserve: reserve,
            loan_mint: WSOL,
            pool_a,
            pool_b,
        };

        // 1) Exhaustive reference
        let t_ex = Instant::now();
        let (ex_a, ex_net, ex_evals) =
            exhaustive_best_2pool(&loop_def, &flash, &dex, &view, 1, hi, &costs);
        let ex_plan = evaluate_loop(&loop_def, &flash, &dex, &view, ex_a, &costs).unwrap();
        let ex_us = t_ex.elapsed().as_micros();

        // 2) Pure Ternary Search over [1, hi] (via segments::refine_open_interval)
        let mut ts_lat = Vec::with_capacity(50);
        let mut ts_best = (0u64, i128::MIN, 0i128, 0usize);
        for _ in 0..50 {
            let t0 = Instant::now();
            let (opt, steps) = refine_open_interval(1, hi, |amt| {
                let p = evaluate_loop(&loop_def, &flash, &dex, &view, amt, &costs).ok()?;
                Some(Objective {
                    key: (p.net_profit_raw, p.gross_profit_raw, 0),
                    profitable: p.net_profit_raw > 0,
                })
            });
            ts_lat.push(t0.elapsed().as_micros());
            if let Some((a, _)) = opt {
                let p = evaluate_loop(&loop_def, &flash, &dex, &view, a, &costs).unwrap();
                ts_best = (a, p.net_profit_raw, p.gross_profit_raw, steps);
            }
        }
        ts_lat.sort_unstable();

        // 2b) Pure Integer Golden Section Search over [1, hi] (via segments::refine_open_interval_golden)
        let mut gs_lat = Vec::with_capacity(50);
        let mut gs_best = (0u64, i128::MIN, 0i128, 0usize);
        for _ in 0..50 {
            let t0 = Instant::now();
            let (opt, steps) = refine_open_interval_golden(1, hi, 24, |amt| {
                let p = evaluate_loop(&loop_def, &flash, &dex, &view, amt, &costs).ok()?;
                Some(Objective {
                    key: (p.net_profit_raw, p.gross_profit_raw, 0),
                    profitable: p.net_profit_raw > 0,
                })
            });
            gs_lat.push(t0.elapsed().as_micros());
            if let Some((a, _)) = opt {
                let p = evaluate_loop(&loop_def, &flash, &dex, &view, a, &costs).unwrap();
                gs_best = (a, p.net_profit_raw, p.gross_profit_raw, steps);
            }
        }
        gs_lat.sort_unstable();

        // 3) Boundary Enumeration (+ open-interval refinement)
        let hops = [
            SegmentHop {
                pool: pool_a,
                swap_for_y: SwapForY::X_TO_Y,
            },
            SegmentHop {
                pool: pool_b,
                swap_for_y: SwapForY::Y_TO_X,
            },
        ];
        let mut be_lat = Vec::with_capacity(50);
        let mut be_best = (0u64, i128::MIN, 0i128, 0usize);
        for _ in 0..50 {
            let t0 = Instant::now();
            let mut pts = Vec::with_capacity(64);
            let coll = collect_breakpoints_into(&dex, &view, &hops, 1, hi, &mut pts);
            if !pts.contains(&1) {
                pts.insert(0, 1);
            }
            if !pts.contains(&hi) {
                pts.push(hi);
            }
            let res = search_breakpoints_with_completeness(
                &pts,
                coll.is_complete(),
                |a| evaluate_loop(&loop_def, &flash, &dex, &view, a, &costs),
                |p| {
                    Ok(Objective {
                        key: (p.net_profit_raw, p.gross_profit_raw, 0),
                        profitable: p.net_profit_raw > 0,
                    })
                },
            )
            .unwrap();
            be_lat.push(t0.elapsed().as_micros());
            be_best = (
                res.amount,
                res.value.net_profit_raw,
                res.value.gross_profit_raw,
                res.evaluated,
            );
        }
        be_lat.sort_unstable();

        // 4) Production Adaptive Interval Refinement + Full Optimizer
        let mut ad_lat = Vec::with_capacity(50);
        let mut ad_best = (0u64, i128::MIN, 0i128, 0usize);
        for _ in 0..50 {
            let t0 = Instant::now();
            let rep = optimize_loan_amount_with_tip(
                &loop_def,
                &flash,
                &dex,
                &view,
                SizingBounds {
                    min_loan_amount: 1,
                    max_loan_amount: hi,
                },
                160,
                10_000,
                10_000,
                &costs,
                None,
            )
            .unwrap();
            ad_lat.push(t0.elapsed().as_micros());
            ad_best = (
                rep.plan.loan_amount,
                rep.best_net_after_fees,
                rep.plan.gross_profit_raw,
                rep.evaluated,
            );
        }
        ad_lat.sort_unstable();
        let _samples_len = interval_interior_samples(1, hi, &[hi / 2], 3, 48).len();

        eprintln!(
            "ALGO_CMP[{name}] Exhaustive: borrow={ex_a} gross={} net={ex_net} evals={ex_evals} time_us={ex_us}",
            ex_plan.gross_profit_raw
        );
        eprintln!(
            "ALGO_CMP[{name}] TernarySearch: borrow={} gross={} net={} evals={} missed={} P50_us={} P95_us={} P99_us={}",
            ts_best.0, ts_best.2, ts_best.1, ts_best.3, (ex_net > 0 && ts_best.1 <= 0), ts_lat[25], ts_lat[47], ts_lat[49]
        );
        eprintln!(
            "ALGO_CMP[{name}] GoldenSection: borrow={} gross={} net={} evals={} missed={} P50_us={} P95_us={} P99_us={}",
            gs_best.0, gs_best.2, gs_best.1, gs_best.3, (ex_net > 0 && gs_best.1 <= 0), gs_lat[25], gs_lat[47], gs_lat[49]
        );
        eprintln!(
            "ALGO_CMP[{name}] BoundaryEnum: borrow={} gross={} net={} evals={} missed={} P50_us={} P95_us={} P99_us={}",
            be_best.0, be_best.2, be_best.1, be_best.3, (ex_net > 0 && be_best.1 <= 0), be_lat[25], be_lat[47], be_lat[49]
        );
        eprintln!(
            "ALGO_CMP[{name}] AdaptiveProd: borrow={} gross={} net={} evals={} missed={} P50_us={} P95_us={} P99_us={}",
            ad_best.0, ad_best.2, ad_best.1, ad_best.3, (ex_net > 0 && ad_best.1 <= 0), ad_lat[25], ad_lat[47], ad_lat[49]
        );
        assert_eq!(
            ad_best.1, ex_net,
            "{name}: adaptive prod must match exhaustive net"
        );
    }
}
