//! Differential, property, regression, and benchmark tests for the
//! SOLANA-HFT optimal borrow sizing engine (`optimizer.rs`, `graph.rs`,
//! `analytical.rs`).

use arb_errors::{ArbError, ArbResult};
use arb_protocol_interface::{
    AnalyticCurveProfile, AnalyticCurveSegment, DexAdapter, DiscoveredKeys, FlashLoanSource,
    FlashLoanTerms, MintIdentity, PoolDepth, PoolMechanism, ProtocolQuote,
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
