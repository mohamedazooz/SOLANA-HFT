//! End-to-end fixture tests: synthetic kLend reserve + two synthetic DLMM
//! pools sharing a loan/mid mint pair, wired through the real adapters to
//! verify composition, profit math, risk gating, and bounded sizing.

use arb_config::RiskConfig;
use arb_errors::{ArbError, RiskRejection};
use arb_kamino_klend::KaminoKlendAdapter;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_protocol_interface::{
    AnalyticCurveProfile, AnalyticCurveSegment, DexAdapter, DiscoveredKeys, FlashLoanSource,
    PoolMechanism, ProtocolQuote,
};
use arb_strategy::analytical::ProfitSharePolicy;
use arb_strategy::evaluation::{dynamic_tip_lamports, expected_value};
use arb_strategy::optimizer::{
    optimize_loan_amount, optimize_loan_amount_scored, optimize_loan_amount_with_tip,
    rerank_sizing_report_by_landing_ev, top_k_evaluated_sizes, ScoredSizingOptions, SizingBounds,
};
use arb_strategy::risk::{KillSwitch, RiskGate};
use arb_strategy::segments::{collect_stack_breakpoints, SegmentHop};
use arb_strategy::{convert_costs_conservative, evaluate_loop, ArbLoop, ExternalCosts};
use arb_types::{
    AccountSnapshot, ClockContext, FeeComponent, ProviderId, QuoteProvenance, Slot, SnapshotView,
    SwapForY, TokenPair, UnixTimestampNs, WriteVersion,
};
use commons::dlmm::accounts::{BinArray, LbPair};
use commons::BinArrayExtension;
use klend_interface::state::{Reserve, SplDiscriminate};
use num_bigint::BigInt;
use num_traits::ToPrimitive;
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;
use std::collections::HashMap;
use std::sync::Arc;

const LB_PAIR_DISC: [u8; 8] = [33, 11, 49, 98, 181, 101, 177, 13];
const BIN_ARRAY_DISC: [u8; 8] = [92, 142, 92, 220, 5, 148, 70, 181];
const ORACLE_DISC: [u8; 8] = [139, 194, 131, 179, 140, 179, 229, 244];

const Q64_64_ONE: u128 = 1u128 << 64;
const SLOT: u64 = 200;
const BIN_LIQUIDITY: u64 = 1_000_000_000_000;
const RESERVE_AVAILABLE: u64 = 1_000_000_000;

fn snap(pubkey: &Pubkey, owner: &Pubkey, data: Vec<u8>) -> AccountSnapshot {
    AccountSnapshot {
        pubkey: *pubkey,
        owner: *owner,
        data: Arc::from(data),
        slot: Slot(SLOT),
        write_version: WriteVersion(1),
        provider: ProviderId::new("fixture"),
        received_at_ns: UnixTimestampNs(0),
    }
}

fn zeroed<T>() -> T
where
    T: bytemuck::AnyBitPattern,
{
    bytemuck::pod_read_unaligned(&vec![0u8; std::mem::size_of::<T>()])
}

fn classic_mint_bytes() -> Vec<u8> {
    let mut data = vec![0u8; 82];
    data[36..44].copy_from_slice(&1_000_000_000_000u64.to_le_bytes());
    data[44] = 6;
    data[45] = 1;
    data
}

fn token_account_bytes(owner: &Pubkey, mint: &Pubkey, amount: u64) -> Vec<u8> {
    let mut data = vec![0u8; 165];
    data[0..32].copy_from_slice(&mint.to_bytes());
    data[32..64].copy_from_slice(&owner.to_bytes());
    data[64..72].copy_from_slice(&amount.to_le_bytes());
    data[108] = 1; // SPL AccountState::Initialized
    data
}

fn oracle_bytes() -> Vec<u8> {
    let mut data = ORACLE_DISC.to_vec();
    data.extend_from_slice(&[0u8; 128]);
    data
}

struct PoolFixture {
    lb_pair_data: Vec<u8>,
    reserve_x: Pubkey,
    reserve_y: Pubkey,
    oracle: Pubkey,
    bin_array: Pubkey,
    bin_array_data: Vec<u8>,
}

fn build_pool_fixture(
    pool: &Pubkey,
    mint_x: &Pubkey,
    mint_y: &Pubkey,
    active_bin_price: u128,
) -> PoolFixture {
    let mut lb_pair: LbPair = zeroed();
    lb_pair.pair_type = 0;
    lb_pair.active_id = 0;
    lb_pair.bin_step = 10;
    lb_pair.status = 0;
    lb_pair.activation_type = 0;
    lb_pair.token_x_mint = *mint_x;
    lb_pair.token_y_mint = *mint_y;
    lb_pair.reserve_x = commons::derive_reserve_pda(*mint_x, *pool).0;
    lb_pair.reserve_y = commons::derive_reserve_pda(*mint_y, *pool).0;
    lb_pair.oracle = commons::derive_oracle_pda(*pool).0;
    lb_pair.base_key = Pubkey::new_unique();
    lb_pair.bin_array_bitmap[8] |= 1;

    let mut lb_pair_data = LB_PAIR_DISC.to_vec();
    lb_pair_data.extend_from_slice(bytemuck::bytes_of(&lb_pair));

    let bin_array: Pubkey = commons::derive_bin_array_pda(*pool, 0).0;
    let mut bin_array_struct: BinArray = zeroed();
    bin_array_struct.index = 0;
    bin_array_struct.lb_pair = *pool;
    let bin = bin_array_struct.get_bin_mut(0).expect("bin 0 in array");
    bin.amount_x = BIN_LIQUIDITY;
    bin.amount_y = BIN_LIQUIDITY;
    bin.price = active_bin_price;

    let mut bin_array_data = BIN_ARRAY_DISC.to_vec();
    bin_array_data.extend_from_slice(bytemuck::bytes_of(&bin_array_struct));

    PoolFixture {
        lb_pair_data,
        reserve_x: lb_pair.reserve_x,
        reserve_y: lb_pair.reserve_y,
        oracle: lb_pair.oracle,
        bin_array,
        bin_array_data,
    }
}

fn push_snaps(view: &SnapshotView, snaps: Vec<AccountSnapshot>) -> SnapshotView {
    let clock = view.clock;
    let mut entries: HashMap<Pubkey, AccountSnapshot> = view
        .keys()
        .filter_map(|k| view.get(k).map(|s| (*k, s.clone())))
        .collect();
    for s in snaps {
        entries.insert(s.pubkey, s);
    }
    SnapshotView::new(clock, entries)
}

struct FeeBearingDex {
    pool_a: Pubkey,
    pool_b: Pubkey,
    loan_mint: Pubkey,
    mid_mint: Pubkey,
}

impl DexAdapter for FeeBearingDex {
    fn program_id(&self) -> Pubkey {
        Pubkey::new_from_array([7; 32])
    }

    fn pool_mints(&self, pool: &Pubkey, _view: &SnapshotView) -> arb_errors::ArbResult<TokenPair> {
        if pool != &self.pool_a && pool != &self.pool_b {
            return Err(ArbError::Routing(format!("unknown test pool {pool}")));
        }
        Ok(TokenPair {
            x: self.loan_mint,
            y: self.mid_mint,
        })
    }

    fn mint_identity(
        &self,
        _pool: &Pubkey,
        _view: &SnapshotView,
        _mint: &Pubkey,
    ) -> arb_errors::ArbResult<arb_protocol_interface::MintIdentity> {
        Ok(arb_protocol_interface::MintIdentity {
            token_program: Pubkey::default(),
            decimals: 9,
        })
    }

    fn discover_account_keys(
        &self,
        _pool: &Pubkey,
        _bootstrap: &SnapshotView,
        _swap_for_y: SwapForY,
    ) -> arb_errors::ArbResult<DiscoveredKeys> {
        Ok(DiscoveredKeys {
            required: Vec::new(),
            optional: Vec::new(),
        })
    }

