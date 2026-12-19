//! Reproducible hot-path latency benchmark for SOLANA-HFT:
//! - Meteora DLMM exact-in quote latency
//! - Multi-pool directed graph cycle discovery + 3-hop chained evaluation latency
//! - Bounded integer loan sizing latency
//! - Solana Transaction V1 compilation, signing, and wire-roundtrip latency
//!
//! Run: `cargo run --release --locked -p bot --example bench_pipeline`

use arb_kamino_klend::KaminoKlendAdapter;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_protocol_interface::DexAdapter;
use arb_strategy::optimizer::{
    optimize_loan_amount, optimize_loan_amount_scored, optimize_loan_amount_with_tip,
    ScoredSizingOptions, SizingBounds,
};
use arb_strategy::{evaluate_loop, evaluate_multi_hop_route, ArbLoop, ExternalCosts, RouteGraph};
use arb_tx::{
    compose_flash_arb, seal_message_v1, FlashArbAccounts, KeypairSignerTrait, KeypairV1, SealedV1,
    TxConstraints, V1Budget, BASE_FEE_LAMPORTS_PER_SIGNATURE, TX_V1_MAX_SIZE,
};
use arb_types::{
    AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY, UnixTimestampNs,
    WriteVersion,
};
use commons::dlmm::accounts::{BinArray, LbPair};
use commons::BinArrayExtension;
use klend_interface::state::{Reserve, SplDiscriminate};
use solana_pubkey::Pubkey;
use solana_sdk::hash::Hash;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

const LB_PAIR_DISC: [u8; 8] = [33, 11, 49, 98, 181, 101, 177, 13];
const BIN_ARRAY_DISC: [u8; 8] = [92, 142, 92, 220, 5, 148, 70, 181];
const ORACLE_DISC: [u8; 8] = [139, 194, 131, 179, 140, 179, 229, 244];
const Q64_ONE: u128 = 1u128 << 64;
const SLOT: u64 = 500;

fn zeroed<T: bytemuck::AnyBitPattern>() -> T {
    bytemuck::pod_read_unaligned(&vec![0u8; std::mem::size_of::<T>()])
}

fn snap(pubkey: &Pubkey, owner: &Pubkey, data: Vec<u8>) -> AccountSnapshot {
    AccountSnapshot {
        pubkey: *pubkey,
        owner: *owner,
        data: Arc::from(data),
        slot: Slot(SLOT),
        write_version: WriteVersion(1),
        provider: ProviderId::new("bench"),
        received_at_ns: UnixTimestampNs(0),
    }
}

fn classic_mint() -> Vec<u8> {
    let mut data = vec![0u8; 82];
    data[36..44].copy_from_slice(&1_000_000_000_000u64.to_le_bytes());
    data[44] = 6;
    data[45] = 1;
    data
}

fn token_acct(owner: &Pubkey, mint: &Pubkey, amount: u64) -> Vec<u8> {
    let mut data = vec![0u8; 165];
    data[0..32].copy_from_slice(&mint.to_bytes());
    data[32..64].copy_from_slice(&owner.to_bytes());
    data[64..72].copy_from_slice(&amount.to_le_bytes());
    data[108] = 1;
    data
}