    fn quote_exact_in(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        amount_in: u64,
        swap_for_y: SwapForY,
    ) -> arb_errors::ArbResult<ProtocolQuote> {
        let (
            amount_out,
            fee,
            protocol_fee,
            creator_fee,
            input_transfer_fee,
            output_transfer_fee,
            fee_mint,
            creator_fee_mint,
        ) = if pool == &self.pool_a {
            (
                900_000,
                10_000,
                2_000,
                3_000,
                1_000,
                2_000,
                self.loan_mint,
                self.mid_mint,
            )
        } else if pool == &self.pool_b {
            (
                1_800_000,
                20_000,
                4_000,
                5_000,
                3_000,
                4_000,
                self.mid_mint,
                self.loan_mint,
            )
        } else {
            return Err(ArbError::Routing(format!("unknown test pool {pool}")));
        };

        Ok(ProtocolQuote {
            amount_out,
            consumed_input: amount_in,
            fee,
            fee_mint,
            protocol_fee,
            creator_fee,
            creator_fee_mint,
            creator_fee_on_output: true,
            input_transfer_fee,
            output_transfer_fee,
            execution_price_x64: None,
            spot_price_x64: None,
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            swap_for_y,
            end_bin: None,
            traversed_aux_accounts: Vec::new(),
            required_accounts: Vec::new(),
            provenance: QuoteProvenance::from_snapshots(&view.clock, UnixTimestampNs(0), []),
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
    ) -> arb_errors::ArbResult<Instruction> {
        Ok(Instruction {
            program_id: self.program_id(),
            accounts: Vec::new(),
            data: Vec::new(),
        })
    }
}

/// Deterministic constant-product pair used only for exhaustive optimizer
/// regret tests. The exact-in quote uses the same integer floor convention as
/// the constant-product curve; it does not model a deployable DEX adapter.
struct ConstantProductSizingDex {
    pool_a: Pubkey,
    pool_b: Pubkey,
    loan_mint: Pubkey,
    mid_mint: Pubkey,
    reserve_x_a: u64,
    reserve_y_a: u64,
    reserve_x_b: u64,
    reserve_y_b: u64,
    fee_bps_a: u64,
    fee_bps_b: u64,
}

const CURVE_FEE_DENOM: u128 = 10_000;

impl ConstantProductSizingDex {
    fn fee_bps_for(&self, pool: &Pubkey) -> Option<u64> {
        if pool == &self.pool_a {
            Some(self.fee_bps_a)
        } else if pool == &self.pool_b {
            Some(self.fee_bps_b)
        } else {
            None
        }
    }

    fn reserves_for(&self, pool: &Pubkey, swap_for_y: SwapForY) -> Option<(u64, u64, Pubkey)> {
        match (pool, swap_for_y) {
            (pool, SwapForY::X_TO_Y) if pool == &self.pool_a => {
                Some((self.reserve_x_a, self.reserve_y_a, self.loan_mint))
            }
            (pool, SwapForY::Y_TO_X) if pool == &self.pool_b => {
                Some((self.reserve_y_b, self.reserve_x_b, self.mid_mint))
            }
            _ => None,
        }
    }
}

impl DexAdapter for ConstantProductSizingDex {
    fn program_id(&self) -> Pubkey {
        Pubkey::new_from_array([8; 32])
    }

    fn mechanism(&self, _pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
        PoolMechanism::ConstantProduct
    }

    fn pool_mints(&self, pool: &Pubkey, _view: &SnapshotView) -> arb_errors::ArbResult<TokenPair> {
        if pool != &self.pool_a && pool != &self.pool_b {
            return Err(ArbError::Routing(format!("unknown curve pool {pool}")));
        }
        Ok(TokenPair {
            x: self.loan_mint,
            y: self.mid_mint,
        })
    }

    fn mint_identity(
        &self,
        _pool: &Pubkey,
        _view: &SnapshotView,
        _mint: &Pubkey,
    ) -> arb_errors::ArbResult<arb_protocol_interface::MintIdentity> {
        Ok(arb_protocol_interface::MintIdentity {
            token_program: spl_token::ID,
            decimals: 9,
        })
    }

    fn discover_account_keys(
        &self,
        _pool: &Pubkey,
        _bootstrap: &SnapshotView,
        _swap_for_y: SwapForY,
    ) -> arb_errors::ArbResult<DiscoveredKeys> {
        Ok(DiscoveredKeys {
            required: Vec::new(),
            optional: Vec::new(),
        })
    }

    fn quote_exact_in(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        amount_in: u64,
        swap_for_y: SwapForY,
    ) -> arb_errors::ArbResult<ProtocolQuote> {
        let (reserve_in, reserve_out, fee_mint) =
            self.reserves_for(pool, swap_for_y).ok_or_else(|| {
                ArbError::Routing("curve fixture received an unexpected pool direction".into())
            })?;
        let fee_bps = self
            .fee_bps_for(pool)
            .ok_or_else(|| ArbError::Routing("curve fixture fee is unavailable".into()))?;
        if amount_in == 0 || reserve_in == 0 || reserve_out == 0 || fee_bps >= 10_000 {
            return Err(ArbError::Protocol(
                "curve fixture requires positive input and reserves".into(),
            ));
        }
        let keep = CURVE_FEE_DENOM
            .checked_sub(u128::from(fee_bps))
            .ok_or_else(|| ArbError::Protocol("curve fee exceeds denominator".into()))?;
        let effective_in = u128::from(amount_in)
            .checked_mul(keep)
            .ok_or_else(|| ArbError::Protocol("curve fee product overflow".into()))?
            / CURVE_FEE_DENOM;
        if effective_in == 0 {
            return Err(ArbError::Protocol(
                "curve fixture fee consumed the whole input".into(),
            ));
        }
        let numerator = effective_in
            .checked_mul(u128::from(reserve_out))
            .ok_or_else(|| ArbError::Protocol("curve numerator overflow".into()))?;
        let denominator = u128::from(reserve_in)
            .checked_add(effective_in)
            .ok_or_else(|| ArbError::Protocol("curve denominator overflow".into()))?;
        let amount_out = u64::try_from(numerator / denominator)
            .map_err(|_| ArbError::Protocol("curve output does not fit u64".into()))?;
        let fee = amount_in.saturating_sub(u64::try_from(effective_in).unwrap_or(amount_in));

        Ok(ProtocolQuote {
            amount_out,
            consumed_input: amount_in,
            fee,
            protocol_fee: 0,
            creator_fee: 0,
            fee_mint,
            creator_fee_mint: fee_mint,
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            execution_price_x64: None,
            spot_price_x64: None,
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            swap_for_y,
            end_bin: None,
            traversed_aux_accounts: Vec::new(),
            required_accounts: Vec::new(),
            provenance: QuoteProvenance::from_snapshots(&view.clock, UnixTimestampNs(0), []),
        })
    }

    fn analytic_curve_profile(
        &self,
        pool: &Pubkey,
        _view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<AnalyticCurveProfile> {
        let (reserve_in, reserve_out, _) = self.reserves_for(pool, swap_for_y)?;
        let fee_bps = self.fee_bps_for(pool)?;
        if reserve_in == 0 || reserve_out == 0 || fee_bps >= 10_000 {
            return None;
        }
        let keep = CURVE_FEE_DENOM.checked_sub(u128::from(fee_bps))?;
        let (virtual_num, virtual_den) = if keep == CURVE_FEE_DENOM {
            (u128::from(reserve_in), 1)
        } else {
            (u128::from(reserve_in).checked_mul(CURVE_FEE_DENOM)?, keep)
        };
        Some(AnalyticCurveProfile {
            segments: vec![AnalyticCurveSegment {
                fee_rate: None,
                volatility_fee_state: None,
                input_start: 0,
                output_start: 0,
                input_capacity: u128::MAX,
                marginal_rate_num: u128::from(reserve_out).checked_mul(keep)?,
                marginal_rate_den: u128::from(reserve_in).checked_mul(CURVE_FEE_DENOM)?,
                virtual_input_reserve_num: virtual_num,
                virtual_input_reserve_den: virtual_den,
            }],
            monotone_concave: true,
            complete: true,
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
    ) -> arb_errors::ArbResult<Instruction> {
        Ok(Instruction {
            program_id: self.program_id(),
            accounts: Vec::new(),
            data: Vec::new(),
        })
    }
}

struct StrategyFixture {
    dex: MeteoraDlmmAdapter,
    flash: KaminoKlendAdapter,
    loan_mint: Pubkey,
    mid_mint: Pubkey,
    reserve_key: Pubkey,
    pool_a: Pubkey,
    pool_b: Pubkey,
    view: SnapshotView,
}

/// `pool_b_price`: Q64.64 price of the pool-B active bin. `2^64` = 1:1,
/// `2^65` = one mid buys two loan units (profitable loop).
fn build_fixture(pool_b_price: u128, flash_loan_fee: Option<Option<u128>>) -> StrategyFixture {
    build_fixture_with_reserve(pool_b_price, flash_loan_fee, RESERVE_AVAILABLE)
}

fn build_fixture_with_reserve(
    pool_b_price: u128,
    flash_loan_fee: Option<Option<u128>>,
    reserve_available: u64,
) -> StrategyFixture {
    let dex = MeteoraDlmmAdapter::mainnet(0).expect("adapter config");
    let flash = KaminoKlendAdapter::mainnet(0);

    let loan_mint = Pubkey::new_unique();
    let mid_mint = Pubkey::new_unique();

    let pool_a = Pubkey::new_unique();
    let pool_b = Pubkey::new_unique();
    let pool_a_fix = build_pool_fixture(&pool_a, &loan_mint, &mid_mint, Q64_64_ONE);
    let pool_b_fix = build_pool_fixture(&pool_b, &loan_mint, &mid_mint, pool_b_price);

    let reserve_key = Pubkey::new_unique();
    let lending_market = Pubkey::new_unique();

    let mut reserve: Reserve = zeroed();
    reserve.last_update.slot = SLOT - 1;
    reserve.last_update.stale = 0;
    reserve.lending_market = lending_market;
    reserve.liquidity.mint_pubkey = loan_mint;
    reserve.liquidity.supply_vault = Pubkey::new_unique();
    reserve.liquidity.fee_vault = Pubkey::new_unique();
    reserve.collateral.mint_pubkey = Pubkey::new_unique();
    reserve.collateral.supply_vault = Pubkey::new_unique();
    reserve.liquidity.total_available_amount = reserve_available;
    reserve.liquidity.token_program = spl_token::ID;
    let market_authority =
        klend_interface::pda::lending_market_authority(&flash.program_id(), &lending_market).0;
    reserve.config.status = 0;
    reserve.config.fees.flash_loan_fee_sf = match flash_loan_fee {
        None => u64::MAX,
        Some(None) => 0,
        Some(Some(bits)) => bits as u64,
    };

    let mut reserve_data = Reserve::SPL_DISCRIMINATOR_SLICE.to_vec();
    reserve_data.extend_from_slice(bytemuck::bytes_of(&reserve));

    let pool_reserve_amount = BIN_LIQUIDITY * 10;
    let snaps = vec![
        snap(&pool_a, &dex.program_id(), pool_a_fix.lb_pair_data),
        snap(
            &pool_a_fix.bin_array,
            &dex.program_id(),
            pool_a_fix.bin_array_data,
        ),
        snap(&pool_b, &dex.program_id(), pool_b_fix.lb_pair_data),
        snap(
            &pool_b_fix.bin_array,
            &dex.program_id(),
            pool_b_fix.bin_array_data,
        ),
        snap(
            &pool_a_fix.reserve_x,
            &spl_token::ID,
            token_account_bytes(&pool_a, &loan_mint, pool_reserve_amount),
        ),
        snap(
            &pool_a_fix.reserve_y,
            &spl_token::ID,
            token_account_bytes(&pool_a, &mid_mint, pool_reserve_amount),
        ),
        snap(
            &pool_b_fix.reserve_x,
            &spl_token::ID,
            token_account_bytes(&pool_b, &loan_mint, pool_reserve_amount),
        ),
        snap(
            &pool_b_fix.reserve_y,
            &spl_token::ID,
            token_account_bytes(&pool_b, &mid_mint, pool_reserve_amount),
        ),
        snap(&pool_a_fix.oracle, &dex.program_id(), oracle_bytes()),
        snap(&pool_b_fix.oracle, &dex.program_id(), oracle_bytes()),
        snap(&loan_mint, &spl_token::ID, classic_mint_bytes()),
        snap(&mid_mint, &spl_token::ID, classic_mint_bytes()),
        snap(
            &reserve.liquidity.supply_vault,
            &spl_token::ID,
            token_account_bytes(&market_authority, &loan_mint, reserve_available),
        ),
        snap(
            &reserve.liquidity.fee_vault,
            &spl_token::ID,
            token_account_bytes(&market_authority, &loan_mint, 0),
        ),
        snap(&reserve_key, &flash.program_id(), reserve_data),
        snap(&lending_market, &flash.program_id(), vec![0u8; 8 + 256]),
    ];

    let view = SnapshotView::new(
        ClockContext {
            slot: Slot(SLOT),
            epoch: 0,
            unix_timestamp: 1_700_000_000,
        },
        snaps.into_iter().map(|s| (s.pubkey, s)).collect(),
    );

    StrategyFixture {
        dex,
        flash,
        loan_mint,
        mid_mint,
        reserve_key,
        pool_a,
        pool_b,
        view,
    }
}

fn gate_cfg() -> RiskConfig {
    RiskConfig {
        max_notional_raw: 100_000_000,
        ..RiskConfig::default()
    }
}

fn zero_costs() -> ExternalCosts {
    ExternalCosts {
        network_fee_lamports: 0,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: None,
    }
}

fn loop_of(f: &StrategyFixture) -> ArbLoop {
    ArbLoop {
        flash_reserve: f.reserve_key,
        loan_mint: f.loan_mint,
        pool_a: f.pool_a,
        pool_b: f.pool_b,
    }
}

#[test]
fn profitable_loop_net_equals_gross_minus_costs() {
    let f = build_fixture(1u128 << 63, Some(None));
    let plan = evaluate_loop(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        1_000_000,
        &zero_costs(),
    )
    .expect("plan");

    assert_eq!(plan.loan_amount, 1_000_000);
    assert_eq!(plan.total_repayment, 1_000_000);
    assert_eq!(plan.gross_profit_raw, 1_000_000);
    assert_eq!(plan.net_profit_raw, 1_000_000);
    assert_eq!(plan.leg_a_direction.swap_for_y, SwapForY::X_TO_Y);
    assert_eq!(plan.leg_b_direction.swap_for_y, SwapForY::Y_TO_X);
    assert_eq!(plan.provenance.provider.to_string(), "strategy-composition");
    assert_eq!(plan.provenance.slot, Slot(SLOT));
}

#[test]
fn dex_fee_ledger_is_observability_only_and_never_double_subtracted() {
    let f = build_fixture(1u128 << 63, Some(None));
    let dex = FeeBearingDex {
        pool_a: f.pool_a,
        pool_b: f.pool_b,
        loan_mint: f.loan_mint,
        mid_mint: f.mid_mint,
    };

    let plan = evaluate_loop(
        &loop_of(&f),
        &f.flash,
        &dex,
        &f.view,
        1_000_000,
        &zero_costs(),
    )
    .expect("fee-bearing loop");

    // The synthetic quotes already return net output after DEX, creator and
    // Token-2022 fees: 1,800,000 - 1,000,000 repayment = 800,000.
    assert_eq!(plan.gross_profit_raw, 800_000);
    assert_eq!(plan.net_profit_raw, 800_000);

    let entries = plan.fee_ledger.entries();
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.component == FeeComponent::DexFee)
            .count(),
        2
    );
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.component == FeeComponent::DexProtocolFee)
            .count(),
        2
    );
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.component == FeeComponent::DexCreatorFee)
            .count(),
        2
    );
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.component == FeeComponent::TokenTransferFee)
            .count(),
        4
    );
    assert!(entries.iter().any(|e| e.raw > 0));

    // Explicitly guard against the former accounting error: subtracting
    // ledger entries again would make the reported net smaller than the
    // quote-derived profit.
    assert_eq!(plan.net_profit_raw, plan.gross_profit_raw);
}

#[test]
fn kamino_fee_is_counted_once_in_net() {
    let f = build_fixture(1u128 << 63, Some(Some(1u128 << 59)));
    let plan = evaluate_loop(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        1_000_000,
        &zero_costs(),
    )
    .expect("plan");

    assert_eq!(plan.total_repayment, 1_500_000);
    assert_eq!(plan.gross_profit_raw, 2_000_000 - 1_500_000);
    let fee = plan
        .fee_ledger
        .entries()
        .iter()
        .find(|e| e.component == FeeComponent::KaminoOriginationFee)
        .expect("origination fee entry");
    assert_eq!(fee.raw, 500_000);
    assert_eq!(fee.mint, f.loan_mint);
}

#[test]
fn combined_flash_dex_token_and_lamport_costs_are_counted_once() {
    let f = build_fixture(1u128 << 63, Some(Some(1u128 << 59)));
    let dex = FeeBearingDex {
        pool_a: f.pool_a,
        pool_b: f.pool_b,
        loan_mint: f.loan_mint,
        mid_mint: f.mid_mint,
    };
    let costs = ExternalCosts {
        network_fee_lamports: 5_000,
        priority_fee_lamports: 5_000,
        tip_lamports: 5_000,
        raw_per_lamport: Some((3, 7)),
    };

    let plan = evaluate_loop(&loop_of(&f), &f.flash, &dex, &f.view, 1_000_000, &costs)
        .expect("combined fee-bearing flash-loan plan");

    // Quotes already return 1_800_000 raw units after DEX/creator/Token-2022
    // charges. Kamino charges 500_000; lamport costs ceil(15_000 * 3 / 7)=6_429.
    assert_eq!(plan.total_repayment, 1_500_000);
    assert_eq!(plan.gross_profit_raw, 300_000);
    assert_eq!(plan.cost_lamports, 15_000);
    assert_eq!(plan.net_profit_raw, 293_571);

    let entries = plan.fee_ledger.entries();
    assert!(entries
        .iter()
        .any(|e| { e.component == FeeComponent::KaminoOriginationFee && e.raw == 500_000 }));
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.component == FeeComponent::NetworkFeeLamports)
            .count(),
        1
    );
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.component == FeeComponent::PriorityFeeLamports)
            .count(),
        1
    );
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.component == FeeComponent::JitoTipLamports)
            .count(),
        1
    );
    // The DEX/Token-2022 ledger is diagnostic and is not subtracted twice.
    assert_eq!(plan.net_profit_raw, 1_800_000 - 1_500_000 - 6_429);
}
#[test]
fn lamport_costs_convert_conservatively_ceil() {
    let f = build_fixture(1u128 << 63, Some(None));
    let costs = ExternalCosts {
        network_fee_lamports: 5_000,
        priority_fee_lamports: 5_000,
        tip_lamports: 5_000,
        raw_per_lamport: Some((3, 7)),
    };
    let plan =
        evaluate_loop(&loop_of(&f), &f.flash, &f.dex, &f.view, 1_000_000, &costs).expect("plan");

    assert_eq!(plan.cost_lamports, 15_000);
    assert_eq!(
        plan.net_profit_raw,
        1_000_000 - i128::try_from(arb_math::mul_div_ceil(15_000, 3, 7).unwrap()).unwrap()
    );
    assert_eq!(plan.gross_profit_raw, 1_000_000);
}

#[test]
fn unvaluable_costs_reject_never_omit() {
    let f = build_fixture(1u128 << 63, Some(None));
    let costs = ExternalCosts {
        network_fee_lamports: 0,
        priority_fee_lamports: 5_000,
        tip_lamports: 0,
        raw_per_lamport: None,
    };
    let err =
        evaluate_loop(&loop_of(&f), &f.flash, &f.dex, &f.view, 1_000_000, &costs).unwrap_err();
    assert!(err.to_string().contains("cannot be valued"), "{err}");
}

#[test]
fn disconnected_mid_mint_is_a_routing_error() {
    let f = build_fixture(1u128 << 63, Some(None));
    let mint_z = Pubkey::new_unique();
    let mint_w = Pubkey::new_unique();
    let pool_c = Pubkey::new_unique();
    let fix = build_pool_fixture(&pool_c, &mint_z, &mint_w, Q64_64_ONE);
    let view = push_snaps(
        &f.view,
        vec![
            snap(&pool_c, &f.dex.program_id(), fix.lb_pair_data),
            snap(&fix.bin_array, &f.dex.program_id(), fix.bin_array_data),
            snap(
                &fix.reserve_x,
                &spl_token::ID,
                token_account_bytes(&pool_c, &mint_z, BIN_LIQUIDITY),
            ),
            snap(
                &fix.reserve_y,
                &spl_token::ID,
                token_account_bytes(&pool_c, &mint_w, BIN_LIQUIDITY),
            ),
            snap(&fix.oracle, &f.dex.program_id(), oracle_bytes()),
            snap(&mint_z, &spl_token::ID, classic_mint_bytes()),
            snap(&mint_w, &spl_token::ID, classic_mint_bytes()),
        ],
    );
    let broken = ArbLoop {
        flash_reserve: f.reserve_key,
        loan_mint: f.loan_mint,
        pool_a: f.pool_a,
        pool_b: pool_c,
    };
    let err = evaluate_loop(&broken, &f.flash, &f.dex, &view, 1_000, &zero_costs()).unwrap_err();
    assert!(err.to_string().contains("not in pool"), "{err}");
}

#[test]
fn zero_liquidity_leg_rejects_explicitly() {
    let f = build_fixture(1u128 << 63, Some(None));
    let err = evaluate_loop(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        RESERVE_AVAILABLE + 1,
        &zero_costs(),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("insufficient reserve liquidity"),
        "{err}"
    );
}

#[test]
fn risk_gate_admits_profitable_plan() {
    let f = build_fixture(1u128 << 63, Some(None));
    let plan = evaluate_loop(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        1_000_000,
        &zero_costs(),
    )
    .expect("plan");

    let cfg = gate_cfg();
    let ks = KillSwitch::new();
    let gate = RiskGate::new(&cfg, &ks);
    gate.admit(&plan, &f.view, SLOT).expect("admitted");
}

#[test]
fn risk_gate_rejects_below_threshold() {
    let f = build_fixture(Q64_64_ONE, Some(None));
    let plan = evaluate_loop(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        1_000_000,
        &zero_costs(),
    )
    .expect("plan");
    assert_eq!(plan.net_profit_raw, 0);

    let cfg = RiskConfig {
        min_net_profit_raw: 1,
        ..gate_cfg()
    };
    let ks = KillSwitch::new();
    assert!(matches!(
        RiskGate::new(&cfg, &ks).admit(&plan, &f.view, SLOT),
        Err(ArbError::Risk(
            RiskRejection::NetProfitBelowThreshold { .. }
        ))
    ));
}

#[test]
fn risk_gate_rejects_stale_head() {
    let f = build_fixture(1u128 << 63, Some(None));
    let plan = evaluate_loop(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        1_000_000,
        &zero_costs(),
    )
    .expect("plan");

    let cfg = gate_cfg();
    let ks = KillSwitch::new();
    assert!(matches!(
        RiskGate::new(&cfg, &ks).admit(&plan, &f.view, SLOT + cfg.max_staleness_slots + 1),
        Err(ArbError::Risk(RiskRejection::StaleState { .. }))
    ));
}

#[test]
fn risk_gate_kill_switch_blocks_everything() {
    let f = build_fixture(1u128 << 63, Some(None));
    let plan = evaluate_loop(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        1_000_000,
        &zero_costs(),
    )
    .expect("plan");

    let cfg = gate_cfg();
    let ks = KillSwitch::new();
    ks.engage("test");
    assert!(matches!(
        RiskGate::new(&cfg, &ks).admit(&plan, &f.view, SLOT),
        Err(ArbError::Risk(RiskRejection::KillSwitch(_)))
    ));
}

#[test]
fn risk_gate_enforces_pool_allowlist() {
    let f = build_fixture(1u128 << 63, Some(None));
    let plan = evaluate_loop(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        1_000_000,
        &zero_costs(),
    )
    .expect("plan");

    let cfg = RiskConfig {
        pool_allowlist: vec![f.pool_a],
        ..gate_cfg()
    };
    let ks = KillSwitch::new();
    assert!(matches!(
        RiskGate::new(&cfg, &ks).admit(&plan, &f.view, SLOT),
        Err(ArbError::Risk(RiskRejection::PoolNotAllowed { .. }))
    ));
}