fn build_pool(
    entries: &mut HashMap<Pubkey, AccountSnapshot>,
    dex_id: &Pubkey,
    pool: &Pubkey,
    mint_x: &Pubkey,
    mint_y: &Pubkey,
    price: u128,
) {
    let mut lb: LbPair = zeroed();
    lb.active_id = 0;
    lb.bin_step = 10;
    lb.token_x_mint = *mint_x;
    lb.token_y_mint = *mint_y;
    lb.reserve_x = commons::derive_reserve_pda(*mint_x, *pool).0;
    lb.reserve_y = commons::derive_reserve_pda(*mint_y, *pool).0;
    lb.oracle = commons::derive_oracle_pda(*pool).0;
    lb.base_key = Pubkey::new_unique();
    lb.bin_array_bitmap[8] |= 1;
    let mut lb_data = LB_PAIR_DISC.to_vec();
    lb_data.extend_from_slice(bytemuck::bytes_of(&lb));

    let ba_key = commons::derive_bin_array_pda(*pool, 0).0;
    let mut ba: BinArray = zeroed();
    ba.index = 0;
    ba.lb_pair = *pool;
    if let Ok(bin) = ba.get_bin_mut(0) {
        bin.amount_x = 1_000_000_000_000;
        bin.amount_y = 1_000_000_000_000;
        bin.price = price;
    }
    let mut ba_data = BIN_ARRAY_DISC.to_vec();
    ba_data.extend_from_slice(bytemuck::bytes_of(&ba));

    let mut oracle_data = ORACLE_DISC.to_vec();
    oracle_data.extend_from_slice(&[0u8; 128]);

    entries.insert(*pool, snap(pool, dex_id, lb_data));
    entries.insert(
        lb.reserve_x,
        snap(
            &lb.reserve_x,
            &spl_token::ID,
            token_acct(pool, mint_x, 10_000_000_000),
        ),
    );
    entries.insert(
        lb.reserve_y,
        snap(
            &lb.reserve_y,
            &spl_token::ID,
            token_acct(pool, mint_y, 10_000_000_000),
        ),
    );
    entries.insert(lb.oracle, snap(&lb.oracle, dex_id, oracle_data));
    entries.insert(ba_key, snap(&ba_key, dex_id, ba_data));
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dex = MeteoraDlmmAdapter::mainnet(0)?;
    let flash = KaminoKlendAdapter::mainnet(0);
    let mint_a = Pubkey::new_unique();
    let mint_b = Pubkey::new_unique();
    let mint_c = Pubkey::new_unique();
    let reserve_key = Pubkey::new_unique();
    let pool_ab_1 = Pubkey::new_unique();
    let pool_ab_2 = Pubkey::new_unique();
    let pool_bc = Pubkey::new_unique();
    let pool_ca = Pubkey::new_unique();

    let mut entries = HashMap::new();
    for m in [mint_a, mint_b, mint_c] {
        entries.insert(m, snap(&m, &spl_token::ID, classic_mint()));
    }
    build_pool(
        &mut entries,
        &dex.program_id(),
        &pool_ab_1,
        &mint_a,
        &mint_b,
        Q64_ONE,
    );
    build_pool(
        &mut entries,
        &dex.program_id(),
        &pool_ab_2,
        &mint_a,
        &mint_b,
        1u128 << 63,
    );
    build_pool(
        &mut entries,
        &dex.program_id(),
        &pool_bc,
        &mint_b,
        &mint_c,
        Q64_ONE,
    );
    build_pool(
        &mut entries,
        &dex.program_id(),
        &pool_ca,
        &mint_c,
        &mint_a,
        1u128 << 65,
    );

    let mut reserve: Reserve = zeroed();
    reserve.version = 1;
    reserve.lending_market = Pubkey::new_unique();
    reserve.liquidity.mint_pubkey = mint_a;
    reserve.liquidity.mint_decimals = 6;
    reserve.liquidity.total_available_amount = 1_000_000_000;
    reserve.liquidity.token_program = spl_token::ID;
    let vault_pdas = klend_interface::pda::ReservePdas::derive(&flash.program_id(), &reserve_key);
    reserve.liquidity.supply_vault = vault_pdas.liquidity_supply_vault;
    reserve.liquidity.fee_vault = vault_pdas.fee_vault;
    reserve.collateral.mint_pubkey = vault_pdas.collateral_mint;
    reserve.collateral.supply_vault = vault_pdas.collateral_supply_vault;
    let mut reserve_data = Reserve::SPL_DISCRIMINATOR_SLICE.to_vec();
    reserve_data.extend_from_slice(bytemuck::bytes_of(&reserve));
    entries.insert(
        reserve_key,
        snap(&reserve_key, &flash.program_id(), reserve_data),
    );
    let market_authority = klend_interface::pda::lending_market_authority(
        &flash.program_id(),
        &reserve.lending_market,
    )
    .0;
    entries.insert(
        reserve.liquidity.supply_vault,
        snap(
            &reserve.liquidity.supply_vault,
            &spl_token::ID,
            token_acct(
                &market_authority,
                &reserve.liquidity.mint_pubkey,
                1_000_000_000,
            ),
        ),
    );
    entries.insert(
        reserve.liquidity.fee_vault,
        snap(
            &reserve.liquidity.fee_vault,
            &spl_token::ID,
            token_acct(&market_authority, &reserve.liquidity.mint_pubkey, 0),
        ),
    );
    entries.insert(
        reserve.lending_market,
        snap(&reserve.lending_market, &flash.program_id(), vec![0u8; 64]),
    );

    let view = SnapshotView::new(
        ClockContext {
            slot: Slot(SLOT),
            epoch: 0,
            unix_timestamp: 1_700_000_000,
        },
        entries,
    );

    let iters = 200usize;
    let t0 = Instant::now();
    for _ in 0..iters {
        let q = dex.quote_exact_in(&pool_ab_1, &view, 1_000_000, SwapForY::X_TO_Y)?;
        std::hint::black_box(q);
    }
    let quote_us = t0.elapsed().as_micros() / iters as u128;

    let mut graph = RouteGraph::new();
    for p in [pool_ab_1, pool_ab_2, pool_bc, pool_ca] {
        graph.add_pool_from_view(p, &dex, &view)?;
    }
    let t1 = Instant::now();
    let mut routes = Vec::new();
    for _ in 0..iters {
        routes = graph.discover_cycles(reserve_key, mint_a, 3, 20);
        std::hint::black_box(&routes);
    }
    let graph_us = t1.elapsed().as_micros() / iters as u128;

    let costs = ExternalCosts {
        network_fee_lamports: BASE_FEE_LAMPORTS_PER_SIGNATURE,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };
    let tri_route = routes
        .iter()
        .find(|r| r.hops.len() == 3)
        .ok_or("no 3-hop route discovered by the graph")?;
    let t2 = Instant::now();
    for _ in 0..iters {
        let p = evaluate_multi_hop_route(tri_route, &flash, &dex, &view, 1_000_000, &costs)?;
        std::hint::black_box(p);
    }
    let tri_us = t2.elapsed().as_micros() / iters as u128;

    let loop_def = ArbLoop {
        flash_reserve: reserve_key,
        loan_mint: mint_a,
        pool_a: pool_ab_1,
        pool_b: pool_ab_2,
    };
    let bounds = SizingBounds {
        min_loan_amount: 1_000,
        max_loan_amount: 100_000_000,
    };
    // Compare the original bounded 32-point exact search with the
    // breakpoint-first path on the same immutable snapshot and the same
    // number of repeated runs. Both paths still use exact protocol quotes.
    let sizing_iters = iters.clamp(1, 50);
    let global_started = Instant::now();
    let mut global_sizing = None;
    for _ in 0..sizing_iters {
        let report = optimize_loan_amount_scored(
            &loop_def,
            &flash,
            &dex,
            &view,
            ScoredSizingOptions {
                bounds,
                max_candidates: 32,
                depth_utilization_bps: 10_000,
                depth_safety_bps: 10_000,
                costs: &costs,
                score: |plan: &arb_strategy::ArbPlan| {
                    Ok((plan.net_profit_raw, plan.net_profit_raw))
                },
            },
        )?;
        std::hint::black_box(&report);
        global_sizing = Some(report);
    }
    let global_us = global_started.elapsed().as_micros() / sizing_iters as u128;
    let global_sizing = global_sizing.ok_or("global optimizer benchmark produced no result")?;

    let breakpoint_started = Instant::now();
    let mut breakpoint_sizing = None;
    for _ in 0..sizing_iters {
        let report = optimize_loan_amount_with_tip(
            &loop_def,
            &flash,
            &dex,
            &view,
            bounds,
            32,
            10_000,
            10_000,
            &costs,
            None,
        )?;
        std::hint::black_box(&report);
        breakpoint_sizing = Some(report);
    }
    let breakpoint_us = breakpoint_started.elapsed().as_micros() / sizing_iters as u128;
    let sizing = breakpoint_sizing.ok_or("breakpoint optimizer benchmark produced no result")?;
    let same_winner = global_sizing.plan.loan_amount == sizing.plan.loan_amount;

    let plan = evaluate_loop(
        &loop_def,
        &flash,
        &dex,
        &view,
        sizing.plan.loan_amount,
        &costs,
    )?;
    let kp = KeypairV1::new_from_array([7u8; 32]);
    let user: Pubkey = kp.pubkey().to_bytes().into();
    let accts = FlashArbAccounts {
        user,
        user_loan_ata: Pubkey::new_unique(),
        user_mid_ata: Pubkey::new_unique(),
        ata_setup_instructions: Vec::new(),
        temporary_token_accounts: Vec::new(),
    };
    let constraints = TxConstraints {
        max_priority_fee_lamports: 1_000_000,
        max_tip_lamports: 1_000_000,
        max_message_size: TX_V1_MAX_SIZE,
    };
    let budget = V1Budget {
        compute_unit_limit: 250_000,
        loaded_accounts_data_size_limit: 64 * 1024 * 1024,
        priority_fee_lamports: 0,
        heap_size: None,
    };
    let hash = Hash::new_unique();
    let t4 = Instant::now();
    for _ in 0..iters {
        let composed = compose_flash_arb(
            &flash,
            &dex,
            &view,
            &plan,
            &accts,
            &constraints,
            0,
            None,
            plan.leg_a.amount_out,
            plan.total_repayment,
        )?;
        let sealed = seal_message_v1(&user, &composed.instructions, &budget, hash, &constraints)?;
        let wire = sealed.sign(&kp)?;
        let deser = SealedV1::from_wire(&wire)?;
        std::hint::black_box(deser);
    }
    let tx_us = t4.elapsed().as_micros() / iters as u128;

    println!("bench_pipeline ({iters} iters):");
    println!("  dlmm_quote_us={quote_us}");
    println!(
        "  route_graph_discovery_us={graph_us} (routes={})",
        routes.len()
    );
    println!("  three_hop_eval_us={tri_us}");
    println!(
        "  sizing_global_grid_us={global_us} (iterations={sizing_iters}, exact_evaluations_last={})",
        global_sizing.evaluated
    );
    println!(
        "  sizing_breakpoint_us={breakpoint_us} (iterations={sizing_iters}, exact_evaluations_last={}, refined={}, same_winner={same_winner})",
        sizing.evaluated,
        sizing.refined
    );
    println!(
        "  sizing_breakpoint_speedup_x={:.2}",
        global_us as f64 / breakpoint_us.max(1) as f64
    );
    println!("  v1_compose_seal_sign_roundtrip_us={tx_us}");
    Ok(())
}