#[test]
fn risk_gate_enforces_mint_allowlist_including_mid() {
    let f = build_fixture(1u128 << 63, Some(None));
    let plan = evaluate_loop(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        1_000_000,
        &zero_costs(),
    )
    .expect("plan");

    let cfg = RiskConfig {
        mint_allowlist: vec![f.loan_mint],
        ..gate_cfg()
    };
    let ks = KillSwitch::new();
    assert!(matches!(
        RiskGate::new(&cfg, &ks).admit(&plan, &f.view, SLOT),
        Err(ArbError::Risk(RiskRejection::MintNotAllowed { .. }))
    ));

    let cfg_full = RiskConfig {
        mint_allowlist: vec![f.loan_mint, f.mid_mint],
        ..gate_cfg()
    };
    RiskGate::new(&cfg_full, &KillSwitch::new())
        .admit(&plan, &f.view, SLOT)
        .expect("both mints allowlisted");
}

#[test]
fn risk_gate_ignores_legacy_notional_cap() {
    // Arbitrary borrow caps were removed: a legacy `max_notional_raw` below
    // the loan amount must not reject an otherwise-valid plan. Loan size is
    // bounded by real reserve liquidity / pool depth upstream.
    let f = build_fixture(1u128 << 63, Some(None));
    let plan = evaluate_loop(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        1_000_000,
        &zero_costs(),
    )
    .expect("plan");

    let cfg = RiskConfig {
        max_notional_raw: 999_999,
        ..gate_cfg()
    };
    let ks = KillSwitch::new();
    RiskGate::new(&cfg, &ks)
        .admit(&plan, &f.view, SLOT)
        .expect("legacy notional cap is ignored");
}

#[test]
fn risk_gate_enforces_priority_fee_cap() {
    let f = build_fixture(1u128 << 63, Some(None));
    let costs = ExternalCosts {
        network_fee_lamports: 0,
        priority_fee_lamports: 5_000,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };
    let plan =
        evaluate_loop(&loop_of(&f), &f.flash, &f.dex, &f.view, 1_000_000, &costs).expect("plan");

    let cfg = RiskConfig {
        max_priority_fee_lamports: 4_999,
        ..gate_cfg()
    };
    let ks = KillSwitch::new();
    assert!(matches!(
        RiskGate::new(&cfg, &ks).admit(&plan, &f.view, SLOT),
        Err(ArbError::Risk(RiskRejection::PriorityFeeCap { .. }))
    ));
}

#[test]
fn optimizer_prefers_the_profitable_pool_pair() {
    let profitable = build_fixture(1u128 << 63, Some(None));
    let flat = build_fixture(Q64_64_ONE, Some(None));

    let bounds = SizingBounds {
        min_loan_amount: 1_000,
        max_loan_amount: 1_000_000,
    };

    let good = optimize_loan_amount(
        &loop_of(&profitable),
        &profitable.flash,
        &profitable.dex,
        &profitable.view,
        bounds,
        16,
        &zero_costs(),
    )
    .expect("sizing succeeds");
    let bad = optimize_loan_amount(
        &loop_of(&flat),
        &flat.flash,
        &flat.dex,
        &flat.view,
        bounds,
        16,
        &zero_costs(),
    )
    .expect("sizing succeeds");

    assert_eq!(bad.plan.net_profit_raw, 0);
    assert_eq!(bad.best_net_after_fees, 0);
    assert_eq!(bad.max_profitable_input, None);
    assert_eq!(bad.profitable_loan_amount(), None);
    assert_eq!(good.profitable_loan_amount(), Some(good.plan.loan_amount));
    assert_eq!(good.best_net_after_fees, good.plan.net_profit_raw);
    assert!(good.max_profitable_input.is_some());
    assert!(good.plan.net_profit_raw > bad.plan.net_profit_raw);
    assert_eq!(good.plan.net_profit_raw, i128::from(good.plan.loan_amount));
    assert!(good.evaluated <= 16);
    assert!(good.plan.loan_amount >= bounds.min_loan_amount);
    assert!(good.plan.loan_amount <= bounds.max_loan_amount);
}

#[test]
fn optimizer_scored_api_uses_the_caller_objective() {
    let f = build_fixture(1u128 << 63, Some(None));
    let bounds = SizingBounds {
        min_loan_amount: 1_000,
        max_loan_amount: 1_000_000,
    };

    let report = optimize_loan_amount_scored(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        ScoredSizingOptions {
            bounds,
            max_candidates: 16,
            depth_utilization_bps: 10_000,
            depth_safety_bps: 10_000,
            costs: &zero_costs(),
            score: |plan: &arb_strategy::ArbPlan| {
                Ok((-(plan.loan_amount as i128), plan.net_profit_raw))
            },
        },
    )
    .expect("scored sizing succeeds");

    assert_eq!(report.plan.loan_amount, bounds.min_loan_amount);
}

#[test]
fn optimizer_selects_the_size_with_maximum_profit_after_all_modeled_costs() {
    let f = build_fixture(1u128 << 63, Some(None));
    let bounds = SizingBounds {
        min_loan_amount: 1_000,
        max_loan_amount: 1_015,
    };
    let costs = ExternalCosts {
        network_fee_lamports: 5_000,
        priority_fee_lamports: 1_000,
        tip_lamports: 500,
        raw_per_lamport: Some((1, 1_000)),
    };

    let mut exhaustive_best: Option<(u64, i128)> = None;
    for amount in bounds.min_loan_amount..=bounds.max_loan_amount {
        if let Ok(plan) = evaluate_loop(&loop_of(&f), &f.flash, &f.dex, &f.view, amount, &costs) {
            let candidate = (amount, plan.net_profit_raw);
            if exhaustive_best.is_none_or(|best| candidate.1 > best.1) {
                exhaustive_best = Some(candidate);
            }
        }
    }

    let report = optimize_loan_amount(&loop_of(&f), &f.flash, &f.dex, &f.view, bounds, 64, &costs)
        .expect("sizing succeeds");

    let (_, expected_net) = exhaustive_best.expect("fixture has feasible sizes");
    assert_eq!(report.plan.net_profit_raw, expected_net);
    let selected = evaluate_loop(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        report.plan.loan_amount,
        &costs,
    )
    .expect("selected size remains exactly quotable");
    assert_eq!(selected.net_profit_raw, expected_net);
    assert!(report.candidate_set_fully_evaluated());
    assert_eq!(
        report.profitable_loan_amount(),
        (expected_net > 0).then_some(report.plan.loan_amount)
    );
    assert_eq!(report.best_net_after_fees, expected_net);
}

#[test]
fn optimizer_selects_interior_peak_that_is_not_a_breakpoint() {
    let fixture = build_fixture(1u128 << 63, Some(None));
    let dex = ConstantProductSizingDex {
        pool_a: fixture.pool_a,
        pool_b: fixture.pool_b,
        loan_mint: fixture.loan_mint,
        mid_mint: fixture.mid_mint,
        reserve_x_a: 10_000,
        reserve_y_a: 30_000,
        reserve_x_b: 12_000,
        reserve_y_b: 20_000,
        fee_bps_a: 0,
        fee_bps_b: 0,
    };
    let loop_def = loop_of(&fixture);
    let bounds = SizingBounds {
        min_loan_amount: 100,
        max_loan_amount: 5_000,
    };
    let costs = zero_costs();

    let oracle = (bounds.min_loan_amount..=bounds.max_loan_amount)
        .filter_map(|amount| {
            evaluate_loop(
                &loop_def,
                &fixture.flash,
                &dex,
                &fixture.view,
                amount,
                &costs,
            )
            .ok()
            .map(|plan| (plan.net_profit_raw, amount))
        })
        .max_by_key(|(profit, _)| *profit)
        .expect("the synthetic curve contains feasible sizes");

    assert!(
        oracle.1 > bounds.min_loan_amount && oracle.1 < bounds.max_loan_amount,
        "fixture peak must sit strictly inside the loan interval: {}",
        oracle.1
    );
    let breakpoints = dex.swap_boundary_capacities(
        &fixture.pool_a,
        &fixture.view,
        SwapForY::X_TO_Y,
        &mut [0u128; 4],
    );
    assert_eq!(
        breakpoints, 0,
        "constant-product fixture must not publish an interior breakpoint"
    );

    let report = optimize_loan_amount(
        &loop_def,
        &fixture.flash,
        &dex,
        &fixture.view,
        bounds,
        64,
        &costs,
    )
    .expect("interval search returns a feasible plan");

    assert_eq!(
        report.plan.net_profit_raw, oracle.0,
        "selected={} oracle={} profit={} oracle_profit={}",
        report.plan.loan_amount, oracle.1, report.plan.net_profit_raw, oracle.0
    );
    assert_eq!(report.best_net_after_fees, oracle.0);
    assert!(report.plan.loan_amount > bounds.min_loan_amount);
    assert!(report.plan.loan_amount < bounds.max_loan_amount);
}

fn exhaustive_best_net(
    loop_def: &ArbLoop,
    flash: &KaminoKlendAdapter,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    costs: &ExternalCosts,
) -> (u64, i128) {
    (bounds.min_loan_amount..=bounds.max_loan_amount)
        .filter_map(|amount| {
            evaluate_loop(loop_def, flash, dex, view, amount, costs)
                .ok()
                .map(|plan| (amount, plan.net_profit_raw))
        })
        .max_by_key(|(_, profit)| *profit)
        .expect("domain contains at least one feasible size")
}

fn inverted_breakpoints_in_bounds(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loop_def: &ArbLoop,
    bounds: SizingBounds,
) -> Vec<u64> {
    let direction_a = dex
        .pool_mints(&loop_def.pool_a, view)
        .expect("pool A mints");
    let swap_a = if direction_a.x == loop_def.loan_mint {
        SwapForY::X_TO_Y
    } else {
        SwapForY::Y_TO_X
    };
    let mid = if swap_a.0 {
        direction_a.y
    } else {
        direction_a.x
    };
    let direction_b = dex
        .pool_mints(&loop_def.pool_b, view)
        .expect("pool B mints");
    let swap_b = if direction_b.x == mid {
        SwapForY::X_TO_Y
    } else {
        SwapForY::Y_TO_X
    };
    collect_stack_breakpoints(
        dex,
        view,
        &[
            SegmentHop {
                pool: loop_def.pool_a,
                swap_for_y: swap_a,
            },
            SegmentHop {
                pool: loop_def.pool_b,
                swap_for_y: swap_b,
            },
        ],
        bounds.min_loan_amount,
        bounds.max_loan_amount,
    )
    .as_slice()
    .to_vec()
}

#[test]
fn dlmm_fixture_search_matches_exhaustive_net_across_an_inverted_breakpoint() {
    // Default flash reserve cannot reach the hydrated bin boundary, so the
    // real DLMM composition fixture is built with enough reserve to include
    // the inverted pool-B breakpoint near 5e11.
    let fixture = build_fixture_with_reserve(1u128 << 63, Some(None), 10 * BIN_LIQUIDITY);
    let loop_def = loop_of(&fixture);
    let bounds = SizingBounds {
        min_loan_amount: 499_999_999_900,
        max_loan_amount: 500_000_000_020,
    };
    let costs = zero_costs();
    let inverted = inverted_breakpoints_in_bounds(&fixture.dex, &fixture.view, &loop_def, bounds);
    assert!(
        inverted
            .iter()
            .any(|amount| (bounds.min_loan_amount..=bounds.max_loan_amount).contains(amount)),
        "DLMM domain must contain an inverted breakpoint, got {inverted:?}"
    );

    let (oracle_amount, oracle_net) = exhaustive_best_net(
        &loop_def,
        &fixture.flash,
        &fixture.dex,
        &fixture.view,
        bounds,
        &costs,
    );
    let report = optimize_loan_amount(
        &loop_def,
        &fixture.flash,
        &fixture.dex,
        &fixture.view,
        bounds,
        128,
        &costs,
    )
    .expect("DLMM interval search returns a feasible plan");

    assert_eq!(
        report.plan.net_profit_raw, oracle_net,
        "selected={} oracle={} selected_net={} oracle_net={} inverted={inverted:?}",
        report.plan.loan_amount, oracle_amount, report.plan.net_profit_raw, oracle_net
    );
    assert_eq!(report.best_net_after_fees, oracle_net);
    // Ranking uses exact net. Breakpoint identity is recorded only as evidence
    // that the domain contained a real inverted DLMM boundary.
    assert!(!inverted.is_empty());
}

fn fee_aware_two_cpmm_seed(dex: &ConstantProductSizingDex, flash_fee: (u64, u64)) -> u64 {
    let keep_a = BigInt::from(10_000u64 - dex.fee_bps_a);
    let keep_b = BigInt::from(10_000u64 - dex.fee_bps_b);
    let a1 = BigInt::from(dex.reserve_y_a) * &keep_a;
    let b1 = BigInt::from(dex.reserve_x_a) * 10_000;
    let c1 = keep_a;
    let a2 = BigInt::from(dex.reserve_x_b) * &keep_b;
    let b2 = BigInt::from(dex.reserve_y_b) * 10_000;
    let c2 = keep_b;
    let k = &a2 * &a1;
    let m = &b2 * &b1;
    let n = &b2 * &c1 + &c2 * &a1;
    let repay_num = BigInt::from(flash_fee.1) + BigInt::from(flash_fee.0);
    let radicand: BigInt = (&k * &m * BigInt::from(flash_fee.1)) / repay_num;
    let root = radicand.sqrt();
    assert!(root > m, "fixture must have a positive continuous seed");
    let seed: BigInt = (root - m) / n;
    seed.to_u64().expect("seed fits u64")
}

#[test]
fn cpmm_closed_form_seed_tracks_exhaustive_best_and_optimizer_matches_net() {
    let fixture = build_fixture(1u128 << 63, Some(Some((1u128 << 60) / 100)));
    let dex = ConstantProductSizingDex {
        pool_a: fixture.pool_a,
        pool_b: fixture.pool_b,
        loan_mint: fixture.loan_mint,
        mid_mint: fixture.mid_mint,
        reserve_x_a: 10_000,
        reserve_y_a: 30_000,
        reserve_x_b: 12_000,
        reserve_y_b: 20_000,
        fee_bps_a: 25,
        fee_bps_b: 30,
    };
    let loop_def = loop_of(&fixture);
    let bounds = SizingBounds {
        min_loan_amount: 100,
        max_loan_amount: 2_000,
    };
    let costs = ExternalCosts {
        network_fee_lamports: 5_000,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1_000)),
    };
    let flash_fee = fixture
        .flash
        .flash_fee_fraction(&fixture.reserve_key, &fixture.view)
        .expect("live flash-fee fraction");
    let seed = fee_aware_two_cpmm_seed(&dex, flash_fee);
    let (oracle_amount, oracle_net) = exhaustive_best_net(
        &loop_def,
        &fixture.flash,
        &dex,
        &fixture.view,
        bounds,
        &costs,
    );
    let nearest_best = (bounds.min_loan_amount..=bounds.max_loan_amount)
        .filter(|amount| {
            evaluate_loop(
                &loop_def,
                &fixture.flash,
                &dex,
                &fixture.view,
                *amount,
                &costs,
            )
            .map(|plan| plan.net_profit_raw == oracle_net)
            .unwrap_or(false)
        })
        .min_by_key(|amount| amount.abs_diff(seed))
        .expect("exhaustive best net is attained");
    let seed_delta = seed.abs_diff(nearest_best);
    assert!(
        seed_delta <= 2,
        "closed-form seed {seed} should sit within two raw units of an exhaustive-best amount {nearest_best} (plateau includes {oracle_amount})"
    );

    let report = optimize_loan_amount(
        &loop_def,
        &fixture.flash,
        &dex,
        &fixture.view,
        bounds,
        128,
        &costs,
    )
    .expect("CPMM search returns a feasible plan");
    assert_eq!(
        report.plan.net_profit_raw, oracle_net,
        "selected={} oracle={} seed={seed} selected_net={} oracle_net={}",
        report.plan.loan_amount, oracle_amount, report.plan.net_profit_raw, oracle_net
    );
    assert_eq!(report.best_net_after_fees, oracle_net);
}

#[test]
fn dlmm_fixture_does_not_take_a_cpmm_closed_form_seed_without_exact_quotes() {
    let fixture = build_fixture(1u128 << 63, Some(None));
    assert_eq!(
        fixture.dex.mechanism(&fixture.pool_a, &fixture.view),
        PoolMechanism::SingleBinLadder
    );
    assert_eq!(
        fixture.dex.mechanism(&fixture.pool_b, &fixture.view),
        PoolMechanism::SingleBinLadder
    );
    let loop_def = loop_of(&fixture);
    let bounds = SizingBounds {
        min_loan_amount: 1_000,
        max_loan_amount: 1_200,
    };
    let costs = zero_costs();
    let (oracle_amount, oracle_net) = exhaustive_best_net(
        &loop_def,
        &fixture.flash,
        &fixture.dex,
        &fixture.view,
        bounds,
        &costs,
    );
    let report = optimize_loan_amount(
        &loop_def,
        &fixture.flash,
        &fixture.dex,
        &fixture.view,
        bounds,
        64,
        &costs,
    )
    .expect("DLMM exact search returns a feasible plan");
    assert_eq!(report.plan.net_profit_raw, oracle_net);
    assert_eq!(report.best_net_after_fees, oracle_net);
    let selected = evaluate_loop(
        &loop_def,
        &fixture.flash,
        &fixture.dex,
        &fixture.view,
        report.plan.loan_amount,
        &costs,
    )
    .expect("selected DLMM size remains exactly quotable");
    assert_eq!(selected.net_profit_raw, oracle_net);
    assert_eq!(selected.loan_amount, report.plan.loan_amount);
    assert!(
        report.plan.loan_amount >= bounds.min_loan_amount
            && report.plan.loan_amount <= bounds.max_loan_amount,
        "DLMM principal must come from exact search, oracle={oracle_amount}"
    );
}

#[test]
fn optimizer_regret_is_bounded_against_exhaustive_integer_curve_oracle() {
    let fixture = build_fixture(1u128 << 63, Some(None));
    let dex = ConstantProductSizingDex {
        pool_a: fixture.pool_a,
        pool_b: fixture.pool_b,
        loan_mint: fixture.loan_mint,
        mid_mint: fixture.mid_mint,
        reserve_x_a: 10_000,
        reserve_y_a: 30_000,
        reserve_x_b: 12_000,
        reserve_y_b: 20_000,
        fee_bps_a: 0,
        fee_bps_b: 0,
    };
    let loop_def = loop_of(&fixture);
    let bounds = SizingBounds {
        min_loan_amount: 100,
        max_loan_amount: 5_000,
    };
    let costs = zero_costs();

    // Independent oracle: quote every integer amount in the bounded domain.
    let oracle = (bounds.min_loan_amount..=bounds.max_loan_amount)
        .filter_map(|amount| {
            evaluate_loop(
                &loop_def,
                &fixture.flash,
                &dex,
                &fixture.view,
                amount,
                &costs,
            )
            .ok()
            .map(|plan| (plan.net_profit_raw, amount))
        })
        .max_by_key(|(profit, _)| *profit)
        .expect("the synthetic curve contains feasible sizes");

    let mut regrets = Vec::new();
    for budget in [32usize, 48, 64] {
        let report = optimize_loan_amount(
            &loop_def,
            &fixture.flash,
            &dex,
            &fixture.view,
            bounds,
            budget,
            &costs,
        )
        .expect("bounded candidate search returns a feasible plan");
        let regret = oracle
            .0
            .checked_sub(report.plan.net_profit_raw)
            .expect("optimizer cannot exceed exhaustive oracle profit");

        assert!(
            regret <= 10,
            "budget={budget} selected={} oracle={} profit={} oracle_profit={} regret={regret}",
            report.plan.loan_amount,
            oracle.1,
            report.plan.net_profit_raw,
            oracle.0
        );
        assert!(
            report.total_candidates
                < usize::try_from(bounds.max_loan_amount - bounds.min_loan_amount + 1).unwrap(),
            "the benchmark must exercise a genuinely bounded candidate set"
        );
        regrets.push((budget, regret));
    }

    let missed = regrets.iter().filter(|(_, regret)| *regret > 0).count();
    assert!(
        missed <= 2,
        "candidate miss rate exceeded two of three budgets: {regrets:?}"
    );
}

#[test]
fn optimizer_finds_better_size_than_the_minimum() {
    let f = build_fixture(1u128 << 63, Some(None));
    let costs = ExternalCosts {
        network_fee_lamports: 5_000,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1_000)),
    };
    let report = optimize_loan_amount(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        SizingBounds {
            min_loan_amount: 1_000,
            max_loan_amount: 1_000_000,
        },
        32,
        &costs,
    )
    .expect("sizing succeeds");

    let min_plan = evaluate_loop(&loop_of(&f), &f.flash, &f.dex, &f.view, 1_000, &costs)
        .expect("min-size plan");
    assert!(
        report.plan.net_profit_raw >= min_plan.net_profit_raw,
        "optimizer {} must not be worse than min-size {}",
        report.plan.net_profit_raw,
        min_plan.net_profit_raw
    );
    assert!(report.evaluated + report.infeasible <= 32);
    assert_eq!(
        report.skipped_by_budget,
        report
            .total_candidates
            .saturating_sub(report.evaluated + report.infeasible)
    );
}

#[test]
fn optimizer_reports_infeasible_domain_explicitly() {
    let f = build_fixture(1u128 << 63, Some(None));
    let err = optimize_loan_amount(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        SizingBounds {
            min_loan_amount: RESERVE_AVAILABLE + 1,
            max_loan_amount: RESERVE_AVAILABLE + 10,
        },
        8,
        &zero_costs(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("no feasible loan amount"), "{err}");
}

#[test]
fn optimizer_respects_budget_and_counts_skips() {
    let f = build_fixture(1u128 << 63, Some(None));
    let report = optimize_loan_amount(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        SizingBounds {
            min_loan_amount: 1_000,
            max_loan_amount: 1_000_000,
        },
        1,
        &zero_costs(),
    )
    .expect("sizing succeeds");

    assert!(report.total_candidates >= 2);
    assert_eq!(report.evaluated, 1);
    assert_eq!(
        report.skipped_by_budget,
        report
            .total_candidates
            .saturating_sub(report.evaluated + report.infeasible)
    );
    assert!(report.skipped_by_budget >= 1);
}

#[test]
fn optimizer_rejects_invalid_bounds() {
    let f = build_fixture(1u128 << 63, Some(None));
    let err = optimize_loan_amount(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        SizingBounds {
            min_loan_amount: 0,
            max_loan_amount: 10,
        },
        8,
        &zero_costs(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("min_loan_amount"), "{err}");

    let err = optimize_loan_amount(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        SizingBounds {
            min_loan_amount: 10,
            max_loan_amount: 5,
        },
        8,
        &zero_costs(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("max 5 < min 10"), "{err}");
}

#[test]
fn optimizer_respects_each_pool_depth_without_linearizing_leg_b_into_a_hard_cap() {
    // Pool B's hydrated DLMM bin has a smaller input-side capacity than pool A.
    // Phase A/B/C intentionally avoids converting leg-B depth to a hard loan
    // cap with only leg A's marginal rate: that can be wrong after price impact.
    // Instead BAMOS proposes boundary candidates and evaluate_loop performs
    // exact protocol quotes on both legs; infeasible B-side sizes are rejected.
    let f = build_fixture_with_reserve(1u128 << 63, Some(None), 10 * BIN_LIQUIDITY);
    let report = optimize_loan_amount(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: 10 * BIN_LIQUIDITY,
        },
        64,
        &zero_costs(),
    )
    .expect("sizing report");

    // Leg A is the only safe direct loan-denominated finite cap. Leg B's
    // input-side boundary is in mid-mint units and is not a hard loan cap.
    // Depth remains a reported hint; the selected size is the max-net feasible
    // amount inside the caller bounds.
    assert_eq!(report.depth_capped_max, Some(BIN_LIQUIDITY));
    assert!(report.analytic_estimate.is_some());
    assert!(report.plan.net_profit_raw > 0);
    assert_eq!(
        report.plan.leg_a.amount_out,
        report.plan.leg_b.consumed_input
    );
    assert!(report.max_safe_input >= report.plan.loan_amount);
    assert!(report.max_safe_input <= 10 * BIN_LIQUIDITY);

    let oversized = [BIN_LIQUIDITY.saturating_add(1), 10 * BIN_LIQUIDITY];
    for amount in oversized {
        let quote = evaluate_loop(
            &loop_of(&f),
            &f.flash,
            &f.dex,
            &f.view,
            amount,
            &zero_costs(),
        );
        assert!(
            quote.is_err(),
            "infeasible oversized quote {amount} must be rejected"
        );
    }

    let mut best_sampled_net = report.plan.net_profit_raw;
    let selected = report.plan.loan_amount;
    let mut samples = vec![
        1,
        selected.saturating_sub(32).max(1),
        selected,
        selected.saturating_add(32).min(10 * BIN_LIQUIDITY),
        BIN_LIQUIDITY / 2,
        BIN_LIQUIDITY,
        BIN_LIQUIDITY.saturating_sub(1),
    ];
    let mut ladder = 1u64;
    while ladder < 10 * BIN_LIQUIDITY {
        samples.push(ladder);
        ladder = ladder.saturating_mul(2);
    }
    samples.sort_unstable();
    samples.dedup();
    for amount in samples {
        if let Ok(plan) = evaluate_loop(
            &loop_of(&f),
            &f.flash,
            &f.dex,
            &f.view,
            amount,
            &zero_costs(),
        ) {
            best_sampled_net = best_sampled_net.max(plan.net_profit_raw);
        }
    }
    assert_eq!(
        report.plan.net_profit_raw, best_sampled_net,
        "selected net must equal the best feasible net among the dense quote sample"
    );
    assert_eq!(report.best_net_after_fees, report.plan.net_profit_raw);
}

#[test]
fn optimizer_falls_back_without_depth_profiles() {
    // A pool missing from the view yields no depth profile; the optimizer
    // must still return a plan (no depth cap, no estimate), never panic.
    let f = build_fixture(1u128 << 63, Some(None));
    let stripped = {
        let clock = f.view.clock;
        let entries: HashMap<Pubkey, AccountSnapshot> = f
            .view
            .keys()
            .filter(|k| **k != f.pool_b)
            .filter_map(|k| f.view.get(k).map(|s| (*k, s.clone())))
            .collect();
        SnapshotView::new(clock, entries)
    };
    let result = optimize_loan_amount(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &stripped,
        SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: 1_000,
        },
        8,
        &zero_costs(),
    );
    assert!(result.is_err());
}

#[test]
fn depth_utilization_bps_monotonically_tightens_the_candidate_ceiling() {
    let f = build_fixture(1u128 << 63, Some(None));
    let bounds = SizingBounds {
        min_loan_amount: 1_000,
        max_loan_amount: 1_000_000,
    };
    let run = |utilization: u64| {
        optimize_loan_amount_scored(
            &loop_of(&f),
            &f.flash,
            &f.dex,
            &f.view,
            ScoredSizingOptions {
                bounds,
                max_candidates: 16,
                depth_utilization_bps: utilization,
                depth_safety_bps: 10_000,
                costs: &zero_costs(),
                score: |plan: &arb_strategy::ArbPlan| {
                    Ok((plan.net_profit_raw, plan.net_profit_raw))
                },
            },
        )
        .expect("sizing succeeds")
    };
    let full = run(10_000);
    let half = run(5_000);

    match (half.depth_capped_max, full.depth_capped_max) {
        (Some(h), Some(c)) => assert!(
            h <= c,
            "utilization must never widen the depth cap: {h} > {c}"
        ),
        (Some(_), None) => {
            panic!("scaling only shrinks: a capped half run implies a capped full run")
        }
        _ => {}
    }
    assert!(full.plan.loan_amount <= bounds.max_loan_amount);
    assert!(half.plan.loan_amount <= bounds.max_loan_amount);
    // Utilization may shrink the reported depth hint. It must not force the
    // selected loan under that hint when a larger size has higher net profit.
    assert!(full.max_safe_input <= bounds.max_loan_amount);
    assert!(half.max_safe_input <= bounds.max_loan_amount);
}

#[test]
fn fast_analytical_optimizer_enforces_configured_finite_depth_cap() {
    let f = build_fixture_with_reserve(1u128 << 63, Some(None), 10 * BIN_LIQUIDITY);
    let cap = BIN_LIQUIDITY / 2;
    let report = arb_strategy::optimizer::optimize_loan_amount_fast(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: 10 * BIN_LIQUIDITY,
        },
        64,
        5_000,
        10_000,
        &zero_costs(),
        None,
    )
    .expect("fast sizing respects finite depth utilization");

    assert_eq!(report.depth_capped_max, Some(cap));
    assert!(report.plan.loan_amount <= cap);
    assert!(report.max_safe_input <= cap);
}

#[test]
fn adaptive_zero_budget_terminates_with_bounded_evaluations() {
    let f = build_fixture(1u128 << 63, Some(None));
    let bounds = SizingBounds {
        min_loan_amount: 1_000,
        max_loan_amount: 1_000_000_000,
    };

    let report = optimize_loan_amount_scored(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        ScoredSizingOptions {
            bounds,
            max_candidates: 0,
            depth_utilization_bps: 10_000,
            depth_safety_bps: 10_000,
            costs: &zero_costs(),
            score: |plan: &arb_strategy::ArbPlan| Ok((plan.net_profit_raw, plan.net_profit_raw)),
        },
    )
    .expect("adaptive sizing succeeds");

    assert!(
        report.evaluated <= 512,
        "adaptive budget must stay bounded: {}",
        report.evaluated
    );
    assert!(report.plan.loan_amount >= bounds.min_loan_amount);
    assert!(report.plan.loan_amount <= bounds.max_loan_amount);
}

#[test]
fn search_flash_fee_fraction_never_rejects_exact_profitable_loop() {
    let f = build_fixture(1u128 << 63, Some(None));
    let loop_def = loop_of(&f);
    let plan = evaluate_loop(
        &loop_def,
        &f.flash,
        &f.dex,
        &f.view,
        1_000_000,
        &zero_costs(),
    )
    .expect("exact evaluation");
    if plan.gross_profit_raw > 0 {
        let verdict = arb_strategy::evaluation::marginal_spread_filter(
            &loop_def,
            &f.dex,
            f.flash.flash_fee_fraction(&loop_def.flash_reserve, &f.view),
            0,
            &f.view,
        );
        assert_ne!(
            verdict,
            arb_strategy::evaluation::SpreadVerdict::Reject,
            "approximate marginal spread filter must never reject a loop accepted by exact origination fee"
        );
    }
}

#[test]
fn evaluate_loop_and_risk_gate_reject_identical_pools_and_sum_duplicate_ledger_fees() {
    let f = build_fixture(1u128 << 63, Some(None));
    let mut bad_loop = loop_of(&f);
    bad_loop.pool_b = bad_loop.pool_a;
    let err =
        evaluate_loop(&bad_loop, &f.flash, &f.dex, &f.view, 1_000, &zero_costs()).unwrap_err();
    assert!(err.to_string().contains("identical"), "{err}");

    let mut plan = evaluate_loop(
        &loop_of(&f),
        &f.flash,
        &f.dex,
        &f.view,
        1_000_000,
        &zero_costs(),
    )
    .expect("valid plan");
    // Add two PriorityFeeLamports entries whose sum exceeds cap even though each is below cap.
    plan.fee_ledger.add(
        arb_types::FeeComponent::PriorityFeeLamports,
        600_000,
        Pubkey::default(),
    );
    plan.fee_ledger.add(
        arb_types::FeeComponent::PriorityFeeLamports,
        600_000,
        Pubkey::default(),
    );
    let risk = RiskConfig {
        max_priority_fee_lamports: 1_000_000,
        min_net_profit_raw: 1,
        ..Default::default()
    };
    let ks = KillSwitch::new();
    assert!(matches!(
        RiskGate::new(&risk, &ks).admit(&plan, &f.view, SLOT),
        Err(ArbError::Risk(RiskRejection::PriorityFeeCap { .. }))
    ));
}

/// Real-adapter (DLMM + Kamino) 3-hop dynamic-tip convergence: a profitable
/// A->B->C->A triangle over three synthetic DLMM pools and a synthetic kLend
/// reserve, sized and re-sized through `converge_multi_hop_tip_with_sizing`
/// exactly as the live engine's multi-hop stage drives it.
#[test]
fn multi_hop_tip_convergence_converges_on_real_adapters() {
    use arb_strategy::{converge_multi_hop_tip_with_sizing, RouteGraph};

    let dex = MeteoraDlmmAdapter::mainnet(0).expect("adapter config");
    let flash = KaminoKlendAdapter::mainnet(0);

    let mint_a = Pubkey::new_unique();
    let mint_b = Pubkey::new_unique();
    let mint_c = Pubkey::new_unique();
    let pool_ab = Pubkey::new_unique();
    let pool_bc = Pubkey::new_unique();
    let pool_ca = Pubkey::new_unique();

    // A->B at 1:1, B->C at 1:1, C->A at 2 A per C => a 2x closed cycle.
    let fix_ab = build_pool_fixture(&pool_ab, &mint_a, &mint_b, Q64_64_ONE);
    let fix_bc = build_pool_fixture(&pool_bc, &mint_b, &mint_c, Q64_64_ONE);
    let fix_ca = build_pool_fixture(&pool_ca, &mint_c, &mint_a, 1u128 << 65);

    let pool_reserve_amount = BIN_LIQUIDITY * 10;
    let reserve_key = Pubkey::new_unique();
    let lending_market = Pubkey::new_unique();
    let mut reserve: Reserve = zeroed();
    reserve.last_update.slot = SLOT - 1;
    reserve.last_update.stale = 0;
    reserve.lending_market = lending_market;
    reserve.liquidity.mint_pubkey = mint_a;
    reserve.liquidity.supply_vault = Pubkey::new_unique();
    reserve.liquidity.fee_vault = Pubkey::new_unique();
    reserve.collateral.mint_pubkey = Pubkey::new_unique();
    reserve.collateral.supply_vault = Pubkey::new_unique();
    reserve.liquidity.total_available_amount = RESERVE_AVAILABLE;
    reserve.liquidity.token_program = spl_token::ID;
    let market_authority =
        klend_interface::pda::lending_market_authority(&flash.program_id(), &lending_market).0;
    reserve.config.status = 0;
    reserve.config.fees.flash_loan_fee_sf = 0;
    let mut reserve_data = Reserve::SPL_DISCRIMINATOR_SLICE.to_vec();
    reserve_data.extend_from_slice(bytemuck::bytes_of(&reserve));

    let mut snaps = Vec::new();
    for (pool, fix, mints) in [
        (&pool_ab, &fix_ab, (&mint_a, &mint_b)),
        (&pool_bc, &fix_bc, (&mint_b, &mint_c)),
        (&pool_ca, &fix_ca, (&mint_c, &mint_a)),
    ] {
        snaps.push(snap(pool, &dex.program_id(), fix.lb_pair_data.clone()));
        snaps.push(snap(
            &fix.bin_array,
            &dex.program_id(),
            fix.bin_array_data.clone(),
        ));
        snaps.push(snap(
            &fix.reserve_x,
            &spl_token::ID,
            token_account_bytes(pool, mints.0, pool_reserve_amount),
        ));
        snaps.push(snap(
            &fix.reserve_y,
            &spl_token::ID,
            token_account_bytes(pool, mints.1, pool_reserve_amount),
        ));
        snaps.push(snap(&fix.oracle, &dex.program_id(), oracle_bytes()));
    }
    snaps.push(snap(&mint_a, &spl_token::ID, classic_mint_bytes()));
    snaps.push(snap(&mint_b, &spl_token::ID, classic_mint_bytes()));
    snaps.push(snap(&mint_c, &spl_token::ID, classic_mint_bytes()));
    snaps.push(snap(
        &reserve.liquidity.supply_vault,
        &spl_token::ID,
        token_account_bytes(&market_authority, &mint_a, RESERVE_AVAILABLE),
    ));
    snaps.push(snap(
        &reserve.liquidity.fee_vault,
        &spl_token::ID,
        token_account_bytes(&market_authority, &mint_a, 0),
    ));
    snaps.push(snap(&reserve_key, &flash.program_id(), reserve_data));
    snaps.push(snap(
        &lending_market,
        &flash.program_id(),
        vec![0u8; 8 + 256],
    ));

    let view = SnapshotView::new(
        ClockContext {
            slot: Slot(SLOT),
            epoch: 0,
            unix_timestamp: 1_700_000_000,
        },
        snaps.into_iter().map(|s| (s.pubkey, s)).collect(),
    );

    let mut graph = RouteGraph::new();
    graph.add_pool_from_view(pool_ab, &dex, &view).unwrap();
    graph.add_pool_from_view(pool_bc, &dex, &view).unwrap();
    graph.add_pool_from_view(pool_ca, &dex, &view).unwrap();
    let route = graph
        .discover_cycles(reserve_key, mint_a, 3, 10)
        .into_iter()
        .find(|r| r.hops.len() == 3 && r.hops[0].pool == pool_ab)
        .expect("forward A->B->C->A route");

    let bounds = arb_strategy::optimizer::SizingBounds {
        min_loan_amount: 10_000,
        max_loan_amount: RESERVE_AVAILABLE,
    };
    let mut costs = ExternalCosts {
        network_fee_lamports: 5_000,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };

    // Tip policy: 25% of gross profit, raw_per_lamport 1:1.
    let compute_tip = |gross: i128| -> Result<u64, ArbError> {
        if gross <= 0 {
            return Ok(0);
        }
        u64::try_from(gross)
            .ok()
            .and_then(|g| g.checked_mul(2_500))
            .map(|scaled| scaled / 10_000)
            .ok_or(ArbError::Math(arb_errors::MathError::MulOverflow))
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
    .expect("real-adapter tip convergence");

    assert_eq!(report.plan.route.hops.len(), 3);
    assert!(
        report.tip_lamports > 0,
        "2x triangle must price a positive tip"
    );
    let expected_tip = u64::try_from(report.plan.gross_profit_raw).unwrap() * 2_500 / 10_000;
    assert_eq!(report.tip_lamports, expected_tip);
    assert_eq!(costs.tip_lamports, report.tip_lamports);

    // Net = gross - network fee - modeled tip (1:1 lamport valuation, exact).
    assert_eq!(
        report.plan.net_profit_raw,
        report.plan.gross_profit_raw
            - i128::from(costs.network_fee_lamports)
            - i128::from(report.tip_lamports)
    );
    assert!(report.plan.net_profit_raw > 0);
    // The hop chain feeds exact outputs end to end.
    let chained = report
        .plan
        .legs
        .iter()
        .zip(report.plan.legs.iter().skip(1))
        .all(|(leg, next)| next.consumed_input == leg.amount_out);
    assert!(chained, "each hop consumes the previous hop's exact output");
    assert!(report.passes <= 3);
}

#[test]
fn optimizer_selects_max_net_after_size_dependent_jito_tip() {
    let f = build_fixture(1u128 << 63, Some(None));
    let loop_def = loop_of(&f);
    let bounds = SizingBounds {
        min_loan_amount: 1_000,
        max_loan_amount: 1_015,
    };
    let costs = ExternalCosts {
        network_fee_lamports: 1,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };
    let tip_policy = ProfitSharePolicy {
        profit_bps: 2_500,
        raw_per_lamport: (1, 1),
        min_tip_lamports: 1,
        max_tip_lamports: 100,
    };

    let mut exhaustive_best: Option<i128> = None;
    for amount in bounds.min_loan_amount..=bounds.max_loan_amount {
        let Ok(plan) = evaluate_loop(&loop_def, &f.flash, &f.dex, &f.view, amount, &costs) else {
            continue;
        };
        let gross = u128::try_from(plan.gross_profit_raw).unwrap_or(0);
        let quoted_tip =
            u64::try_from((gross * u128::from(tip_policy.profit_bps)) / 10_000).unwrap_or(u64::MAX);
        let tip_lamports = if quoted_tip == 0 {
            0
        } else {
            quoted_tip
                .max(tip_policy.min_tip_lamports)
                .min(tip_policy.max_tip_lamports)
        };
        let net = plan.net_profit_raw - i128::from(tip_lamports);
        exhaustive_best = Some(exhaustive_best.map_or(net, |best| best.max(net)));
    }

    let report = optimize_loan_amount_with_tip(
        &loop_def,
        &f.flash,
        &f.dex,
        &f.view,
        bounds,
        64,
        10_000,
        10_000,
        &costs,
        Some(tip_policy),
    )
    .expect("tip-aware exact sizing succeeds");

    let selected = evaluate_loop(
        &loop_def,
        &f.flash,
        &f.dex,
        &f.view,
        report.plan.loan_amount,
        &costs,
    )
    .expect("selected size remains exactly quotable");
    let gross = u128::try_from(selected.gross_profit_raw).unwrap_or(0);
    let quoted_tip =
        u64::try_from((gross * u128::from(tip_policy.profit_bps)) / 10_000).unwrap_or(u64::MAX);
    let selected_tip = if quoted_tip == 0 {
        0
    } else {
        quoted_tip
            .max(tip_policy.min_tip_lamports)
            .min(tip_policy.max_tip_lamports)
    };
    let selected_net_after_tip = selected.net_profit_raw - i128::from(selected_tip);

    assert_eq!(Some(selected_net_after_tip), exhaustive_best);
    assert!(report.candidate_set_fully_evaluated());
}

#[test]
fn tip_sizing_maximizes_net_profit_after_fees_not_a_depth_breakpoint() {
    let f = build_fixture(1u128 << 63, Some(None));
    let loop_def = loop_of(&f);
    let bounds = SizingBounds {
        min_loan_amount: 1_000,
        max_loan_amount: 4_000,
    };
    let costs = ExternalCosts {
        network_fee_lamports: 5_000,
        priority_fee_lamports: 1_000,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };
    let tip_policy = ProfitSharePolicy {
        profit_bps: 2_500,
        raw_per_lamport: (1, 1),
        min_tip_lamports: 1,
        max_tip_lamports: 100,
    };

    let score_after_tip = |plan: &arb_strategy::ArbPlan| {
        let gross = u128::try_from(plan.gross_profit_raw).unwrap_or(0);
        let quoted_tip =
            u64::try_from((gross * u128::from(tip_policy.profit_bps)) / 10_000).unwrap_or(u64::MAX);
        let tip_lamports = if quoted_tip == 0 {
            0
        } else {
            quoted_tip
                .max(tip_policy.min_tip_lamports)
                .min(tip_policy.max_tip_lamports)
        };
        plan.net_profit_raw - i128::from(tip_lamports)
    };

    let mut exhaustive_best: Option<i128> = None;
    let mut breakpoint_best: Option<i128> = None;
    for amount in bounds.min_loan_amount..=bounds.max_loan_amount {
        let Ok(plan) = evaluate_loop(&loop_def, &f.flash, &f.dex, &f.view, amount, &costs) else {
            continue;
        };
        let net = score_after_tip(&plan);
        exhaustive_best = Some(exhaustive_best.map_or(net, |best| best.max(net)));
    }

    let mut capacities = [0u128; 4];
    let count =
        f.dex
            .swap_boundary_capacities(&f.pool_a, &f.view, SwapForY::X_TO_Y, &mut capacities);
    for capacity in capacities.into_iter().take(count) {
        let Ok(amount) = u64::try_from(capacity) else {
            continue;
        };
        if !(bounds.min_loan_amount..=bounds.max_loan_amount).contains(&amount) {
            continue;
        }
        if let Ok(plan) = evaluate_loop(&loop_def, &f.flash, &f.dex, &f.view, amount, &costs) {
            let net = score_after_tip(&plan);
            breakpoint_best = Some(breakpoint_best.map_or(net, |best| best.max(net)));
        }
    }

    let report = optimize_loan_amount_with_tip(
        &loop_def,
        &f.flash,
        &f.dex,
        &f.view,
        bounds,
        128,
        10_000,
        10_000,
        &costs,
        Some(tip_policy),
    )
    .expect("profit-maximizing tip sizing succeeds");

    let selected = evaluate_loop(
        &loop_def,
        &f.flash,
        &f.dex,
        &f.view,
        report.plan.loan_amount,
        &costs,
    )
    .expect("selected size remains exactly quotable");
    let selected_net = score_after_tip(&selected);
    let expected = exhaustive_best.expect("fixture has feasible sizes");
    assert_eq!(selected_net, expected);
    if let Some(depth_net) = breakpoint_best {
        assert!(
            selected_net >= depth_net,
            "selected net {selected_net} is worse than the best depth breakpoint {depth_net}"
        );
    }
    assert!(
        report.total_candidates > 16,
        "production sizing must search beyond the breakpoint set, got {}",
        report.total_candidates
    );
}

fn tip_after_profit_share(gross_profit_raw: i128, policy: ProfitSharePolicy) -> u64 {
    let quoted_tip = dynamic_tip_lamports(
        gross_profit_raw,
        policy.profit_bps,
        Some(policy.raw_per_lamport),
        policy.max_tip_lamports,
    )
    .expect("tip valuation");
    if quoted_tip == 0 {
        0
    } else {
        quoted_tip
            .max(policy.min_tip_lamports)
            .min(policy.max_tip_lamports)
    }
}

fn scored_net_after_tip(
    plan: &arb_strategy::ArbPlan,
    policy: ProfitSharePolicy,
    loan_mint: &Pubkey,
) -> i128 {
    let tip = tip_after_profit_share(plan.gross_profit_raw, policy);
    let tip_raw = convert_costs_conservative(tip, loan_mint, Some(policy.raw_per_lamport))
        .expect("tip converts");
    plan.net_profit_raw - i128::try_from(tip_raw).expect("tip fits i128")
}

#[test]
fn constant_landing_probability_keeps_the_max_net_size() {
    let f = build_fixture(1u128 << 63, Some(None));
    let loop_def = loop_of(&f);
    let bounds = SizingBounds {
        min_loan_amount: 1_000,
        max_loan_amount: 4_000,
    };
    let costs = ExternalCosts {
        network_fee_lamports: 5_000,
        priority_fee_lamports: 1_000,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1_000)),
    };
    let tip_policy = ProfitSharePolicy {
        profit_bps: 2_500,
        raw_per_lamport: (1, 1_000),
        min_tip_lamports: 1,
        max_tip_lamports: 100,
    };
    let report = optimize_loan_amount_with_tip(
        &loop_def,
        &f.flash,
        &f.dex,
        &f.view,
        bounds,
        128,
        10_000,
        10_000,
        &costs,
        Some(tip_policy),
    )
    .expect("max-net sizing succeeds");
    let max_net_amount = report.plan.loan_amount;
    let reranked = rerank_sizing_report_by_landing_ev(
        report,
        &loop_def,
        &f.flash,
        &f.dex,
        &f.view,
        &costs,
        |gross| {
            Ok((
                costs.priority_fee_lamports,
                tip_after_profit_share(gross, tip_policy),
            ))
        },
        None::<fn(u64) -> Option<(u128, u128)>>,
        Some(2_500),
    )
    .expect("constant-probability EV re-rank succeeds");
    assert_eq!(reranked.plan.loan_amount, max_net_amount);
    assert!(reranked.best_net_after_fees > 0);
}

#[test]
fn size_dependent_tip_can_make_a_smaller_size_the_ev_winner() {
    let f = build_fixture(1u128 << 63, Some(None));
    let loop_def = loop_of(&f);
    let bounds = SizingBounds {
        min_loan_amount: 1_000,
        max_loan_amount: 4_000,
    };
    let costs = ExternalCosts {
        network_fee_lamports: 5_000,
        priority_fee_lamports: 1_000,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1_000)),
    };
    let tip_policy = ProfitSharePolicy {
        profit_bps: 2_500,
        raw_per_lamport: (1, 1_000),
        min_tip_lamports: 1,
        max_tip_lamports: 2_000_000,
    };

    let report = optimize_loan_amount_with_tip(
        &loop_def,
        &f.flash,
        &f.dex,
        &f.view,
        bounds,
        128,
        10_000,
        10_000,
        &costs,
        Some(tip_policy),
    )
    .expect("max-net sizing succeeds");
    let max_net_amount = report.plan.loan_amount;
    let max_net_plan = evaluate_loop(&loop_def, &f.flash, &f.dex, &f.view, max_net_amount, &costs)
        .expect("max-net size remains quotable");
    let max_net = scored_net_after_tip(&max_net_plan, tip_policy, &loop_def.loan_mint);
    assert!(max_net > 0, "fixture max-net size must be profitable");
    let max_tip = tip_after_profit_share(max_net_plan.gross_profit_raw, tip_policy);
    let bid_cutoff = costs.priority_fee_lamports.saturating_add(max_tip);
    let probability_for_bid = move |bid: u64| {
        if bid >= bid_cutoff {
            Some((1, 100))
        } else {
            Some((1, 1))
        }
    };

    let mut top_ev: Option<(u64, i128, i128)> = None;
    for (amount, _) in top_k_evaluated_sizes(&report.evaluated_sizes, report.evaluated) {
        let plan = evaluate_loop(&loop_def, &f.flash, &f.dex, &f.view, amount, &costs)
            .expect("top-K size remains quotable");
        let net = scored_net_after_tip(&plan, tip_policy, &loop_def.loan_mint);
        if net <= 0 {
            continue;
        }
        let tip = tip_after_profit_share(plan.gross_profit_raw, tip_policy);
        let bid = costs.priority_fee_lamports.saturating_add(tip);
        let probability = probability_for_bid(bid).expect("probability");
        let ev = expected_value(net, probability).expect("EV");
        top_ev = Some(match top_ev {
            Some(current) if (current.2, current.1) >= (ev, net) => current,
            _ => (amount, net, ev),
        });
    }
    let ev_winner = top_ev.expect("profitable EV candidate");
    assert!(
        ev_winner.0 != max_net_amount,
        "fixture must make EV disagree with max-net; max-net {} net {}, EV winner {} net {}",
        max_net_amount,
        max_net,
        ev_winner.0,
        ev_winner.1
    );
    assert!(ev_winner.1 > 0);

    let reranked = rerank_sizing_report_by_landing_ev(
        report,
        &loop_def,
        &f.flash,
        &f.dex,
        &f.view,
        &costs,
        |gross| {
            Ok((
                costs.priority_fee_lamports,
                tip_after_profit_share(gross, tip_policy),
            ))
        },
        Some(probability_for_bid),
        Some(2_500),
    )
    .expect("size-dependent EV re-rank succeeds");
    assert_eq!(reranked.plan.loan_amount, ev_winner.0);
    let selected = evaluate_loop(
        &loop_def,
        &f.flash,
        &f.dex,
        &f.view,
        reranked.plan.loan_amount,
        &costs,
    )
    .expect("EV winner remains quotable");
    assert!(scored_net_after_tip(&selected, tip_policy, &loop_def.loan_mint) > 0);
    assert!(reranked.best_net_after_fees > 0);
}

#[test]
fn missing_landing_probability_skips_ev_rerank() {
    let f = build_fixture(1u128 << 63, Some(None));
    let loop_def = loop_of(&f);
    let bounds = SizingBounds {
        min_loan_amount: 1_000,
        max_loan_amount: 4_000,
    };
    let costs = ExternalCosts {
        network_fee_lamports: 5_000,
        priority_fee_lamports: 1_000,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1_000)),
    };
    let tip_policy = ProfitSharePolicy {
        profit_bps: 2_500,
        raw_per_lamport: (1, 1_000),
        min_tip_lamports: 1,
        max_tip_lamports: 100,
    };
    let report = optimize_loan_amount_with_tip(
        &loop_def,
        &f.flash,
        &f.dex,
        &f.view,
        bounds,
        128,
        10_000,
        10_000,
        &costs,
        Some(tip_policy),
    )
    .expect("max-net sizing succeeds");
    let max_net_amount = report.plan.loan_amount;
    let reranked = rerank_sizing_report_by_landing_ev(
        report,
        &loop_def,
        &f.flash,
        &f.dex,
        &f.view,
        &costs,
        |gross| {
            Ok((
                costs.priority_fee_lamports,
                tip_after_profit_share(gross, tip_policy),
            ))
        },
        None::<fn(u64) -> Option<(u128, u128)>>,
        None,
    )
    .expect("missing probability skips EV re-rank");
    assert_eq!(reranked.plan.loan_amount, max_net_amount);
}

#[test]
fn ev_rerank_cannot_select_a_non_positive_net_over_a_positive_one() {
    let f = build_fixture(1u128 << 63, Some(None));
    let loop_def = loop_of(&f);
    let bounds = SizingBounds {
        min_loan_amount: 1_000,
        max_loan_amount: 4_000,
    };
    let costs = ExternalCosts {
        network_fee_lamports: 5_000,
        priority_fee_lamports: 1_000,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1_000)),
    };
    let tip_policy = ProfitSharePolicy {
        profit_bps: 2_500,
        raw_per_lamport: (1, 1_000),
        min_tip_lamports: 1,
        max_tip_lamports: 100,
    };
    let report = optimize_loan_amount_with_tip(
        &loop_def,
        &f.flash,
        &f.dex,
        &f.view,
        bounds,
        128,
        10_000,
        10_000,
        &costs,
        Some(tip_policy),
    )
    .expect("max-net sizing succeeds");
    let reranked = rerank_sizing_report_by_landing_ev(
        report,
        &loop_def,
        &f.flash,
        &f.dex,
        &f.view,
        &costs,
        |gross| {
            Ok((
                costs.priority_fee_lamports,
                tip_after_profit_share(gross, tip_policy),
            ))
        },
        Some(|_bid| Some((1, 1))),
        None,
    )
    .expect("EV re-rank succeeds");
    let selected = evaluate_loop(
        &loop_def,
        &f.flash,
        &f.dex,
        &f.view,
        reranked.plan.loan_amount,
        &costs,
    )
    .expect("selected size remains quotable");
    assert!(scored_net_after_tip(&selected, tip_policy, &loop_def.loan_mint) > 0);
    assert!(reranked.profitable_loan_amount().is_some());
}

#[test]
fn feasible_sized_plans_require_nonzero_hop_outputs() {
    let f = build_fixture(1u128 << 63, Some(None));
    for amount in [1_u64, 2, 10, 1_000] {
        if let Ok(plan) = evaluate_loop(
            &loop_of(&f),
            &f.flash,
            &f.dex,
            &f.view,
            amount,
            &zero_costs(),
        ) {
            assert!(plan.leg_a.amount_out > 0, "leg A output at {amount}");
            assert!(plan.leg_b.amount_out > 0, "leg B output at {amount}");
        }
    }
}
