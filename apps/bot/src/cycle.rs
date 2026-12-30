//! One engine cycle: WebSocket clock and accounts, blockhash fetch, key
//! discovery, account derivation, and one `run_once` per configured loop.

use arb_errors::{ArbError, ArbResult, ProviderError, StateError};
use arb_executor::metrics::Metrics;
use arb_executor::{BlockhashContext, BlockhashSource, RunOnceResult};
use arb_ingestion::AccountUpdate;
use arb_protocol_interface::PoolMechanism;
use arb_provider::AccountFetcher;
use arb_strategy::costs::WSOL_MINT;
use arb_strategy::graph::{MultiHopRoute, RouteGraph, MAX_ROUTE_HOPS};
use arb_strategy::ArbLoop;
use arb_tx::{
    create_associated_token_account, create_associated_token_account_idempotent, FlashArbAccounts,
    MultiHopFlashArbAccounts, TemporaryTokenAccount,
};
use arb_types::ClockContext;
use arb_types::OpportunityStage;
use arb_types::SnapshotRejection;
use solana_pubkey::Pubkey;
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use crate::bot::Bot;
use crate::pool_bundle::{loop_discovery_fingerprint, pool_bundle_cache_key};
use crate::route_identity::RouteIdentity;
use crate::telegram_format::short_key;
use crate::transports::derive_ata;
use crate::universe::InventoryPool;
use crate::util::{
    is_fatal_state_error, is_incoherent_snapshot_error, is_routine_rejection, log_cycle_report,
};

const MAX_MULTI_HOP_ROUTES_PER_LOOP: usize = 8;
const MAX_MULTI_HOP_CANDIDATES: usize = 2_048;
const MAX_MULTI_HOP_SCAN_PER_CYCLE: usize = 128;

/// Per-cycle multi-hop route scan budget: `MULTI_HOP_SCAN_PER_CYCLE` env
/// override (clamped 1..=4096, parsed once), defaulting to the historical
/// rotating-cursor budget of 128. Routes beyond the budget are deferred
/// to later cycles via the cursor, never dropped.
fn multi_hop_scan_per_cycle() -> usize {
    static SCAN_PER_CYCLE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *SCAN_PER_CYCLE.get_or_init(|| {
        std::env::var("MULTI_HOP_SCAN_PER_CYCLE")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|v| v.clamp(1, 4096))
            .unwrap_or(MAX_MULTI_HOP_SCAN_PER_CYCLE)
    })
}
const MAX_MULTI_HOP_READY_PER_CYCLE: usize = 24;
const MAX_MULTI_HOP_NEW_SUBSCRIPTIONS_PER_CYCLE: usize = 128;
const MAX_MULTI_HOP_DEPENDENCY_ROUNDS: usize = 8;
const MAX_MULTI_HOP_HTTP_HYDRATE_KEYS_PER_CYCLE: usize = 100;
const MULTI_HOP_SUBSCRIPTION_LEASE_CYCLES: u64 = 32;
type ExpectedWalletTokenAccount = (Pubkey, Pubkey, Pubkey);
type LoopAccountBuild = (FlashArbAccounts, Vec<ExpectedWalletTokenAccount>);

/// WS-update → route invalidation (incremental evaluation): map the keys
/// changed by applied WebSocket payloads to exactly the loop indices that
/// depend on them via `loop_account_index`. The Clock sysvar is skipped
/// (it changes every slot and would dirty every loop); unknown keys affect
/// nothing. Unaffected loops are not re-evaluated this cycle.
#[tracing::instrument(skip_all)]
pub(crate) fn affected_loop_indices(
    dirty_keys: &HashSet<Pubkey>,
    loop_account_index: &std::collections::HashMap<Pubkey, Vec<usize>>,
) -> std::collections::HashSet<usize> {
    let mut affected = std::collections::HashSet::new();
    for key in dirty_keys {
        if *key == solana_sdk::sysvar::clock::ID {
            continue;
        }
        if let Some(indices) = loop_account_index.get(key) {
            affected.extend(indices.iter().copied());
        }
    }
    affected
}

fn bounded_multi_hop_http_batch(
    required: &std::collections::BTreeSet<Pubkey>,
    optional: &std::collections::BTreeSet<Pubkey>,
    attempted: &HashSet<Pubkey>,
    limit: usize,
) -> Vec<Pubkey> {
    let mut batch = Vec::with_capacity(limit);
    let mut selected = HashSet::with_capacity(limit);
    for key in required.iter().chain(optional.iter()) {
        if batch.len() >= limit {
            break;
        }
        if !attempted.contains(key) && selected.insert(*key) {
            batch.push(*key);
        }
    }
    batch
}

fn route_graph_from_inventory(pools: &[InventoryPool]) -> RouteGraph {
    let mut graph = RouteGraph::new();
    for pool in pools {
        graph.add_bidirectional_pool(
            pool.key,
            pool.mint_x,
            pool.mint_y,
            PoolMechanism::Unknown,
            None,
            None,
        );
    }
    graph
}

#[cfg(test)]
fn advance_route_cursor(start: usize, scanned_routes: usize, route_count: usize) -> usize {
    if route_count == 0 {
        0
    } else {
        start.saturating_add(scanned_routes) % route_count
    }
}

fn expired_multi_hop_subscription_candidates(
    protected: &std::collections::HashSet<Pubkey>,
    active: &std::collections::HashSet<Pubkey>,
    subscribed: &std::collections::HashSet<Pubkey>,
    last_used_cycle: &std::collections::HashMap<Pubkey, u64>,
    current_cycle: u64,
    lease_cycles: u64,
) -> Vec<(u64, Pubkey)> {
    let mut candidates: Vec<(u64, Pubkey)> = last_used_cycle
        .iter()
        .filter_map(|(key, last_used)| {
            (!protected.contains(key)
                && !active.contains(key)
                && subscribed.contains(key)
                && current_cycle.saturating_sub(*last_used) >= lease_cycles)
                .then_some((*last_used, *key))
        })
        .collect();
    candidates.sort_unstable();
    candidates
}

fn outcome_execution_details(
    outcome: &arb_executor::ExecutionOutcome,
) -> (
    Option<String>,
    Option<String>,
    Option<u64>,
    Option<String>,
    String,
) {
    match outcome {
        arb_executor::ExecutionOutcome::Submitted {
            signature,
            units_consumed,
        } => (
            Some(signature.clone()),
            None,
            Some(*units_consumed),
            None,
            "Submitted".to_string(),
        ),
        arb_executor::ExecutionOutcome::BundleSubmitted {
            bundle_id,
            signature,
            units_consumed,
        } => (
            Some(signature.clone()),
            Some(bundle_id.clone()),
            Some(*units_consumed),
            None,
            "BundleSubmitted".to_string(),
        ),
        arb_executor::ExecutionOutcome::SimulatedOnly {
            units_consumed,
            reason,
        } => (
            None,
            None,
            Some(*units_consumed),
            Some(reason.clone()),
            "SimulatedOnly".to_string(),
        ),
    }
}

fn saturating_i128_to_i64(value: i128) -> i64 {
    i64::try_from(value).unwrap_or(if value < 0 { i64::MIN } else { i64::MAX })
}

fn compute_loop_prices(
    rate_a: Option<(u128, u128)>,
    rate_b: Option<(u128, u128)>,
    loan_decimals: Option<u8>,
    other_decimals: Option<u8>,
) -> (Option<f64>, Option<f64>, Option<f64>) {
    let (Some((na, da)), Some((nb, db))) = (rate_a, rate_b) else {
        return (None, None, None);
    };
    if na == 0 || da == 0 || nb == 0 || db == 0 {
        return (None, None, None);
    }
    let ra = (na as f64) / (da as f64);
    let rb = (nb as f64) / (db as f64);
    let inv_rb = (db as f64) / (nb as f64);
    let spread = ((ra * rb) - 1.0) * 10_000.0;
    if !ra.is_finite() || !inv_rb.is_finite() || !spread.is_finite() {
        return (None, None, None);
    }
    let scale = match (loan_decimals, other_decimals) {
        (Some(ld), Some(od)) => 10f64.powi(i32::from(ld) - i32::from(od)),
        _ => 1.0,
    };
    let price_a = ra * scale;
    let price_b = inv_rb * scale;
    if !scale.is_finite() || !price_a.is_finite() || !price_b.is_finite() {
        return (None, None, None);
    }
    (Some(price_a), Some(price_b), Some(spread))
}

#[derive(Debug, Clone, Default)]
struct LiveLoopMarketContext {
    other_mint: Option<String>,
    loan_decimals: Option<u8>,
    other_decimals: Option<u8>,
    pool_a_price: Option<f64>,
    pool_b_price: Option<f64>,
    price_unit: Option<String>,
    spread_bps: Option<f64>,
}

fn known_mint_decimals_fallback(mint: &Pubkey) -> Option<u8> {
    match mint.to_string().as_str() {
        "So11111111111111111111111111111111111111112" => Some(9),
        "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"
        | "Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB" => Some(6),
        _ => None,
    }
}

/// Validate existing SPL/Token-2022 accounts and build ATA setup instructions.
/// Persistent loan ATAs use idempotent creation; missing classic SPL intermediate
/// ATAs use strict Create because they are closed after repayment. Invalid accounts
/// are rejected before quoting.
fn validate_wallet_token_account(
    snapshot: &arb_types::AccountSnapshot,
    wallet: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
) -> ArbResult<()> {
    if snapshot.owner != *token_program {
        return Err(ArbError::Protocol(format!(
            "wallet token account {} has token-program owner {}, expected {}",
            snapshot.pubkey, snapshot.owner, token_program
        )));
    }
    let data = snapshot.data.as_ref();
    if data.len() < 165 {
        return Err(ArbError::Protocol(format!(
            "wallet token account {} is truncated: {} bytes",
            snapshot.pubkey,
            data.len()
        )));
    }
    let actual_mint = Pubkey::new_from_array(
        data[0..32]
            .try_into()
            .map_err(|_| ArbError::Protocol("invalid token-account mint bytes".into()))?,
    );
    let actual_authority = Pubkey::new_from_array(
        data[32..64]
            .try_into()
            .map_err(|_| ArbError::Protocol("invalid token-account authority bytes".into()))?,
    );
    if actual_mint != *mint || actual_authority != *wallet {
        return Err(ArbError::Protocol(format!(
            "wallet token account {} identity mismatch: mint {} (expected {}), authority {} (expected {})",
            snapshot.pubkey, actual_mint, mint, actual_authority, wallet
        )));
    }
    if data[108] != 1 {
        return Err(ArbError::Protocol(format!(
            "wallet token account {} is not initialized and unfrozen (state={})",
            snapshot.pubkey, data[108]
        )));
    }
    Ok(())
}

fn validate_wallet_token_account_set(
    wallet: &Pubkey,
    expected: &[(Pubkey, Pubkey, Pubkey)],
    by_key: &std::collections::HashMap<Pubkey, arb_types::AccountSnapshot>,
) -> ArbResult<(
    Vec<solana_sdk::instruction::Instruction>,
    Vec<TemporaryTokenAccount>,
)> {
    let mut setup = Vec::new();
    let mut setup_keys = std::collections::HashSet::new();
    let mut temporary = Vec::new();
    let loan_ata = expected.first().map(|(ata, _, _)| *ata);
    for (ata, mint, token_program) in expected {
        let derived = derive_ata(wallet, mint, token_program);
        if derived != *ata {
            return Err(ArbError::Protocol(format!(
                "derived ATA mismatch for mint {mint}: expected {derived}, got {ata}"
            )));
        }
        const TOKEN_2022_PROGRAM_ID: Pubkey =
            Pubkey::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
        if *token_program != spl_token::ID && *token_program != TOKEN_2022_PROGRAM_ID {
            return Err(ArbError::Protocol(format!(
                "mint {mint} uses unsupported token program {token_program}; refusing ATA creation"
            )));
        }
        match by_key.get(ata) {
            Some(snapshot) => validate_wallet_token_account(snapshot, wallet, mint, token_program)?,
            None if setup_keys.insert(*ata) => {
                let is_temporary_classic_ata =
                    Some(*ata) != loan_ata && *token_program == spl_token::ID;
                let create_instruction = if is_temporary_classic_ata {
                    // Non-idempotent Create fails if another transaction wins
                    // the preflight race, preventing us from closing its ATA.
                    create_associated_token_account(wallet, wallet, mint, token_program)
                } else {
                    create_associated_token_account_idempotent(wallet, wallet, mint, token_program)
                };
                setup.push(create_instruction);
                // Never close the loan ATA; the final balance can include
                // arbitrage profit. Only classic SPL intermediate accounts
                // created by this strict Create instruction are eligible.
                if is_temporary_classic_ata {
                    temporary.push(TemporaryTokenAccount {
                        address: *ata,
                        token_program: *token_program,
                    });
                }
            }
            None => {}
        }
    }
    Ok((setup, temporary))
}

impl Bot {
    fn mint_decimals_with_fallback(
        &self,
        loop_def: &ArbLoop,
        view: &arb_types::SnapshotView,
        mint: &Pubkey,
    ) -> Option<u8> {
        self.engine
            .dex
            .mint_identity(&loop_def.pool_a, view, mint)
            .ok()
            .or_else(|| {
                self.engine
                    .dex
                    .mint_identity(&loop_def.pool_b, view, mint)
                    .ok()
            })
            .map(|id| id.decimals)
            .or_else(|| known_mint_decimals_fallback(mint))
    }

    /// Reads cheap depth/rate context for display & Telegram rejection alerts
    /// without running extra `quote_exact_in` simulations on the hot path.
    fn live_loop_market_context(
        &self,
        loop_def: &ArbLoop,
        clock: ClockContext,
    ) -> LiveLoopMarketContext {
        let Ok(view) = self.engine.build_view(loop_def, clock) else {
            return LiveLoopMarketContext::default();
        };
        let (Ok(pair_a), Ok(pair_b)) = (
            self.engine.dex.pool_mints(&loop_def.pool_a, &view),
            self.engine.dex.pool_mints(&loop_def.pool_b, &view),
        ) else {
            return LiveLoopMarketContext::default();
        };
        let Some(other_mint_pk) = pair_a.other(&loop_def.loan_mint) else {
            return LiveLoopMarketContext::default();
        };
        let loan_decimals = self.mint_decimals_with_fallback(loop_def, &view, &loop_def.loan_mint);
        let other_decimals = self.mint_decimals_with_fallback(loop_def, &view, &other_mint_pk);
        let price_unit = Some(format!(
            "{}/{}",
            crate::telegram_format::mint_label(&other_mint_pk.to_string()),
            crate::telegram_format::mint_label(&loop_def.loan_mint.to_string()),
        ));

        if pair_b.other(&loop_def.loan_mint) != Some(other_mint_pk) {
            return LiveLoopMarketContext {
                other_mint: Some(other_mint_pk.to_string()),
                loan_decimals,
                other_decimals,
                price_unit,
                ..LiveLoopMarketContext::default()
            };
        }

        let swap_for_y_a = arb_types::SwapForY(pair_a.x == loop_def.loan_mint);
        let swap_for_y_b = arb_types::SwapForY(pair_b.y == loop_def.loan_mint);
        let depth_a = self
            .engine
            .dex
            .depth_profile(&loop_def.pool_a, &view, swap_for_y_a);
        let depth_b = self
            .engine
            .dex
            .depth_profile(&loop_def.pool_b, &view, swap_for_y_b);
        let (pool_a_price, pool_b_price, spread_bps) = compute_loop_prices(
            depth_a.and_then(|d| d.rate()),
            depth_b.and_then(|d| d.rate()),
            loan_decimals,
            other_decimals,
        );

        LiveLoopMarketContext {
            other_mint: Some(other_mint_pk.to_string()),
            loan_decimals,
            other_decimals,
            pool_a_price,
            pool_b_price,
            price_unit,
            spread_bps,
        }
    }

    /// Refreshes cached `/prices` dashboard snapshots at most once per advancing slot.
    fn refresh_live_prices(&mut self, loops: &[ArbLoop], clock: ClockContext) {
        if self.last_live_prices_slot == Some(clock.slot.0) {
            return;
        }
        let mut updated = Vec::with_capacity(loops.len().min(12));
        for loop_def in loops.iter().take(12) {
            let ctx = self.live_loop_market_context(loop_def, clock);
            if let (Some(pa), Some(pb), Some(spread)) =
                (ctx.pool_a_price, ctx.pool_b_price, ctx.spread_bps)
            {
                let loan_label =
                    crate::telegram_format::mint_label(&loop_def.loan_mint.to_string());
                let other_label = ctx
                    .other_mint
                    .as_deref()
                    .map(crate::telegram_format::mint_label)
                    .unwrap_or_else(|| "TOKEN".to_string());
                updated.push(crate::telegram_format::LiveLoopPrice {
                    dex_a: self.pool_dex_name(&loop_def.pool_a),
                    dex_b: self.pool_dex_name(&loop_def.pool_b),
                    pool_a: loop_def.pool_a.to_string(),
                    pool_b: loop_def.pool_b.to_string(),
                    pair_label: format!("{loan_label}/{other_label}"),
                    price_unit: ctx
                        .price_unit
                        .unwrap_or_else(|| format!("{other_label}/{loan_label}")),
                    price_a: pa,
                    price_b: pb,
                    spread_bps: spread,
                    slot: clock.slot.0,
                });
            }
        }
        if !updated.is_empty() {
            self.last_live_prices_slot = Some(clock.slot.0);
            if let Ok(mut guard) = self.live_prices.lock() {
                *guard = updated;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_cycle_error_alert(
        &self,
        route_kind: &str,
        dex_a: String,
        dex_b: String,
        pool_a: String,
        pool_b: String,
        loan_mint: String,
        market: LiveLoopMarketContext,
        stage: &str,
        quote_slot: u64,
        failure_reason: String,
    ) {
        if let Ok(mut tg) = self.telegram.lock() {
            tg.record(crate::telegram::OpportunitySummary {
                route_kind: route_kind.to_string(),
                dex_a,
                dex_b,
                pool_a,
                pool_b,
                hops_summary: None,
                hop_quote_summary: None,
                loan_mint,
                other_mint: market.other_mint,
                loan_decimals: market.loan_decimals,
                other_decimals: market.other_decimals,
                pool_a_price: market.pool_a_price,
                pool_b_price: market.pool_b_price,
                price_unit: market.price_unit,
                spread_bps: market.spread_bps,
                probe_amount_in: None,
                probe_swap1_out: None,
                probe_swap2_out: None,
                borrow_amount: 0,
                flash_fee: None,
                total_repayment_raw: None,
                swap1_output: None,
                swap1_fee: None,
                swap2_output: None,
                swap2_fee: None,
                gross_profit_raw: None,
                net_profit_raw: None,
                min_required_profit_raw: self.risk.min_net_profit_raw,
                network_fee_lamports: 0,
                priority_fee_lamports: 0,
                tip_lamports: 0,
                expected_p_land_bps: None,
                measured_cu_limit: None,
                units_consumed: None,
                quote_slot: Some(quote_slot),
                signature: None,
                bundle_id: None,
                stage: stage.to_string(),
                decision: "error".to_string(),
                outcome: "Rejected".to_string(),
                failure_reason: Some(failure_reason),
            });
        }
    }
}

fn discovery_telegram_summary(
    loop_def: &ArbLoop,
    run: &RunOnceResult,
    dex_a: &str,
    dex_b: &str,
    market: LiveLoopMarketContext,
) -> crate::telegram::OpportunitySummary {
    let breakdown = &run.discovery.breakdown;
    let failure_reason = breakdown
        .rejection_reason
        .clone()
        .or_else(|| {
            if run.discovery.stage == OpportunityStage::MarginalRejected {
                Some(format!("marginal filter: {}", breakdown.decision))
            } else {
                None
            }
        })
        .or_else(|| {
            if run.discovery.prepared.is_none() {
                Some(format!(
                    "no execution: stage={:?} decision={}",
                    run.discovery.stage, breakdown.decision
                ))
            } else {
                None
            }
        });
    crate::telegram::OpportunitySummary {
        route_kind: "2-Leg".to_string(),
        dex_a: dex_a.to_string(),
        dex_b: dex_b.to_string(),
        pool_a: loop_def.pool_a.to_string(),
        pool_b: loop_def.pool_b.to_string(),
        hops_summary: None,
        hop_quote_summary: None,
        loan_mint: loop_def.loan_mint.to_string(),
        other_mint: market.other_mint,
        loan_decimals: market.loan_decimals,
        other_decimals: market.other_decimals,
        pool_a_price: market.pool_a_price,
        pool_b_price: market.pool_b_price,
        price_unit: market.price_unit,
        spread_bps: market.spread_bps,
        probe_amount_in: None,
        probe_swap1_out: None,
        probe_swap2_out: None,
        borrow_amount: breakdown.flash_principal.max(breakdown.input_amount),
        flash_fee: matches!(
            run.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
                | arb_types::OpportunityStage::Profitable
                | arb_types::OpportunityStage::RiskApproved
                | arb_types::OpportunityStage::ExecutionEligible
                | arb_types::OpportunityStage::SimulationValidated
                | arb_types::OpportunityStage::SubmissionAuthorized
        )
        .then_some(breakdown.flash_fee),
        total_repayment_raw: matches!(
            run.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
                | arb_types::OpportunityStage::Profitable
                | arb_types::OpportunityStage::RiskApproved
                | arb_types::OpportunityStage::ExecutionEligible
                | arb_types::OpportunityStage::SimulationValidated
                | arb_types::OpportunityStage::SubmissionAuthorized
        )
        .then(|| {
            breakdown
                .flash_principal
                .saturating_add(breakdown.flash_fee)
        }),
        swap1_output: matches!(
            run.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
                | arb_types::OpportunityStage::Profitable
                | arb_types::OpportunityStage::RiskApproved
                | arb_types::OpportunityStage::ExecutionEligible
                | arb_types::OpportunityStage::SimulationValidated
                | arb_types::OpportunityStage::SubmissionAuthorized
        )
        .then_some(breakdown.swap1_output),
        swap1_fee: matches!(
            run.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
                | arb_types::OpportunityStage::Profitable
                | arb_types::OpportunityStage::RiskApproved
                | arb_types::OpportunityStage::ExecutionEligible
                | arb_types::OpportunityStage::SimulationValidated
                | arb_types::OpportunityStage::SubmissionAuthorized
        )
        .then_some(breakdown.swap1_fee),
        swap2_output: matches!(
            run.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
                | arb_types::OpportunityStage::Profitable
                | arb_types::OpportunityStage::RiskApproved
                | arb_types::OpportunityStage::ExecutionEligible
                | arb_types::OpportunityStage::SimulationValidated
                | arb_types::OpportunityStage::SubmissionAuthorized
        )
        .then_some(breakdown.swap2_output),
        swap2_fee: matches!(
            run.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
                | arb_types::OpportunityStage::Profitable
                | arb_types::OpportunityStage::RiskApproved
                | arb_types::OpportunityStage::ExecutionEligible
                | arb_types::OpportunityStage::SimulationValidated
                | arb_types::OpportunityStage::SubmissionAuthorized
        )
        .then_some(breakdown.swap2_fee),
        gross_profit_raw: matches!(
            run.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
                | arb_types::OpportunityStage::Profitable
                | arb_types::OpportunityStage::RiskApproved
                | arb_types::OpportunityStage::ExecutionEligible
                | arb_types::OpportunityStage::SimulationValidated
                | arb_types::OpportunityStage::SubmissionAuthorized
        )
        .then_some(breakdown.gross_profit_raw),
        net_profit_raw: matches!(
            run.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
                | arb_types::OpportunityStage::Profitable
                | arb_types::OpportunityStage::RiskApproved
                | arb_types::OpportunityStage::ExecutionEligible
                | arb_types::OpportunityStage::SimulationValidated
                | arb_types::OpportunityStage::SubmissionAuthorized
        )
        .then_some(breakdown.net_profit_raw),
        min_required_profit_raw: breakdown.min_required_profit_raw,
        network_fee_lamports: breakdown.network_fee_lamports,
        priority_fee_lamports: breakdown.priority_fee_lamports,
        tip_lamports: breakdown.tip_lamports,
        expected_p_land_bps: None,
        measured_cu_limit: None,
        units_consumed: None,
        quote_slot: Some(breakdown.quote_slot),
        signature: None,
        bundle_id: None,
        stage: format!("{:?}", run.discovery.stage),
        decision: breakdown.decision.clone(),
        outcome: format!("{:?}", run.discovery.stage),
        failure_reason,
    }
}

impl Bot {
    /// derivation, blockhash, and one `run_once` per configured loop.
    /// Returns whether any loop errored. Transport failures are soft (counted
    /// by the caller against the failure threshold); state uncertainty and
    /// fork regressions are fatal and propagate as `Err`.
    ///
    /// Pool and clock bytes come from the confirmed WebSocket store. This
    /// function does not read accounts over HTTP.
    pub(crate) fn run_cycle(
        &mut self,
        blockhash_source: &dyn BlockhashSource,
        wallet: &Pubkey,
    ) -> ArbResult<bool> {
        if !self.live_submit_budget.allows_execution() {
            info!("live submit budget exhausted; engine cycle skipped");
            return Ok(false);
        }
        if let Some(limit) = self.max_runtime {
            if self.search_started_at.elapsed() >= limit {
                info!(
                    limit_secs = limit.as_secs(),
                    "max runtime reached; engine cycle skipped"
                );
                return Ok(false);
            }
        }
        Metrics::inc(&self.metrics.cycles);
        if !self.feed.is_healthy() {
            self.store
                .mark_uncertain_external("WebSocket feed unhealthy before engine cycle");
            return Ok(true);
        }

        // Account state on this path comes from the WebSocket store. The
        // blockhash is still an RPC read because a transaction cannot be
        // sealed from account notifications alone.
        let (clock_result, clock_elapsed, blockhash_result) = std::thread::scope(|scope| {
            let clock_task = scope.spawn(|| {
                let started = Instant::now();
                let result = self.clock_from_store();
                (result, started.elapsed())
            });
            let blockhash_task = scope.spawn(|| {
                let started = Instant::now();
                let blockhash = blockhash_source.latest_blockhash()?;
                let block_height = blockhash_source.block_height()?;
                Ok::<_, ArbError>((blockhash, block_height, started.elapsed()))
            });

            let (clock_result, clock_elapsed) = clock_task.join().unwrap_or_else(|_| {
                (
                    Err(ArbError::Provider(ProviderError::Transport(
                        "clock/account fetch worker panicked".into(),
                    ))),
                    Duration::ZERO,
                )
            });
            let blockhash_result = blockhash_task.join().unwrap_or_else(|_| {
                Err(ArbError::Provider(ProviderError::Transport(
                    "blockhash fetch worker panicked".into(),
                )))
            });
            (clock_result, clock_elapsed, blockhash_result)
        });

        let mut clock = match clock_result {
            Ok(clock) => clock,
            Err(err) => return self.classify_cycle_error(err),
        };
        self.engine.observe_clock(clock);
        Metrics::set(&self.metrics.slot_cadence_us, self.engine.cadence_us());
        Metrics::observe(&self.metrics.rpc_bootstrap_latency, clock_elapsed);
        let (blockhash, block_height, blockhash_elapsed) = match blockhash_result {
            Ok(result) => result,
            Err(err) => return self.classify_cycle_error(err),
        };
        Metrics::observe(&self.metrics.blockhash_latency, blockhash_elapsed);

        self.cycle_sweep_counter = self.cycle_sweep_counter.saturating_add(1);
        let full_sweep =
            self.all_loops_dirty || self.loops.len() <= 8 || self.cycle_sweep_counter % 16 == 1;
        let dirty_loop_set: Option<std::collections::HashSet<usize>> = if full_sweep {
            None
        } else {
            Some(affected_loop_indices(
                &self.dirty_keys,
                &self.loop_account_index,
            ))
        };
        self.all_loops_dirty = false;
        self.dirty_keys.clear();

        let mut cycle_had_error = false;
        let mut best_calculated_profit: Option<(i128, i128, Pubkey)> = None;
        let loops = Arc::clone(&self.loops);
        let mut ready_loops: Vec<(ArbLoop, FlashArbAccounts)> = Vec::with_capacity(loops.len());
        // Parallel to ready_loops; batch-validated once before any route is evaluated.
        let mut ready_receive_accounts: Vec<Vec<(Pubkey, Pubkey, Pubkey)>> =
            Vec::with_capacity(loops.len());
        let mut pending_hydrate: Vec<Pubkey> = Vec::new();
        let mut pending_hydrate_set: HashSet<Pubkey> = HashSet::new();
        let mut pending_subscribe: Vec<Pubkey> = Vec::new();
        let mut pending_subscribe_set: HashSet<Pubkey> = HashSet::new();
        let mut deferred_loop_indices: Vec<usize> = Vec::new();
        let mut slot_skew_micro_batch_remaining = if self.slot_skew_recovery_enabled {
            self.slot_skew_micro_batch_max
        } else {
            0
        };
        // Per-cycle cap for repetitive per-loop warnings: routine
        // state churn across hundreds of loops must not flood the log.
        let mut loop_warn_budget: u32 = 0;
        self.relieve_feed_pressure();
        for (loop_idx, loop_def) in loops.iter().enumerate() {
            if let Some(ref dirty_set) = dirty_loop_set {
                if !dirty_set.contains(&loop_idx) {
                    continue;
                }
            }
            if loop_idx & 0xff == 0 {
                self.relieve_feed_pressure();
            }
            if !self.feed.is_healthy() {
                self.store
                    .mark_uncertain_external("WebSocket feed disconnected during engine cycle");
                return Ok(true);
            }
            let bootstrap_keys = [
                loop_def.flash_reserve,
                loop_def.loan_mint,
                loop_def.pool_a,
                loop_def.pool_b,
            ];
            let bootstrap = match self.engine.bundle_keys(&bootstrap_keys, &[], clock) {
                Err(err) if is_incoherent_snapshot_error(&err) => {
                    Metrics::inc(&self.metrics.incoherent_refreshes_total);
                    for key in &bootstrap_keys {
                        if pending_hydrate_set.insert(*key) {
                            pending_hydrate.push(*key);
                        }
                    }
                    let cache_key = pool_bundle_cache_key(loop_def);
                    let fingerprint = loop_discovery_fingerprint(&self.store, loop_def);
                    if let Some(cached_keys) = self
                        .pool_bundle_cache
                        .keys_if_fresh(&cache_key, fingerprint)
                    {
                        for key in &cached_keys {
                            if pending_hydrate_set.insert(*key) {
                                pending_hydrate.push(*key);
                            }
                        }
                    }
                    deferred_loop_indices.push(loop_idx);
                    continue;
                }
                result => result,
            };
            let bootstrap = match bootstrap {
                Ok(bootstrap) => bootstrap,
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        warn!(error = %err, "state gap during discovery; aborting cycle for full snapshot recovery");
                        self.store.mark_uncertain_external(format!(
                            "state gap during discovery bootstrap: {err}"
                        ));
                        return Ok(true);
                    }
                    if matches!(err, ArbError::Snapshot(SnapshotRejection::Missing { .. })) {
                        for key in &bootstrap_keys {
                            if pending_hydrate_set.insert(*key) {
                                pending_hydrate.push(*key);
                            }
                        }
                        deferred_loop_indices.push(loop_idx);
                        continue;
                    }
                    if loop_warn_budget < 5 {
                        loop_warn_budget += 1;
                        warn!(error = %err, "loop bootstrap incomplete");
                    }
                    cycle_had_error = true;
                    continue;
                }
            };

            let cache_key = pool_bundle_cache_key(loop_def);
            let fingerprint = loop_discovery_fingerprint(&self.store, loop_def);
            let discovered_keys_all: Vec<Pubkey> = match self
                .pool_bundle_cache
                .keys_if_fresh(&cache_key, fingerprint)
            {
                Some(keys) => keys,
                None => {
                    let discovery_started = Instant::now();
                    let discovered = match self.engine.discover_keys(loop_def, &bootstrap) {
                        Ok(discovered) => discovered,
                        Err(err) => {
                            if is_fatal_state_error(&err) {
                                warn!(error = %err, "state gap during key discovery; aborting cycle for full snapshot recovery");
                                self.store.mark_uncertain_external(format!(
                                    "state gap during account-key discovery: {err}"
                                ));
                                return Ok(true);
                            }
                            if is_incoherent_snapshot_error(&err) {
                                // Same deferral as the bootstrap stage:
                                // re-fetch this loop's bundle over HTTP
                                // in the deferred pass instead of
                                // skipping it with a warning flood.
                                Metrics::inc(&self.metrics.incoherent_refreshes_total);
                                for key in &bootstrap_keys {
                                    if pending_hydrate_set.insert(*key) {
                                        pending_hydrate.push(*key);
                                    }
                                }
                                let cache_key = pool_bundle_cache_key(loop_def);
                                let fingerprint = loop_discovery_fingerprint(&self.store, loop_def);
                                if let Some(cached_keys) = self
                                    .pool_bundle_cache
                                    .keys_if_fresh(&cache_key, fingerprint)
                                {
                                    for key in &cached_keys {
                                        if pending_hydrate_set.insert(*key) {
                                            pending_hydrate.push(*key);
                                        }
                                    }
                                }
                                deferred_loop_indices.push(loop_idx);
                                continue;
                            }
                            if loop_warn_budget < 5 {
                                loop_warn_budget += 1;
                                warn!(error = %err, "loop key discovery failed");
                            }
                            cycle_had_error = true;
                            continue;
                        }
                    };
                    Metrics::observe(&self.metrics.discovery_latency, discovery_started.elapsed());
                    for key in &discovered.required {
                        self.optional_keys.remove(key);
                    }
                    for key in &discovered.optional {
                        if !discovered.required.contains(key) {
                            self.optional_keys.insert(*key);
                        }
                    }
                    let mut all_keys = discovered.required;
                    all_keys.extend(discovered.optional);
                    self.pool_bundle_cache
                        .store(cache_key, all_keys.clone(), fingerprint);
                    self.register_loop_keys(loop_idx, &all_keys);
                    all_keys
                }
            };
            let mut has_fresh_keys = false;
            let mut has_missing_required_snapshots = false;
            for key in &discovered_keys_all {
                let is_tracked = self.is_tracked_key(key);
                let missing_from_store = self.store.get(key).is_none();
                let is_optional = self.optional_keys.contains(key);

                // A WebSocket subscription is only a future update stream; it
                // does not prove that the first account value reached the
                // AccountStore. Re-hydrate every missing required dependency
                // even when the key is already tracked/subscribed. Newly
                // discovered optional PDAs are also fetched once on admission.
                if missing_from_store && (!is_tracked || !is_optional) {
                    has_missing_required_snapshots |= !is_optional;
                    if pending_hydrate_set.insert(*key) {
                        pending_hydrate.push(*key);
                    }
                }
                if !is_tracked {
                    has_fresh_keys = true;
                    if pending_subscribe_set.insert(*key) {
                        pending_subscribe.push(*key);
                    }
                }
            }
            if has_fresh_keys || has_missing_required_snapshots {
                deferred_loop_indices.push(loop_idx);
                continue;
            }

            let account_derivation_started = Instant::now();
            let account_derivation_result = self.build_loop_accounts(loop_def, clock, wallet);
            Metrics::observe(
                &self.metrics.account_derivation_latency,
                account_derivation_started.elapsed(),
            );
            let accounts = match account_derivation_result {
                Ok(accounts) => Ok(accounts),
                Err(err) if is_incoherent_snapshot_error(&err) => {
                    Metrics::inc(&self.metrics.incoherent_refreshes_total);
                    if slot_skew_micro_batch_remaining > 0 {
                        let mut dep_keys: Vec<Pubkey> = bootstrap_keys
                            .iter()
                            .chain(discovered_keys_all.iter())
                            .copied()
                            .collect();
                        dep_keys.sort_unstable();
                        dep_keys.dedup();
                        let mut lagging =
                            self.store
                                .lagging_keys(&dep_keys, clock.slot, self.max_slot_skew);
                        if !lagging.is_empty() && lagging.len() <= slot_skew_micro_batch_remaining {
                            slot_skew_micro_batch_remaining -= lagging.len();
                            lagging.push(solana_sdk::sysvar::clock::ID);
                            let micro_started = Instant::now();
                            if self.apply_fetched_accounts(&lagging).is_ok() {
                                let fresh_clock = self.clock_from_store().unwrap_or(clock);
                                let micro_ms = micro_started.elapsed().as_millis() as u64;
                                if let Ok(recovered) =
                                    self.build_loop_accounts(loop_def, fresh_clock, wallet)
                                {
                                    info!(
                                        pool_a = %loop_def.pool_a,
                                        pool_b = %loop_def.pool_b,
                                        slot_skew_recovered_keys = lagging.len().saturating_sub(1),
                                        slot_skew_micro_batch_ms = micro_ms,
                                        "0ms slot-skew micro-batch recovered loop in current cycle"
                                    );
                                    clock = fresh_clock;
                                    ready_loops.push((loop_def.clone(), recovered.0));
                                    ready_receive_accounts.push(recovered.1);
                                    continue;
                                }
                            }
                        }
                    }
                    for key in bootstrap_keys.iter().chain(discovered_keys_all.iter()) {
                        if pending_hydrate_set.insert(*key) {
                            pending_hydrate.push(*key);
                        }
                    }
                    deferred_loop_indices.push(loop_idx);
                    continue;
                }
                Err(err) => Err(err),
            };
            match accounts {
                Ok((accounts, receive_accounts)) => {
                    ready_loops.push((loop_def.clone(), accounts));
                    ready_receive_accounts.push(receive_accounts);
                }
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        warn!(error = %err, "state gap during account derivation; aborting cycle for full snapshot recovery");
                        self.store.mark_uncertain_external(format!(
                            "state gap during account derivation: {err}"
                        ));
                        return Ok(true);
                    }
                    if loop_warn_budget < 5 {
                        loop_warn_budget += 1;
                        warn!(error = %err, "loop account derivation failed");
                    }
                    cycle_had_error = true;
                }
            }
        }

        if !pending_subscribe.is_empty() {
            // Bound one cycle's subscription burst: a 512-loop cold
            // discovery otherwise queues ~900 keys into a single call
            // that takes minutes of paced ACKs and destabilizes the
            // provider session before any quoting happens. Unadmitted
            // keys stay untracked and are retried next cycle through
            // the discovery cache.
            const DEFAULT_DISCOVERY_SUBSCRIBE_PER_CYCLE: usize = 256;
            let max_discovery_subscribe = std::env::var("BOT_DISCOVERY_SUBSCRIBE_BATCH")
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
                .map(|v| v.clamp(1, 1024))
                .unwrap_or(DEFAULT_DISCOVERY_SUBSCRIBE_PER_CYCLE);
            let subscribe_batch: Vec<Pubkey> = pending_subscribe
                .iter()
                .take(max_discovery_subscribe)
                .copied()
                .collect();
            if subscribe_batch.len() < pending_subscribe.len() {
                info!(
                    admitted = subscribe_batch.len(),
                    deferred = pending_subscribe.len() - subscribe_batch.len(),
                    "discovery subscription batch capped for this cycle; remainder deferred"
                );
            }
            let subscribe_started = Instant::now();
            match self.feed.subscribe(&subscribe_batch) {
                Ok(()) => {
                    info!(
                        count = subscribe_batch.len(),
                        subscribe_ms = subscribe_started.elapsed().as_millis() as u64,
                        "discovery WebSocket batch subscribed"
                    );
                    self.track_keys(&subscribe_batch);
                }
                Err(err)
                    if matches!(
                        err,
                        ArbError::Ingestion(arb_errors::IngestionError::Backpressure)
                    ) =>
                {
                    // Budget/limit deferral (deadline or shard capacity):
                    // keys subscribed before the cutoff stay subscribed
                    // inside the feed (retries filter them out); the
                    // remainder stays untracked and retries next cycle.
                    // Not an error.
                    info!(
                        error = %err,
                        count = subscribe_batch.len(),
                        "discovery subscription batch deferred by feed backpressure"
                    );
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        count = subscribe_batch.len(),
                        "failed to batch-subscribe to newly discovered accounts"
                    );
                    cycle_had_error = true;
                }
            }
        }

        if !pending_hydrate.is_empty() {
            if pending_hydrate_set.insert(solana_sdk::sysvar::clock::ID) {
                pending_hydrate.push(solana_sdk::sysvar::clock::ID);
            }
            for reserve in &self.flash_reserves {
                if reserve.mint == arb_strategy::costs::WSOL_MINT
                    && pending_hydrate_set.insert(reserve.key)
                {
                    pending_hydrate.push(reserve.key);
                }
            }
            let hydrate_started = Instant::now();
            match self.fetcher.fetch_accounts(&pending_hydrate) {
                Ok(snapshots) => {
                    let hydrate_ms = hydrate_started.elapsed().as_millis() as u64;
                    let mut hydrated_count = 0usize;
                    for snapshot in snapshots {
                        let update = AccountUpdate {
                            pubkey: snapshot.pubkey,
                            owner: snapshot.owner,
                            data: snapshot.data,
                            slot: snapshot.slot.0,
                            write_version: self
                                .write_version_counter
                                .fetch_add(1, Ordering::SeqCst)
                                + 1,
                            provider: snapshot.provider,
                            received_at_ns: snapshot.received_at_ns,
                        };
                        let pubkey = update.pubkey;
                        match self.store.apply(update) {
                            Ok(()) => hydrated_count += 1,
                            Err(err) => warn!(
                                pubkey = %pubkey,
                                error = %err,
                                "batch-hydrated account rejected by store; keeping existing snapshot"
                            ),
                        }
                    }
                    debug!(
                        requested = pending_hydrate.len(),
                        hydrated = hydrated_count,
                        hydrate_ms,
                        "batch-hydrated newly discovered loop dependencies"
                    );
                    if hydrated_count > 0 {
                        for loop_idx in &deferred_loop_indices {
                            if let Some(loop_def) = loops.get(*loop_idx) {
                                let cache_key = pool_bundle_cache_key(loop_def);
                                self.pool_bundle_cache.invalidate(&cache_key);
                            }
                        }
                        // Multi-wave hydration leaves the Clock sysvar
                        // behind the store head slot (each wave carries
                        // its own RPC context slot), which makes
                        // `bundle_live` reject every bundle and drops
                        // quoting onto the zero-skew fallback, where the
                        // wave spread rejects all deferred loops.
                        // Re-fetch the Clock alone, last, so its slot
                        // equals the head, and adopt it as cycle clock.
                        if let Err(err) =
                            self.apply_fetched_accounts(&[solana_sdk::sysvar::clock::ID])
                        {
                            warn!(
                                error = %err,
                                "clock refetch after hydration failed; keeping previous cycle clock"
                            );
                        }
                        if let Ok(fresh_clock) = self.clock_from_store() {
                            info!(
                                slot = fresh_clock.slot.0,
                                previous_slot = clock.slot.0,
                                "refreshed cycle clock after batch hydration"
                            );
                            clock = fresh_clock;
                        }
                    }
                    const MAX_DEFERRED_HTTP_REBUILDS_PER_CYCLE: usize = 16;
                    let mut http_rebuilds_used = 0usize;
                    for (deferred_pos, loop_idx) in deferred_loop_indices.into_iter().enumerate() {
                        if deferred_pos & 0x0f == 0 {
                            self.relieve_feed_pressure();
                        }
                        if !self.feed.is_healthy() {
                            self.store.mark_uncertain_external(
                                "WebSocket feed disconnected during deferred discovery",
                            );
                            return Ok(true);
                        }
                        let loop_def = &loops[loop_idx];
                        match self.build_loop_accounts(loop_def, clock, wallet) {
                            Ok((accounts, receive_accounts)) => {
                                ready_loops.push((loop_def.clone(), accounts));
                                ready_receive_accounts.push(receive_accounts);
                            }
                            Err(err) if is_incoherent_snapshot_error(&err) => {
                                if http_rebuilds_used >= MAX_DEFERRED_HTTP_REBUILDS_PER_CYCLE {
                                    // Per-cycle rebuild capacity bound:
                                    // remaining loops retry next cycle by
                                    // design. This is routine deferral,
                                    // not an engine fault — it must not
                                    // count toward consecutive failures.
                                    if loop_warn_budget < 5 {
                                        loop_warn_budget += 1;
                                        info!(
                                            used = http_rebuilds_used,
                                            "deferred HTTP rebuild budget exhausted; remaining loops retry next cycle"
                                        );
                                    }
                                    continue;
                                }
                                http_rebuilds_used += 1;
                                match self.rebuild_loop_accounts_from_http(loop_def, clock, wallet)
                                {
                                    Ok((accounts, receive_accounts)) => {
                                        ready_loops.push((loop_def.clone(), accounts));
                                        ready_receive_accounts.push(receive_accounts);
                                    }
                                    Err(retry_err) if is_incoherent_snapshot_error(&retry_err) => {
                                        // Still incoherent after one HTTP
                                        // rebuild: routine state churn at
                                        // 512-loop scale. Skip this cycle
                                        // (retried next cycle), count it,
                                        // and log capped at INFO — it must
                                        // not trip consecutive-failure
                                        // accounting.
                                        Metrics::inc(&self.metrics.incoherent_refreshes_total);
                                        if loop_warn_budget < 5 {
                                            loop_warn_budget += 1;
                                            info!(
                                                error = %retry_err,
                                                pool_a = %loop_def.pool_a,
                                                pool_b = %loop_def.pool_b,
                                                "skipping loop; snapshot remained incoherent after HTTP rebuild (retry next cycle)"
                                            );
                                        }
                                    }
                                    Err(retry_err) => {
                                        if loop_warn_budget < 5 {
                                            loop_warn_budget += 1;
                                            warn!(
                                                error = %retry_err,
                                                "deferred loop HTTP rebuild failed"
                                            );
                                        }
                                        cycle_had_error = true;
                                    }
                                }
                            }
                            Err(err) => {
                                if loop_warn_budget < 5 {
                                    loop_warn_budget += 1;
                                    warn!(error = %err, "deferred loop hydration incomplete");
                                }
                                cycle_had_error = true;
                            }
                        }
                    }
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        requested = pending_hydrate.len(),
                        "batch HTTP hydration of newly discovered accounts failed"
                    );
                    cycle_had_error = true;
                }
            }
        }

        // Deferred hydration/rebuilds may have advanced the store head;
        // evaluate against the freshest store clock, not the cycle-start
        // snapshot, so quote slots and staleness checks use live state.
        if let Ok(fresh_clock) = self.clock_from_store() {
            clock = fresh_clock;
        }

        if !self.feed.is_healthy() {
            self.store
                .mark_uncertain_external("WebSocket feed disconnected before evaluation");
            return Ok(true);
        }

        // Validate all two-leg wallet ATAs with one bounded batch RPC.
        // Existing accounts must match wallet/mint/program and be initialized;
        // missing accounts receive idempotent setup instructions in the same tx.
        if !ready_receive_accounts.is_empty() {
            let mut required_keys: Vec<Pubkey> = ready_receive_accounts
                .iter()
                .flatten()
                .map(|(ata, _, _)| *ata)
                .collect();
            required_keys.sort_unstable();
            required_keys.dedup();
            match self.fetcher.fetch_accounts(&required_keys) {
                Ok(snapshots) => {
                    let by_key: std::collections::HashMap<Pubkey, arb_types::AccountSnapshot> =
                        snapshots
                            .into_iter()
                            .map(|snapshot| (snapshot.pubkey, snapshot))
                            .collect();
                    let mut verified_loops = Vec::with_capacity(ready_loops.len());
                    for ((loop_def, mut accounts), expected) in
                        ready_loops.drain(..).zip(ready_receive_accounts.drain(..))
                    {
                        match validate_wallet_token_account_set(wallet, &expected, &by_key) {
                            Ok((ata_setup_instructions, temporary_token_accounts)) => {
                                self.ata_inventory.observe_snapshots(&expected, &by_key);
                                // Wallet must fund any genuinely missing ATA
                                // creations (rent-exempt lamports). This is
                                // an execution-readiness gate, not a profit
                                // deduction: route selection already happened
                                // rent-free upstream.
                                if let Err(error) = self
                                    .ata_inventory
                                    .ensure_setup_funded(&ata_setup_instructions)
                                {
                                    warn!(
                                        pool_a = %loop_def.pool_a,
                                        pool_b = %loop_def.pool_b,
                                        error = %error,
                                        "loop rejected before execution: wallet cannot fund missing ATA creation"
                                    );
                                    cycle_had_error = true;
                                    continue;
                                }
                                accounts.ata_setup_instructions = ata_setup_instructions;
                                accounts.temporary_token_accounts = temporary_token_accounts;
                                verified_loops.push((loop_def, accounts));
                            }
                            Err(err) => {
                                warn!(
                                    pool_a = %loop_def.pool_a,
                                    pool_b = %loop_def.pool_b,
                                    error = %err,
                                    "loop rejected before quote: required receiving ATA is unavailable or invalid"
                                );
                                cycle_had_error = true;
                            }
                        }
                    }
                    ready_loops = verified_loops;
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        requested = required_keys.len(),
                        "failed to batch-check loop receiving token accounts; cycle skipped"
                    );
                    self.mark_all_loops_dirty();
                    return Ok(true);
                }
            }
        }

        let ready_count = ready_loops.len();
        self.engine.reset_discovery_funnel();
        self.engine.funnel.loops_ready.store(
            u64::try_from(ready_count).unwrap_or(0),
            std::sync::atomic::Ordering::Relaxed,
        );
        let eval_results: Vec<(ArbLoop, ArbResult<RunOnceResult>, Duration)> = if self
            .live_submit_budget
            .is_bounded()
        {
            // A finite budget must not evaluate loops in parallel: each
            // worker could sign before the first result is observed.
            self.execute_loops_until_budget(ready_loops, clock, &blockhash, block_height)
        } else if self.eval_parallelism > 1 && ready_loops.len() > 1 {
            let mut collected = Vec::with_capacity(ready_loops.len());
            for chunk in ready_loops.chunks(self.eval_parallelism) {
                let chunk_out = std::thread::scope(|scope| {
                    let handles: Vec<_> = chunk
                        .iter()
                        .map(|(loop_def, accounts)| {
                            scope.spawn(|| {
                                let started = Instant::now();
                                let res = self.engine.run_once(
                                    loop_def,
                                    clock,
                                    accounts,
                                    &blockhash,
                                    block_height,
                                );
                                (loop_def.clone(), res, started.elapsed())
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| {
                            h.join().unwrap_or_else(|_| {
                                (
                                    chunk[0].0.clone(),
                                    Err(ArbError::Executor("parallel eval worker panicked".into())),
                                    Duration::ZERO,
                                )
                            })
                        })
                        .collect::<Vec<_>>()
                });
                collected.extend(chunk_out);
            }
            collected
        } else {
            ready_loops
                .into_iter()
                .map(|(loop_def, accounts)| {
                    let started = Instant::now();
                    let res =
                        self.engine
                            .run_once(&loop_def, clock, &accounts, &blockhash, block_height);
                    (loop_def, res, started.elapsed())
                })
                .collect()
        };

        for (loop_def, evaluation_result, elapsed) in eval_results {
            Metrics::observe(&self.metrics.evaluation_execution_latency, elapsed);
            Metrics::observe(&self.metrics.quote_size_latency, elapsed);
            if let Err(err) = &evaluation_result {
                if is_incoherent_snapshot_error(err) {
                    Metrics::inc(&self.metrics.incoherent_refreshes_total);
                    warn!(
                        error = %err,
                        pool_a = %loop_def.pool_a,
                        pool_b = %loop_def.pool_b,
                        "skipping loop; incoherent snapshot during evaluation"
                    );
                    cycle_had_error = true;
                    continue;
                }
            }
            match evaluation_result {
                Ok(run) => {
                    let dex_a = self.pool_dex_name(&loop_def.pool_a);
                    let dex_b = self.pool_dex_name(&loop_def.pool_b);
                    let bd = &run.discovery.breakdown;
                    if bd.priority_fee_lamports > 0 {
                        Metrics::set(
                            &self.metrics.priority_fee_lamports,
                            bd.priority_fee_lamports.saturating_add(bd.tip_lamports),
                        );
                    }
                    if matches!(
                        run.discovery.stage,
                        arb_types::OpportunityStage::ProfitCalculated
                            | arb_types::OpportunityStage::Profitable
                            | arb_types::OpportunityStage::RiskApproved
                            | arb_types::OpportunityStage::ExecutionEligible
                            | arb_types::OpportunityStage::SimulationValidated
                            | arb_types::OpportunityStage::SubmissionAuthorized
                    ) {
                        // A calculated zero is real data and must overwrite the
                        // previous sample. Stages before profit calculation are
                        // not reported as a fabricated zero.
                        Metrics::set_i64(
                            &self.metrics.net_profit_raw,
                            saturating_i128_to_i64(bd.net_profit_raw),
                        );
                        let is_better = best_calculated_profit
                            .is_none_or(|(best_net, _, _)| bd.net_profit_raw > best_net);
                        if is_better {
                            best_calculated_profit =
                                Some((bd.net_profit_raw, bd.gross_profit_raw, loop_def.loan_mint));
                        }
                    }
                    let market = self.live_loop_market_context(&loop_def, clock);
                    if let Ok(mut tg) = self.telegram.lock() {
                        if let Some(report) = &run.report {
                            let (signature, bundle_id, units_consumed, failure_reason, outcome_str) =
                                outcome_execution_details(&report.outcome);
                            tg.record(crate::telegram::OpportunitySummary {
                                route_kind: "2-Leg".to_string(),
                                dex_a,
                                dex_b,
                                pool_a: loop_def.pool_a.to_string(),
                                pool_b: loop_def.pool_b.to_string(),
                                hops_summary: None,
                                hop_quote_summary: None,
                                loan_mint: loop_def.loan_mint.to_string(),
                                other_mint: market.other_mint,
                                loan_decimals: market.loan_decimals,
                                other_decimals: market.other_decimals,
                                pool_a_price: market.pool_a_price,
                                pool_b_price: market.pool_b_price,
                                price_unit: market.price_unit,
                                spread_bps: market.spread_bps,
                                probe_amount_in: None,
                                probe_swap1_out: None,
                                probe_swap2_out: None,
                                borrow_amount: report.loan_amount,
                                flash_fee: Some(report.flash_fee_raw),
                                total_repayment_raw: Some(report.total_repayment_raw),
                                swap1_output: Some(bd.swap1_output),
                                swap1_fee: Some(bd.swap1_fee),
                                swap2_output: Some(bd.swap2_output),
                                swap2_fee: Some(bd.swap2_fee),
                                gross_profit_raw: Some(report.gross_profit_raw),
                                net_profit_raw: Some(report.net_profit_raw),
                                min_required_profit_raw: report.min_required_profit_raw,
                                network_fee_lamports: bd.network_fee_lamports,
                                priority_fee_lamports: report.priority_fee_lamports,
                                tip_lamports: report.tip_lamports,
                                expected_p_land_bps: Some(report.expected_p_land_bps),
                                measured_cu_limit: Some(report.measured_cu_limit),
                                units_consumed,
                                quote_slot: Some(bd.quote_slot),
                                signature,
                                bundle_id,
                                stage: format!("{:?}", run.discovery.stage),
                                decision: bd.decision.clone(),
                                outcome: outcome_str,
                                failure_reason,
                            });
                        } else {
                            tg.record(discovery_telegram_summary(
                                &loop_def, &run, &dex_a, &dex_b, market,
                            ));
                        }
                    }
                    let Some(report) = run.report else {
                        debug!(
                            pool_a = %loop_def.pool_a,
                            pool_b = %loop_def.pool_b,
                            loan_mint = %loop_def.loan_mint,
                            gross_profit_raw = bd.gross_profit_raw,
                            net_profit_raw = bd.net_profit_raw,
                            stage = ?run.discovery.stage,
                            decision = %run.discovery.breakdown.decision,
                            rejection_reason = ?run.discovery.breakdown.rejection_reason,
                            "loop evaluated without execution"
                        );
                        continue;
                    };
                    log_cycle_report(&report, &self.audit);
                    Metrics::inc(&self.metrics.opportunities);
                    Metrics::inc(&self.metrics.simulations_ok);
                    Metrics::set(
                        &self.metrics.priority_fee_lamports,
                        report
                            .priority_fee_lamports
                            .saturating_add(report.tip_lamports),
                    );
                    Metrics::set_i64(
                        &self.metrics.net_profit_raw,
                        saturating_i128_to_i64(report.net_profit_raw),
                    );
                    Metrics::observe(
                        &self.metrics.compose_simulate_latency,
                        std::time::Duration::from_nanos(report.compose_simulate_elapsed_ns),
                    );
                    if matches!(
                        &report.outcome,
                        arb_executor::ExecutionOutcome::Submitted { .. }
                            | arb_executor::ExecutionOutcome::BundleSubmitted { .. }
                    ) {
                        Metrics::observe(
                            &self.metrics.sign_send_latency,
                            std::time::Duration::from_nanos(report.sign_send_elapsed_ns),
                        );
                    }
                    self.queue_pending(&report)?;
                }
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        warn!(error = %err, "state gap during evaluation; aborting cycle for full snapshot recovery");
                        self.store.mark_uncertain_external(format!(
                            "state gap during opportunity evaluation: {err}"
                        ));
                        return Ok(true);
                    }
                    match &err {
                        ArbError::Risk(_) => Metrics::inc(&self.metrics.risk_rejections),
                        ArbError::Simulation(_) => Metrics::inc(&self.metrics.simulations_failed),
                        _ => Metrics::inc(&self.metrics.plans_rejected),
                    }
                    let dex_a = self.pool_dex_name(&loop_def.pool_a);
                    let dex_b = self.pool_dex_name(&loop_def.pool_b);
                    let market = self.live_loop_market_context(&loop_def, clock);
                    self.record_cycle_error_alert(
                        "2-Leg",
                        dex_a.clone(),
                        dex_b.clone(),
                        loop_def.pool_a.to_string(),
                        loop_def.pool_b.to_string(),
                        loop_def.loan_mint.to_string(),
                        market,
                        "ExecutionRejected",
                        clock.slot.0,
                        err.to_string(),
                    );
                    let classified = arb_errors::classify_rejection_text(&err.to_string());
                    if is_routine_rejection(&err, &classified) {
                        info!(
                            dex_a,
                            dex_b,
                            pool_a = %loop_def.pool_a,
                            pool_b = %loop_def.pool_b,
                            loan_mint = %loop_def.loan_mint,
                            slot = clock.slot.0,
                            stage = classified.stage.as_str(),
                            code = classified.code,
                            error = %err,
                            "loop cycle rejected (routine)"
                        );
                    } else {
                        warn!(
                            dex_a,
                            dex_b,
                            pool_a = %loop_def.pool_a,
                            pool_b = %loop_def.pool_b,
                            loan_mint = %loop_def.loan_mint,
                            slot = clock.slot.0,
                            stage = classified.stage.as_str(),
                            code = classified.code,
                            error = %err,
                            "loop cycle rejected"
                        );
                        cycle_had_error = true;
                    }
                }
            }
        }

        let funnel = self.engine.funnel_snapshot();
        let (marginal_pass, exact_priced, above_min_profit) = self.engine.discovery_funnel();
        info!(
            loops = self.loops.len(),
            ready = funnel.loops_ready,
            state_valid = funnel.state_valid,
            marginal_pass,
            marginal_reject = funnel.marginal_reject,
            exact_priced,
            candidate_quotes_evaluated = funnel.candidate_quotes_evaluated,
            candidate_quotes_failed = funnel.candidate_quotes_failed,
            sizing_infeasible = funnel.sizing_infeasible,
            quote_failed = funnel.quote_failed,
            profit_calculated = funnel.profit_calculated,
            above_min_profit,
            risk_pass = funnel.risk_pass,
            risk_reject = funnel.risk_reject,
            execution_eligible = funnel.execution_eligible,
            execution_unavailable = funnel.execution_unavailable,
            min_net_profit_raw = self.risk.min_net_profit_raw,
            best_net_profit_raw = best_calculated_profit.map(|(net, _, _)| net),
            best_gross_profit_raw = best_calculated_profit.map(|(_, gross, _)| gross),
            best_loan_mint = ?best_calculated_profit.map(|(_, _, mint)| mint.to_string()),
            "discovery funnel"
        );
        self.log_ws_tick_summary();

        if !self.feed.is_healthy() {
            self.store
                .mark_uncertain_external("WebSocket feed disconnected before multi-hop evaluation");
            return Ok(true);
        }

        if !self.live_submit_budget.allows_execution() {
            info!("skipping multi-hop execution because the live submit budget is exhausted");
        } else {
            match self.run_multi_hop_stage(&loops, clock, wallet, &blockhash, block_height) {
                Ok(false) => {}
                Ok(true) => cycle_had_error = true,
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        warn!(error = %err, "state gap during multi-hop evaluation; aborting cycle for full snapshot recovery");
                        self.store.mark_uncertain_external(format!(
                            "state gap during multi-hop evaluation: {err}"
                        ));
                        return Ok(true);
                    }
                    match &err {
                        ArbError::Risk(_) => Metrics::inc(&self.metrics.risk_rejections),
                        ArbError::Simulation(_) => Metrics::inc(&self.metrics.simulations_failed),
                        _ => Metrics::inc(&self.metrics.plans_rejected),
                    }
                    self.record_cycle_error_alert(
                        "Multi-Hop",
                        "Multi-Hop".to_string(),
                        "Route".to_string(),
                        "multi-hop".to_string(),
                        "multi-hop".to_string(),
                        String::new(),
                        LiveLoopMarketContext::default(),
                        "MultiHopRejected",
                        clock.slot.0,
                        err.to_string(),
                    );
                    let classified = arb_errors::classify_rejection_text(&err.to_string());
                    warn!(
                        slot = clock.slot.0,
                        stage = classified.stage.as_str(),
                        code = classified.code,
                        error = %err,
                        "multi-hop cycle rejected"
                    );
                    cycle_had_error = true;
                }
            }
        }

        if self.engine.strategy.reconcile_every_n_cycles > 0 {
            self.cycles_since_reconcile = self.cycles_since_reconcile.saturating_add(1);
            if self.cycles_since_reconcile >= self.engine.strategy.reconcile_every_n_cycles {
                self.cycles_since_reconcile = 0;
                let reconciliation_started = Instant::now();
                let reconciliation_result = self.reconcile_once();
                Metrics::observe(
                    &self.metrics.reconciliation_latency,
                    reconciliation_started.elapsed(),
                );
                match reconciliation_result {
                    Ok(true) => {
                        self.consecutive_reconcile_divergences = 0;
                    }
                    Ok(false) => {
                        self.consecutive_reconcile_divergences =
                            self.consecutive_reconcile_divergences.saturating_add(1);
                        if self.consecutive_reconcile_divergences >= 3 {
                            warn!(
                                consecutive = self.consecutive_reconcile_divergences,
                                "repeated finalized state reconciliation divergence; cycle continues"
                            );
                        }
                        cycle_had_error = true;
                    }
                    Err(err) => {
                        warn!(error = %err, "finalized reconciliation failed; cycle continues");
                        cycle_had_error = true;
                    }
                }
            }
        }

        self.refresh_live_prices(&loops, clock);
        if let Ok(mut tg) = self.telegram.lock() {
            tg.maybe_flush();
        }

        Ok(cycle_had_error)
    }

    /// Discard queued feed events while a cycle is quoting. Applying them
    /// mid-cycle can mark a fork. Leaving them queued overflows the feed
    /// before the marginal filter runs.
    fn relieve_feed_pressure(&mut self) {
        loop {
            match self
                .feed
                .next_events(Duration::ZERO, self.max_feed_events_per_tick.max(1))
            {
                Ok(events) if events.is_empty() => break,
                Ok(_) => {}
                Err(err) => {
                    debug!(error = %err, "feed pressure drain stopped");
                    break;
                }
            }
        }
    }

    /// Fetches every retained subscription through confirmed HTTP RPC and
    /// atomically replaces the store before live quoting resumes.
    pub(crate) fn rebuild_snapshot(&mut self) -> ArbResult<()> {
        // Keep clock and all recovery accounts on one selected HTTP provider;
        // the registry fails over the whole bundle rather than mixing providers.
        let (_clock, snapshots) = self.fetcher.fetch_clock_and_accounts(&self.tracked_keys)?;
        let returned: std::collections::HashSet<Pubkey> =
            snapshots.iter().map(|snapshot| snapshot.pubkey).collect();
        let missing: Vec<Pubkey> = self
            .tracked_keys
            .iter()
            .filter(|key| !returned.contains(key) && !self.optional_keys.contains(key))
            .copied()
            .collect();
        if !missing.is_empty() {
            // The selected provider returned no account for these
            // tracked keys. Derived PDAs that were never initialized
            // (bitmap extensions, support mints, tick/bin arrays
            // outside the initialized range) can enter the tracked
            // set via hydration batches and would otherwise make
            // every rebuild fail forever. Untrack RPC-confirmed
            // nonexistent keys (rediscovery re-adds real accounts
            // next cycle) and let the rebuild proceed.
            let missing_set: std::collections::HashSet<Pubkey> = missing.iter().copied().collect();
            warn!(
                missing = missing.len(),
                accounts = %missing
                    .iter()
                    .take(8)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                "tracked accounts do not exist on-chain (RPC returned none); untracking them so snapshot rebuild can proceed"
            );
            self.tracked_keys.retain(|key| !missing_set.contains(key));
            self.tracked_key_set
                .retain(|key| !missing_set.contains(key));
            self.optional_keys.retain(|key| !missing_set.contains(key));
            if let Err(err) = self.feed.unsubscribe(&missing) {
                warn!(
                    error = %err,
                    "failed to unsubscribe nonexistent tracked accounts; worker will drop them on reconnect"
                );
            }
        }

        let updates = snapshots
            .into_iter()
            .map(|snapshot| AccountUpdate {
                pubkey: snapshot.pubkey,
                owner: snapshot.owner,
                data: snapshot.data,
                slot: snapshot.slot.0,
                write_version: self.write_version_counter.fetch_add(1, Ordering::SeqCst) + 1,
                provider: snapshot.provider,
                received_at_ns: snapshot.received_at_ns,
            })
            .collect();
        self.store.replace_all(updates)?;
        Ok(())
    }

    /// Every cycle-step failure is reported and the process keeps running.
    fn classify_cycle_error(&self, err: ArbError) -> ArbResult<bool> {
        warn!(error = %err, "cycle step failed; continuing");
        Ok(true)
    }

    /// Build candidate topology from the full ranked inventory when available.
    /// Inventory metadata only contributes edges; every candidate is later
    /// checked against actual account state before dependency discovery/quoting.
    fn build_route_graph(&self, loops: &[ArbLoop], clock: ClockContext) -> ArbResult<RouteGraph> {
        if !self.pool_universe.is_empty() {
            return Ok(route_graph_from_inventory(&self.pool_universe));
        }

        let mut graph = RouteGraph::new();
        // Backward-compatible path for hand-written loop configurations that
        // do not provide a discovery inventory.
        let mut pools: Vec<Pubkey> = Vec::new();
        for loop_def in loops {
            pools.push(loop_def.pool_a);
            pools.push(loop_def.pool_b);
        }
        pools.sort_unstable();
        pools.dedup();
        for pool in pools {
            let view = self.engine.bundle_keys(&[pool], &[], clock)?;
            if let Err(err) = graph.add_pool_from_view(pool, self.engine.dex.as_ref(), &view) {
                warn!(error = %err, pool = %pool, "pool excluded from multi-hop graph");
            }
        }
        Ok(graph)
    }

    fn multi_hop_bootstrap_keys(route: &MultiHopRoute) -> Vec<Pubkey> {
        let mut keys = vec![route.flash_reserve, route.loan_mint];
        for hop in &route.hops {
            keys.push(hop.pool);
            keys.push(hop.direction.input_mint);
            keys.push(hop.direction.output_mint);
        }
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    /// Resolve one metadata route against the actual pool state. The inventory
    /// cannot override the adapter's decoded mint pair or swap direction.
    fn route_matches_snapshot(
        &self,
        route: &MultiHopRoute,
        view: &arb_types::SnapshotView,
    ) -> bool {
        route.hops.iter().all(|hop| {
            let pair = match self.engine.dex.pool_mints(&hop.pool, view) {
                Ok(pair) => pair,
                Err(_) => return false,
            };
            let (input, output) = match hop.direction.swap_for_y {
                arb_types::SwapForY::X_TO_Y => (pair.x, pair.y),
                arb_types::SwapForY::Y_TO_X => (pair.y, pair.x),
            };
            input == hop.direction.input_mint && output == hop.direction.output_mint
        })
    }

    /// Evict only temporary subscriptions that have not been used for a full
    /// route-scan window. Configured loops, Clock, and primary oracle reserves
    /// are protected from eviction.
    fn admit_multi_hop_subscriptions(
        &mut self,
        requested: Vec<Pubkey>,
        active_route_keys: &std::collections::HashSet<Pubkey>,
        cycle: u64,
    ) -> Vec<Pubkey> {
        let maximum = self.feed.max_account_subscriptions();
        let current = self.feed.account_subscription_count();
        let new_requested = requested
            .iter()
            .filter(|key| !self.feed.is_subscribed(key))
            .count();
        let projected = current.saturating_add(new_requested);
        let needed = projected.saturating_sub(maximum);

        if needed > 0 {
            let subscribed_keys: std::collections::HashSet<Pubkey> = self
                .subscription_last_used_cycle
                .keys()
                .filter(|key| self.feed.is_subscribed(key))
                .copied()
                .collect();
            let candidates = expired_multi_hop_subscription_candidates(
                &self.protected_subscription_keys,
                active_route_keys,
                &subscribed_keys,
                &self.subscription_last_used_cycle,
                cycle,
                MULTI_HOP_SUBSCRIPTION_LEASE_CYCLES,
            );

            let evictions: Vec<Pubkey> = candidates
                .into_iter()
                .take(needed)
                .map(|(_, key)| key)
                .collect();
            if !evictions.is_empty() {
                let requested_evictions = evictions.len();
                let unsubscribe_result = self.feed.unsubscribe(&evictions);
                let actually_evicted: Vec<Pubkey> = evictions
                    .into_iter()
                    .filter(|key| !self.feed.is_subscribed(key))
                    .collect();
                if !actually_evicted.is_empty() {
                    let evicted_set: std::collections::HashSet<Pubkey> =
                        actually_evicted.iter().copied().collect();
                    self.untrack_keys(&evicted_set);
                    self.subscription_last_used_cycle
                        .retain(|key, _| !evicted_set.contains(key));
                    self.store.remove_many(&actually_evicted);
                    debug!(
                        evicted = actually_evicted.len(),
                        active_route_keys = active_route_keys.len(),
                        tracked_accounts = self.tracked_keys.len(),
                        "expired multi-hop account subscriptions recycled"
                    );
                }
                if let Err(err) = unsubscribe_result {
                    warn!(
                        error = %err,
                        requested_evictions,
                        "some expired WebSocket subscriptions could not be released"
                    );
                }
            }
        }

        let available = maximum.saturating_sub(self.feed.account_subscription_count());
        let mut accepted = Vec::with_capacity(requested.len().min(available));
        let mut new_count = 0usize;
        let mut deferred = 0usize;
        for key in requested {
            if self.feed.is_subscribed(&key) {
                accepted.push(key);
            } else if new_count < available {
                accepted.push(key);
                new_count += 1;
            } else {
                deferred += 1;
            }
        }
        if deferred > 0 {
            warn!(
                deferred,
                available,
                tracked_accounts = self.feed.account_subscription_count(),
                maximum,
                "multi-hop hydration deferred keys until a temporary subscription lease expires"
            );
        }
        accepted
    }

    /// Hydrate route dependencies with bounded HTTP batches before falling
    /// back to WebSocket subscriptions. Each batch is capped at Solana's
    /// getMultipleAccounts limit and is applied atomically; a route is ready
    /// only after a fresh coherent bundle and dependency fixpoint.
    fn hydrate_multi_hop_routes(
        &mut self,
        routes: &[MultiHopRoute],
        mut clock: ClockContext,
    ) -> Vec<MultiHopRoute> {
        if routes.is_empty() {
            return Vec::new();
        }

        self.multi_hop_cycle_count = self.multi_hop_cycle_count.saturating_add(1);
        let cycle = self.multi_hop_cycle_count;
        // The stage clock was captured before two-leg evaluation; adopt
        // the freshest store clock so downstream freshness checks and
        // bundle views use live state.
        if let Ok(fresh_clock) = self.clock_from_store() {
            clock = fresh_clock;
        }
        let mut active_route_keys = std::collections::HashSet::new();
        let scan_count = routes.len().min(multi_hop_scan_per_cycle());
        let start = self.multi_hop_route_cursor % routes.len();
        let route_indices: Vec<usize> = (0..scan_count)
            .map(|offset| (start + offset) % routes.len())
            .collect();
        let scanned_routes = route_indices.len();

        let mut required_subscriptions = std::collections::BTreeSet::new();
        let mut optional_subscriptions = std::collections::BTreeSet::new();
        let mut attempted_http_keys = std::collections::HashSet::new();
        let mut ready = Vec::with_capacity(MAX_MULTI_HOP_READY_PER_CYCLE);
        let max_rounds = self
            .engine
            .strategy
            .max_discovery_rounds
            .clamp(1, MAX_MULTI_HOP_DEPENDENCY_ROUNDS);

        let mut dependency_rounds = 0usize;
        let mut http_batches = 0usize;
        let mut http_keys_requested = 0usize;
        let mut http_accounts_returned = 0usize;
        let mut http_accounts_missing = 0usize;
        let mut http_fetch_errors = 0usize;
        let mut http_apply_errors = 0usize;
        let mut bootstrap_missing_routes = 0usize;
        let mut snapshot_rejects = 0usize;
        let mut route_mismatches = 0usize;
        let mut discovery_errors = 0usize;
        let mut dependency_non_convergence = 0usize;

        for hydration_round in 0..=max_rounds {
            dependency_rounds = dependency_rounds.saturating_add(1);
            let mut missing_required_this_round = std::collections::BTreeSet::new();
            let mut missing_optional_this_round = std::collections::BTreeSet::new();
            let mut round_ready = Vec::with_capacity(MAX_MULTI_HOP_READY_PER_CYCLE);

            for route_index in &route_indices {
                let Some(route) = routes.get(*route_index) else {
                    continue;
                };
                let bootstrap_keys = Self::multi_hop_bootstrap_keys(route);
                for key in &bootstrap_keys {
                    if self.feed.is_subscribed(key) {
                        active_route_keys.insert(*key);
                        self.subscription_last_used_cycle.insert(*key, cycle);
                    }
                }
                let missing_bootstrap: Vec<Pubkey> = bootstrap_keys
                    .iter()
                    .filter(|key| self.store.get(key).is_none())
                    .copied()
                    .collect();
                if !missing_bootstrap.is_empty() {
                    bootstrap_missing_routes = bootstrap_missing_routes.saturating_add(1);
                    missing_required_this_round.extend(missing_bootstrap);
                    required_subscriptions.extend(
                        bootstrap_keys
                            .iter()
                            .copied()
                            .filter(|key| !self.is_tracked_key(key)),
                    );
                    continue;
                }

                let bootstrap_view = match self.engine.bundle_keys(&bootstrap_keys, &[], clock) {
                    Ok(view) => view,
                    Err(err) => {
                        snapshot_rejects = snapshot_rejects.saturating_add(1);
                        let err_text = err.to_string();
                        let classified = arb_errors::classify_rejection_text(&err_text);
                        if snapshot_rejects <= 5 {
                            // Stale/incoherent bootstrap state is an
                            // expected transient while rotating route
                            // slices: the branch below re-fetches the
                            // whole bootstrap set this same hydrate call.
                            if classified.code == "stale_or_incoherent_state" {
                                info!(
                                    loan_mint = %route.loan_mint,
                                    flash_reserve = %route.flash_reserve,
                                    hops = route.hops.len(),
                                    stage = classified.stage.as_str(),
                                    code = classified.code,
                                    error = %err,
                                    "multi-hop bootstrap snapshot deferred for HTTP refetch"
                                );
                            } else {
                                warn!(
                                    loan_mint = %route.loan_mint,
                                    flash_reserve = %route.flash_reserve,
                                    hops = route.hops.len(),
                                    stage = classified.stage.as_str(),
                                    code = classified.code,
                                    error = %err,
                                    "multi-hop bootstrap snapshot rejected"
                                );
                            }
                        }
                        if classified.code == "stale_or_incoherent_state" {
                            // Existing cached keys are separated across slots; re-fetch the
                            // entire bootstrap set together in one HTTP batch so it can
                            // converge to a coherent snapshot instead of staying stuck.
                            missing_required_this_round.extend(bootstrap_keys.iter().copied());
                        }
                        required_subscriptions.extend(
                            bootstrap_keys
                                .iter()
                                .copied()
                                .filter(|key| !self.is_tracked_key(key)),
                        );
                        continue;
                    }
                };
                if !self.route_matches_snapshot(route, &bootstrap_view) {
                    route_mismatches = route_mismatches.saturating_add(1);
                    continue;
                }

                let mut discovered = match self.engine.discover_route_keys(route, &bootstrap_view) {
                    Ok(keys) => keys,
                    Err(err) => {
                        discovery_errors = discovery_errors.saturating_add(1);
                        if discovery_errors <= 5 {
                            let classified = arb_errors::classify_rejection_text(&err.to_string());
                            if classified.code == "insufficient_bin_array_coverage" {
                                info!(
                                    loan_mint = %route.loan_mint,
                                    flash_reserve = %route.flash_reserve,
                                    hops = route.hops.len(),
                                    stage = classified.stage.as_str(),
                                    code = classified.code,
                                    error = %err,
                                    "multi-hop route key discovery skipped (pool has no bin-array liquidity in range)"
                                );
                            } else {
                                warn!(
                                    loan_mint = %route.loan_mint,
                                    flash_reserve = %route.flash_reserve,
                                    hops = route.hops.len(),
                                    stage = classified.stage.as_str(),
                                    code = classified.code,
                                    error = %err,
                                    "multi-hop route key discovery failed"
                                );
                            }
                        }
                        continue;
                    }
                };
                for key in discovered.required.iter().chain(discovered.optional.iter()) {
                    if self.feed.is_subscribed(key) {
                        active_route_keys.insert(*key);
                        self.subscription_last_used_cycle.insert(*key, cycle);
                    }
                }

                let mut converged = false;
                let mut waiting_on_required_accounts = false;
                for _ in 0..max_rounds {
                    let missing_required: Vec<Pubkey> = discovered
                        .required
                        .iter()
                        .filter(|key| self.store.get(key).is_none())
                        .copied()
                        .collect();
                    missing_required_this_round.extend(missing_required.iter().copied());

                    let missing_optional: Vec<Pubkey> = discovered
                        .optional
                        .iter()
                        .filter(|key| self.store.get(key).is_none())
                        .copied()
                        .collect();
                    missing_optional_this_round.extend(missing_optional.iter().copied());

                    if !missing_required.is_empty() {
                        waiting_on_required_accounts = true;
                        break;
                    }

                    // Optional accounts the quote walk may require (e.g.
                    // CLMM tick arrays) must be fetched before the route
                    // can converge; ones already attempted this cycle and
                    // absent on-chain stay genuinely optional. Without
                    // this gate routes converged with missing tick arrays
                    // and every sizing quote failed on a missing snapshot.
                    if missing_optional
                        .iter()
                        .any(|key| !attempted_http_keys.contains(key))
                    {
                        waiting_on_required_accounts = true;
                        break;
                    }

                    for key in discovered.required.iter().chain(discovered.optional.iter()) {
                        if self.feed.is_subscribed(key) {
                            active_route_keys.insert(*key);
                            self.subscription_last_used_cycle.insert(*key, cycle);
                        }
                    }

                    let mut view_keys = bootstrap_keys.clone();
                    view_keys.extend(discovered.required.iter().copied());
                    view_keys.extend(
                        discovered
                            .optional
                            .iter()
                            .filter(|key| self.store.get(key).is_some())
                            .copied(),
                    );
                    view_keys.sort_unstable();
                    view_keys.dedup();

                    let next_view = match self.engine.bundle_keys(&view_keys, &[], clock) {
                        Ok(view) => view,
                        Err(err) => {
                            snapshot_rejects = snapshot_rejects.saturating_add(1);
                            if snapshot_rejects <= 5 {
                                let classified =
                                    arb_errors::classify_rejection_text(&err.to_string());
                                if classified.code == "stale_or_incoherent_state" {
                                    info!(
                                        loan_mint = %route.loan_mint,
                                        flash_reserve = %route.flash_reserve,
                                        hops = route.hops.len(),
                                        stage = classified.stage.as_str(),
                                        code = classified.code,
                                        error = %err,
                                        "multi-hop converged snapshot deferred for refetch"
                                    );
                                } else {
                                    warn!(
                                        loan_mint = %route.loan_mint,
                                        flash_reserve = %route.flash_reserve,
                                        hops = route.hops.len(),
                                        stage = classified.stage.as_str(),
                                        code = classified.code,
                                        error = %err,
                                        "multi-hop converged snapshot rejected"
                                    );
                                }
                            }
                            break;
                        }
                    };
                    let next_discovered = match self.engine.discover_route_keys(route, &next_view) {
                        Ok(keys) => keys,
                        Err(err) => {
                            discovery_errors = discovery_errors.saturating_add(1);
                            if discovery_errors <= 5 {
                                let classified =
                                    arb_errors::classify_rejection_text(&err.to_string());
                                warn!(
                                    loan_mint = %route.loan_mint,
                                    flash_reserve = %route.flash_reserve,
                                    hops = route.hops.len(),
                                    stage = classified.stage.as_str(),
                                    code = classified.code,
                                    error = %err,
                                    "multi-hop converged key discovery failed"
                                );
                            }
                            break;
                        }
                    };
                    if next_discovered == discovered {
                        converged = true;
                        break;
                    }
                    discovered = next_discovered;
                }

                if converged {
                    if round_ready.len() < MAX_MULTI_HOP_READY_PER_CYCLE {
                        round_ready.push(route.clone());
                    }
                } else if !waiting_on_required_accounts {
                    dependency_non_convergence = dependency_non_convergence.saturating_add(1);
                }
            }

            required_subscriptions.extend(missing_required_this_round.iter().copied());
            optional_subscriptions.extend(missing_optional_this_round.iter().copied());

            ready = round_ready;

            // The final pass re-evaluates the last HTTP batch but does not
            // start another request wave. Required keys are always prioritized.
            if hydration_round == max_rounds {
                break;
            }
            let missing_required: std::collections::BTreeSet<Pubkey> = missing_required_this_round
                .into_iter()
                .filter(|key| self.store.get(key).is_none())
                .collect();
            let missing_optional: std::collections::BTreeSet<Pubkey> = missing_optional_this_round
                .into_iter()
                .filter(|key| self.store.get(key).is_none())
                .collect();
            let http_batch = bounded_multi_hop_http_batch(
                &missing_required,
                &missing_optional,
                &attempted_http_keys,
                MAX_MULTI_HOP_HTTP_HYDRATE_KEYS_PER_CYCLE,
            );
            if http_batch.is_empty() {
                break;
            }

            http_batches = http_batches.saturating_add(1);
            http_keys_requested = http_keys_requested.saturating_add(http_batch.len());
            match self.fetcher.fetch_accounts(&http_batch) {
                Ok(snapshots) => {
                    // Only successful fetches count as attempted: a
                    // transport failure must not mark keys as fetched-
                    // but-absent for the convergence gate above.
                    for key in &http_batch {
                        attempted_http_keys.insert(*key);
                    }
                    let updates: Vec<AccountUpdate> = snapshots
                        .into_iter()
                        .map(|snapshot| AccountUpdate {
                            pubkey: snapshot.pubkey,
                            owner: snapshot.owner,
                            data: snapshot.data,
                            slot: snapshot.slot.0,
                            write_version: self
                                .write_version_counter
                                .fetch_add(1, Ordering::SeqCst)
                                .saturating_add(1),
                            provider: snapshot.provider,
                            received_at_ns: snapshot.received_at_ns,
                        })
                        .collect();
                    let returned = updates.len();
                    http_accounts_returned = http_accounts_returned.saturating_add(returned);
                    http_accounts_missing = http_accounts_missing
                        .saturating_add(http_batch.len().saturating_sub(returned));

                    if !updates.is_empty() {
                        if let Err(err) = self.store.apply_batch(updates) {
                            http_apply_errors = http_apply_errors.saturating_add(1);
                            warn!(
                                error = %err,
                                requested = http_batch.len(),
                                returned,
                                "multi-hop HTTP hydration rejected by the coherent account store"
                            );
                            ready.clear();
                            break;
                        }
                        // Hydrated keys must become tracked/confirmed
                        // immediately: otherwise `bundle_live` rejects
                        // every bootstrap/converged view (keys absent
                        // from the observed set) and quoting falls back
                        // to the zero-skew bundle over mixed-age slots.
                        // Optional-origin keys (tick/bin arrays, bitmap
                        // extensions that may not exist on-chain) are
                        // registered optional so snapshot rebuilds do
                        // not treat never-initialized PDAs as required.
                        self.track_keys(&http_batch);
                        for key in &http_batch {
                            if missing_optional.contains(key) && !missing_required.contains(key) {
                                self.optional_keys.insert(*key);
                            }
                        }
                        // The batch advanced the store head past the
                        // Clock sysvar; re-fetch it alone, last, so
                        // clock_slot == head_slot for `bundle_live`.
                        if let Err(err) =
                            self.apply_fetched_accounts(&[solana_sdk::sysvar::clock::ID])
                        {
                            warn!(
                                error = %err,
                                "clock refetch after hydration failed; keeping previous cycle clock"
                            );
                        }
                        if let Ok(fresh_clock) = self.clock_from_store() {
                            clock = fresh_clock;
                        }
                    }

                    // A zero-return batch usually means the requested
                    // optional accounts do not exist on-chain (e.g.
                    // uninitialized bitmap extensions/support PDAs).
                    // They are now marked attempted, so the next round
                    // can converge past them; required accounts that
                    // stay missing keep the route unresolved for the
                    // WebSocket fallback below. Rounds are bounded and
                    // an empty follow-up batch still terminates the loop.
                    let _ = returned;
                }
                Err(err) => {
                    http_fetch_errors = http_fetch_errors.saturating_add(1);
                    warn!(
                        error = %err,
                        requested = http_batch.len(),
                        "multi-hop HTTP dependency hydration failed; falling back to WebSocket"
                    );
                    break;
                }
            }
        }

        // The next cycle continues from the first route not fully scanned.
        self.multi_hop_route_cursor = (start + scanned_routes) % routes.len();

        let unresolved_required: Vec<Pubkey> = required_subscriptions
            .iter()
            .filter(|key| !self.is_tracked_key(key) || self.store.get(key).is_none())
            .copied()
            .collect();
        let unresolved_optional: Vec<Pubkey> = optional_subscriptions
            .iter()
            .filter(|key| !self.is_tracked_key(key) || self.store.get(key).is_none())
            .copied()
            .collect();

        let mut requested = Vec::with_capacity(MAX_MULTI_HOP_NEW_SUBSCRIPTIONS_PER_CYCLE);
        for key in &unresolved_required {
            if requested.len() >= MAX_MULTI_HOP_NEW_SUBSCRIPTIONS_PER_CYCLE {
                break;
            }
            if !self.is_tracked_key(key) {
                requested.push(*key);
            }
        }
        for key in &unresolved_optional {
            if requested.len() >= MAX_MULTI_HOP_NEW_SUBSCRIPTIONS_PER_CYCLE {
                break;
            }
            if !self.is_tracked_key(key) && !requested.contains(key) {
                requested.push(*key);
            }
        }

        let fresh = self.admit_multi_hop_subscriptions(requested, &active_route_keys, cycle);
        if !fresh.is_empty() {
            match self.feed.subscribe(&fresh) {
                Ok(()) => {
                    self.track_keys(&fresh);
                    for key in &fresh {
                        self.subscription_last_used_cycle.insert(*key, cycle);
                    }
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        requested = fresh.len(),
                        "failed to subscribe to unresolved multi-hop dependencies after HTTP hydration"
                    );
                }
            }
        }

        info!(
            routes_available = routes.len(),
            routes_scanned = scanned_routes,
            routes_ready = ready.len(),
            dependency_rounds,
            max_dependency_rounds = max_rounds,
            max_http_hydration_batches = max_rounds,
            http_batch_limit = MAX_MULTI_HOP_HTTP_HYDRATE_KEYS_PER_CYCLE,
            http_batches,
            http_keys_requested,
            http_accounts_returned,
            http_accounts_missing,
            http_fetch_errors,
            http_apply_errors,
            bootstrap_missing_routes,
            unresolved_required_accounts = unresolved_required.len(),
            unresolved_optional_accounts = unresolved_optional.len(),
            ws_subscriptions_added = fresh.len(),
            snapshot_rejects,
            route_mismatches,
            discovery_errors,
            dependency_non_convergence,
            "multi-hop dependency hydration funnel"
        );

        ready
    }

    /// Batch-check every loan/intermediate ATA needed by a multi-hop route.
    /// Existing accounts are verified; missing accounts are initialized
    /// idempotently in the composed transaction. Invalid accounts fail closed.
    fn validate_multi_hop_token_accounts(
        &self,
        wallet: &Pubkey,
        expected: &[(Pubkey, Pubkey, Pubkey)],
    ) -> ArbResult<(
        Vec<solana_sdk::instruction::Instruction>,
        Vec<TemporaryTokenAccount>,
    )> {
        let mut keys: Vec<Pubkey> = expected.iter().map(|(ata, _, _)| *ata).collect();
        keys.sort_unstable();
        keys.dedup();
        let snapshots = self.fetcher.fetch_accounts(&keys)?;
        let by_key: std::collections::HashMap<Pubkey, _> = snapshots
            .into_iter()
            .map(|snapshot| (snapshot.pubkey, snapshot))
            .collect();
        let (setup, temporary) = validate_wallet_token_account_set(wallet, expected, &by_key)?;
        self.ata_inventory.observe_snapshots(expected, &by_key);
        self.ata_inventory
            .ensure_setup_funded(&setup)
            .map_err(ArbError::Protocol)?;
        Ok((setup, temporary))
    }

    fn build_multi_hop_accounts(
        &self,
        route: &MultiHopRoute,
        clock: ClockContext,
        wallet: &Pubkey,
    ) -> ArbResult<MultiHopFlashArbAccounts> {
        let view = self.engine.build_route_view(route, clock)?;
        let owner_of = |mint: &Pubkey| -> ArbResult<Pubkey> {
            view.get(mint)
                .map(|snapshot| snapshot.owner)
                .ok_or_else(|| ArbError::State(StateError::MissingSnapshot(mint.to_string())))
        };
        let loan_program = owner_of(&route.loan_mint)?;
        let user_loan_ata = derive_ata(wallet, &route.loan_mint, &loan_program);
        let mut intermediate_atas = Vec::with_capacity(route.hops.len().saturating_sub(1));
        let mut expected = vec![(user_loan_ata, route.loan_mint, loan_program)];
        for hop in &route.hops[..route.hops.len().saturating_sub(1)] {
            let mint = hop.direction.output_mint;
            let program = owner_of(&mint)?;
            let ata = derive_ata(wallet, &mint, &program);
            intermediate_atas.push(ata);
            expected.push((ata, mint, program));
        }
        let (ata_setup_instructions, temporary_token_accounts) =
            self.validate_multi_hop_token_accounts(wallet, &expected)?;
        Ok(MultiHopFlashArbAccounts {
            user: *wallet,
            user_loan_ata,
            intermediate_atas,
            ata_setup_instructions,
            temporary_token_accounts,
        })
    }

    /// Discovers and evaluates live multi-hop routes across all configured
    /// loop pools. Returns whether the stage produced a soft error. Routes of
    /// 2 hops are skipped: they duplicate the configured 2-pool loops.
    /// Routes of 3 to 6 hops are evaluated and may be submitted on this cycle.
    fn run_multi_hop_stage(
        &mut self,
        loops: &[ArbLoop],
        clock: ClockContext,
        wallet: &Pubkey,
        blockhash: &BlockhashContext,
        block_height: u64,
    ) -> ArbResult<bool> {
        let mut graph_pools = 0usize;
        let mut reserve_start_count = 0usize;
        let routes_from_cache = self.cached_multi_hop_routes.is_some();
        let routes = if let Some(cached) = &self.cached_multi_hop_routes {
            cached.clone()
        } else {
            let graph = match self.build_route_graph(loops, clock) {
                Ok(graph) => graph,
                Err(err) => {
                    warn!(error = %err, "multi-hop graph build failed");
                    return Ok(true);
                }
            };
            graph_pools = graph.pool_count();
            if graph_pools < 3 {
                return Ok(false);
            }
            let effective_max_hops = std::env::var("BOT_MULTI_HOP_MAX_HOPS")
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(if self.pool_universe.len() > 256 {
                    3
                } else {
                    MAX_ROUTE_HOPS
                })
                .clamp(2, MAX_ROUTE_HOPS);
            let mut mint_rank: std::collections::HashMap<Pubkey, u128> =
                std::collections::HashMap::new();
            for pool in &self.pool_universe {
                *mint_rank.entry(pool.mint_x).or_insert(0) = mint_rank
                    .get(&pool.mint_x)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(pool.rank);
                *mint_rank.entry(pool.mint_y).or_insert(0) = mint_rank
                    .get(&pool.mint_y)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(pool.rank);
            }
            let mut starts: Vec<(Pubkey, Pubkey)> = if !self.flash_reserves.is_empty() {
                self.flash_reserves
                    .iter()
                    .map(|reserve| (reserve.key, reserve.mint))
                    .collect()
            } else {
                loops
                    .iter()
                    .map(|loop_def| (loop_def.flash_reserve, loop_def.loan_mint))
                    .collect()
            };
            starts.sort_unstable();
            starts.dedup();
            // Search highest-liquidity loan mints first (and WSOL first on ties) so
            // long-tail mints cannot monopolize the discovery budget.
            starts.sort_by(|a, b| {
                let ra = mint_rank.get(&a.1).copied().unwrap_or(0);
                let rb = mint_rank.get(&b.1).copied().unwrap_or(0);
                rb.cmp(&ra)
                    .then_with(|| (b.1 == WSOL_MINT).cmp(&(a.1 == WSOL_MINT)))
                    .then_with(|| a.cmp(b))
            });
            reserve_start_count = starts.len();
            let discovery_started = Instant::now();
            let mut discovered_routes: Vec<MultiHopRoute> = Vec::new();
            let mut seen_routes: std::collections::HashSet<RouteIdentity> =
                std::collections::HashSet::new();
            for (start_idx, (flash_reserve, loan_mint)) in starts.into_iter().enumerate() {
                if start_idx & 0x07 == 0 {
                    self.relieve_feed_pressure();
                }
                if start_idx > 0 && discovery_started.elapsed() >= Duration::from_secs(2) {
                    debug!(
                        starts_scanned = start_idx,
                        candidate_routes = discovered_routes.len(),
                        "multi-hop cycle discovery budget reached; using discovered routes"
                    );
                    break;
                }
                for route in graph.discover_cycles(
                    flash_reserve,
                    loan_mint,
                    effective_max_hops,
                    MAX_MULTI_HOP_ROUTES_PER_LOOP,
                ) {
                    if route.hops.len() < 3 {
                        continue;
                    }
                    // Route identity is directional and ordered. The reserve is
                    // part of identity because two Kamino reserves for the same
                    // mint may have different fees or available liquidity.
                    if seen_routes.insert(RouteIdentity::from_route(&route)) {
                        discovered_routes.push(route);
                        if discovered_routes.len() >= MAX_MULTI_HOP_CANDIDATES {
                            break;
                        }
                    }
                }
                if discovered_routes.len() >= MAX_MULTI_HOP_CANDIDATES {
                    break;
                }
            }
            if !self.pool_universe.is_empty() {
                self.cached_multi_hop_routes = Some(discovered_routes.clone());
            }
            discovered_routes
        };
        if routes.is_empty() {
            debug!(
                graph_pools,
                reserve_starts = reserve_start_count,
                "route graph contained no supported 3..=6 hop cycles"
            );
            return Ok(false);
        }

        debug!(
            inventory_pools = self.pool_universe.len(),
            routes_from_cache,
            graph_pools,
            reserve_starts = reserve_start_count,
            candidate_routes = routes.len(),
            candidate_cap = MAX_MULTI_HOP_CANDIDATES,
            "route universe projected into multi-hop graph"
        );
        let ready_routes = self.hydrate_multi_hop_routes(&routes, clock);
        if ready_routes.is_empty() {
            return Ok(false);
        }

        // Hydration may have taken seconds; select against the freshest
        // store clock (oracle freshness and bundle views), not the
        // stage-start snapshot.
        let selection_clock = self.clock_from_store().unwrap_or(clock);
        let selection_result = self
            .engine
            .select_best_multi_hop_route(&ready_routes, selection_clock);
        let selection_funnel = self.engine.funnel_snapshot();
        info!(
            ready_routes = ready_routes.len(),
            selection_routes_seen = selection_funnel.multi_hop_routes_seen,
            invalid_routes = selection_funnel.multi_hop_invalid_route,
            snapshot_rejects = selection_funnel.multi_hop_view_reject,
            valuation_rejects = selection_funnel.multi_hop_oracle_reject,
            priority_fee_rejects = selection_funnel.multi_hop_priority_fee_reject,
            priority_fee_preselection_bound_lamports =
                selection_funnel.multi_hop_priority_fee_preselection_bound_lamports,
            sizing_rejects = selection_funnel.multi_hop_sizing_reject,
            sizing_candidates_evaluated = selection_funnel.multi_hop_sizing_candidates_evaluated,
            sizing_candidates_infeasible = selection_funnel.multi_hop_sizing_candidates_infeasible,
            tip_convergence_passes = selection_funnel.multi_hop_tip_convergence_passes,
            profit_rejects = selection_funnel.multi_hop_profit_reject,
            selected = selection_funnel.multi_hop_selected,
            selection_elapsed_us = selection_funnel.multi_hop_selection_elapsed_us,
            min_net_profit_raw = self.risk.min_net_profit_raw,
            "multi-hop route selection funnel"
        );
        let selected = match selection_result {
            Ok(Some(route)) => route,
            Ok(None) => return Ok(false),
            Err(err) => return Err(err),
        };

        let mut route_keys: Vec<Pubkey> = vec![selected.flash_reserve, selected.loan_mint];
        for hop in &selected.hops {
            route_keys.push(hop.pool);
            route_keys.push(hop.direction.input_mint);
            route_keys.push(hop.direction.output_mint);
        }
        route_keys.sort_unstable();
        route_keys.dedup();

        let active_route_keys: std::collections::HashSet<Pubkey> =
            route_keys.iter().copied().collect();
        let cycle = self.multi_hop_cycle_count;
        let mut newly_tracked = Vec::new();
        for key in &route_keys {
            if self.feed.is_subscribed(key) {
                self.subscription_last_used_cycle.insert(*key, cycle);
                if !self.is_tracked_key(key) {
                    newly_tracked.push(*key);
                }
            }
        }
        if !newly_tracked.is_empty() {
            self.track_keys(&newly_tracked);
        }

        let requested: Vec<Pubkey> = route_keys
            .iter()
            .filter(|key| !self.feed.is_subscribed(key))
            .copied()
            .collect();
        let fresh =
            self.admit_multi_hop_subscriptions(requested.clone(), &active_route_keys, cycle);
        if fresh.len() != requested.len() {
            warn!(
                requested = requested.len(),
                admitted = fresh.len(),
                "selected multi-hop route deferred because required account subscriptions are at capacity"
            );
            return Ok(false);
        }
        if !fresh.is_empty() {
            if let Err(err) = self.feed.subscribe(&fresh) {
                warn!(error = %err, "failed to subscribe to multi-hop accounts");
                return Ok(true);
            }
            self.track_keys(&fresh);
            for key in &fresh {
                self.subscription_last_used_cycle.insert(*key, cycle);
            }
            debug!(
                count = fresh.len(),
                "subscribed multi-hop accounts; waiting for WebSocket notifications before quoting"
            );
            // Waiting for first notifications is routine progress,
            // not a soft error: Ok(false) keeps it out of
            // consecutive-failure accounting.
            return Ok(false);
        }

        let accounts_clock = self.clock_from_store().unwrap_or(selection_clock);
        let accounts = match self.build_multi_hop_accounts(&selected, accounts_clock, wallet) {
            Ok(accounts) => accounts,
            Err(err) => {
                if is_fatal_state_error(&err) {
                    warn!(error = %err, "state gap during multi-hop account derivation; aborting cycle for full snapshot recovery");
                    self.store.mark_uncertain_external(format!(
                        "state gap during multi-hop account derivation: {err}"
                    ));
                    return Ok(true);
                }
                warn!(error = %err, "multi-hop account derivation failed");
                return Ok(true);
            }
        };

        let started = Instant::now();
        let result =
            self.engine
                .run_once_multi_hop(&selected, clock, &accounts, blockhash, block_height);
        Metrics::observe(
            &self.metrics.evaluation_execution_latency,
            started.elapsed(),
        );
        match result {
            Ok(Some(report)) => {
                let dex_a = self.pool_dex_name(&report.loop_def.pool_a);
                let dex_b = self.pool_dex_name(&report.loop_def.pool_b);
                let hops_summary = selected
                    .hops
                    .iter()
                    .map(|h| {
                        let d = self.pool_dex_name(&h.pool);
                        let p = h.pool.to_string();
                        let short_p = if p.len() > 8 {
                            format!("{}..{}", &p[..4], &p[p.len() - 4..])
                        } else {
                            p
                        };
                        format!("{d}({short_p})")
                    })
                    .collect::<Vec<_>>()
                    .join(" → ");
                let (signature, bundle_id, units_consumed, failure_reason, outcome_str) =
                    outcome_execution_details(&report.outcome);
                if let Ok(mut tg) = self.telegram.lock() {
                    tg.record(crate::telegram::OpportunitySummary {
                        route_kind: format!("Multi-Hop ({} hops)", report.hop_count),
                        dex_a,
                        dex_b,
                        pool_a: report.loop_def.pool_a.to_string(),
                        pool_b: report.loop_def.pool_b.to_string(),
                        hops_summary: Some(hops_summary),
                        hop_quote_summary: Some(
                            report
                                .hop_quotes
                                .iter()
                                .enumerate()
                                .map(|(index, quote)| {
                                    format!(
                                        "Hop {} pool {}: {} -> {} | in={} | out={} | LP/market fee={} {} | protocol fee={} {} | creator fee={} {} ({}) | Token-2022 input fee={} {} | output fee={} {}",
                                        index + 1,
                                        short_key(&quote.pool.to_string()),
                                        short_key(&quote.input_mint.to_string()),
                                        short_key(&quote.output_mint.to_string()),
                                        quote.amount_in_raw,
                                        quote.amount_out_raw,
                                        quote.fee_raw,
                                        short_key(&quote.fee_mint.to_string()),
                                        quote.protocol_fee_raw,
                                        short_key(&quote.fee_mint.to_string()),
                                        quote.creator_fee_raw,
                                        short_key(&quote.creator_fee_mint.to_string()),
                                        if quote.creator_fee_on_output { "output" } else { "input" },
                                        quote.input_transfer_fee_raw,
                                        short_key(&quote.input_mint.to_string()),
                                        quote.output_transfer_fee_raw,
                                        short_key(&quote.output_mint.to_string()),
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n"),
                        ),
                        loan_mint: report.loop_def.loan_mint.to_string(),
                        other_mint: report
                            .hop_quotes
                            .first()
                            .map(|quote| quote.output_mint.to_string()),
                        loan_decimals: known_mint_decimals_fallback(&report.loop_def.loan_mint),
                        other_decimals: report
                            .hop_quotes
                            .first()
                            .and_then(|quote| known_mint_decimals_fallback(&quote.output_mint)),
                        pool_a_price: None,
                        pool_b_price: None,
                        price_unit: None,
                        spread_bps: None,
                        probe_amount_in: None,
                        probe_swap1_out: None,
                        probe_swap2_out: None,
                        borrow_amount: report.loan_amount,
                        flash_fee: Some(report.flash_fee_raw),
                        total_repayment_raw: Some(report.total_repayment_raw),
                        swap1_output: report.hop_quotes.first().map(|quote| quote.amount_out_raw),
                        swap1_fee: report.hop_quotes.first().map(|quote| {
                            quote.fee_raw.saturating_add(quote.protocol_fee_raw)
                        }),
                        swap2_output: report.hop_quotes.last().map(|quote| quote.amount_out_raw),
                        swap2_fee: report.hop_quotes.last().map(|quote| {
                            quote.fee_raw.saturating_add(quote.protocol_fee_raw)
                        }),
                        gross_profit_raw: Some(report.gross_profit_raw),
                        net_profit_raw: Some(report.net_profit_raw),
                        min_required_profit_raw: report.min_required_profit_raw,
                        network_fee_lamports: report
                            .cost_lamports
                            .saturating_sub(report.priority_fee_lamports)
                            .saturating_sub(report.tip_lamports),
                        priority_fee_lamports: report.priority_fee_lamports,
                        tip_lamports: report.tip_lamports,
                        expected_p_land_bps: Some(report.expected_p_land_bps),
                        measured_cu_limit: Some(report.measured_cu_limit),
                        units_consumed,
                        quote_slot: Some(clock.slot.0),
                        signature,
                        bundle_id,
                        stage: "MultiHop".to_string(),
                        decision: "executed".to_string(),
                        outcome: outcome_str,
                        failure_reason,
                    });
                }
                log_cycle_report(&report, &self.audit);
                Metrics::inc(&self.metrics.opportunities);
                Metrics::inc(&self.metrics.simulations_ok);
                Metrics::set(
                    &self.metrics.priority_fee_lamports,
                    report
                        .priority_fee_lamports
                        .saturating_add(report.tip_lamports),
                );
                Metrics::set_i64(
                    &self.metrics.net_profit_raw,
                    saturating_i128_to_i64(report.net_profit_raw),
                );
                Metrics::observe(
                    &self.metrics.compose_simulate_latency,
                    std::time::Duration::from_nanos(report.compose_simulate_elapsed_ns),
                );
                if matches!(
                    &report.outcome,
                    arb_executor::ExecutionOutcome::Submitted { .. }
                        | arb_executor::ExecutionOutcome::BundleSubmitted { .. }
                ) {
                    Metrics::observe(
                        &self.metrics.sign_send_latency,
                        std::time::Duration::from_nanos(report.sign_send_elapsed_ns),
                    );
                }
                self.queue_pending(&report)?;
                self.note_live_submit(&report.outcome);
            }
            Ok(None) => {
                let execution_funnel = self.engine.funnel_snapshot();
                if execution_funnel.multi_hop_post_measured_profit_reject > 0 {
                    warn!(
                        measured_profit_floor_rejects =
                            execution_funnel.multi_hop_post_measured_profit_reject,
                        "multi-hop route failed final measured-CU profitability admission"
                    );
                } else {
                    debug!("no profitable multi-hop route this cycle");
                }
            }
            Err(err) => return Err(err),
        }
        Ok(false)
    }

    /// Builds the transaction-level account set for one loop from the stored
    /// view: the wallet plus its associated token accounts for the loan and
    /// mid mints, each derived under the mint's owning token program.
    /// Runs ready loops one at a time and stops after the live-submit budget is spent.
    fn execute_loops_until_budget(
        &mut self,
        ready_loops: Vec<(ArbLoop, FlashArbAccounts)>,
        clock: ClockContext,
        blockhash: &BlockhashContext,
        block_height: u64,
    ) -> Vec<(ArbLoop, ArbResult<RunOnceResult>, Duration)> {
        let mut collected = Vec::with_capacity(ready_loops.len());
        for (loop_def, accounts) in ready_loops {
            if !self.live_submit_budget.allows_execution() {
                info!("live submit budget exhausted; remaining loops will not execute");
                break;
            }
            let started = Instant::now();
            let res = self
                .engine
                .run_once(&loop_def, clock, &accounts, blockhash, block_height);
            let outcome = match res.as_ref() {
                Ok(run) => run.report.as_ref().map(|report| report.outcome.clone()),
                Err(_) => None,
            };
            let exhausted = outcome.is_some_and(|outcome| self.note_live_submit(&outcome));
            collected.push((loop_def, res, started.elapsed()));
            if exhausted {
                break;
            }
        }
        collected
    }

    /// Counts a live signature and engages the kill switch when the budget is spent.
    /// Returns true only for the submission that exhausts a finite budget.
    fn note_live_submit(&mut self, outcome: &arb_executor::ExecutionOutcome) -> bool {
        let exhausted = self.live_submit_budget.observe(outcome);
        if exhausted {
            if let Some(signature) = crate::live_submit::live_submit_signature(outcome) {
                info!(
                    signature,
                    used = self.live_submit_budget.used(),
                    "live submit budget exhausted; kill switch engaged"
                );
            }
            self.kill_switch.engage("max live submits reached");
            self.budget_exhausted_at.get_or_insert_with(Instant::now);
        }
        exhausted
    }

    /// Diagnostic for incoherent-bundle failures: dump each key's stored
    /// slot/provider so stale keys (not refreshed by the latest fetch
    /// round) are identifiable from logs alone.
    fn log_snapshot_slots(&self, keys: &[Pubkey], context: &str) {
        let mut present: Vec<(u64, String)> = Vec::new();
        let mut missing = 0usize;
        for key in keys {
            match self.store.get(key) {
                Some(snap) => present.push((snap.slot.0, format!("{key}:{}", snap.provider.0))),
                None => missing += 1,
            }
        }
        present.sort();
        let (min_slot, max_slot) = present
            .first()
            .map(|(lo, _)| (*lo, present.last().map(|(hi, _)| *hi).unwrap_or(*lo)))
            .unwrap_or((0, 0));
        let oldest: Vec<String> = present
            .iter()
            .take(5)
            .map(|(slot, label)| format!("{label}@{slot}"))
            .collect();
        warn!(
            context,
            keys = keys.len(),
            present = present.len(),
            missing,
            min_slot,
            max_slot,
            spread = max_slot.saturating_sub(min_slot),
            oldest = %oldest.join(" "),
            "snapshot slots at bundle failure"
        );
    }

    fn apply_fetched_accounts(&self, keys: &[Pubkey]) -> ArbResult<usize> {
        if keys.is_empty() {
            return Ok(0);
        }
        let snapshots = self.fetcher.fetch_accounts(keys)?;
        let mut hydrated = 0usize;
        for snapshot in snapshots {
            let update = AccountUpdate {
                pubkey: snapshot.pubkey,
                owner: snapshot.owner,
                data: snapshot.data,
                slot: snapshot.slot.0,
                write_version: self.write_version_counter.fetch_add(1, Ordering::SeqCst) + 1,
                provider: snapshot.provider,
                received_at_ns: snapshot.received_at_ns,
            };
            let pubkey = update.pubkey;
            match self.store.apply(update) {
                Ok(()) => hydrated += 1,
                Err(err) => warn!(
                    pubkey = %pubkey,
                    error = %err,
                    "fetched account rejected by store; keeping existing snapshot"
                ),
            }
        }
        Ok(hydrated)
    }

    /// Rebuild one loop from a single HTTP snapshot after the WebSocket store
    /// mixed slots. Quoting still requires the rebuilt bundle to be coherent.
    fn rebuild_loop_accounts_from_http(
        &self,
        loop_def: &ArbLoop,
        clock: ClockContext,
        wallet: &Pubkey,
    ) -> ArbResult<LoopAccountBuild> {
        let bootstrap_keys = [
            loop_def.flash_reserve,
            loop_def.loan_mint,
            loop_def.pool_a,
            loop_def.pool_b,
        ];
        let mut initial_keys = bootstrap_keys.to_vec();
        initial_keys.push(solana_sdk::sysvar::clock::ID);
        initial_keys.sort_unstable();
        initial_keys.dedup();
        self.apply_fetched_accounts(&initial_keys)?;
        // The fetch above included the Clock sysvar at a fresh RPC slot;
        // quote against that slot, not the (by now stale) cycle clock.
        let clock = self.clock_from_store().unwrap_or(clock);
        let bootstrap = match self.engine.bundle_keys(&bootstrap_keys, &[], clock) {
            Ok(view) => view,
            Err(err) => {
                self.log_snapshot_slots(&bootstrap_keys, "bootstrap bundle incoherent");
                return Err(err);
            }
        };
        let mut discovered = self.engine.discover_keys(loop_def, &bootstrap)?;
        for _ in 0..4 {
            let mut keys = bootstrap_keys.to_vec();
            keys.push(solana_sdk::sysvar::clock::ID);
            keys.extend(discovered.required.iter().copied());
            keys.extend(discovered.optional.iter().copied());
            keys.sort_unstable();
            keys.dedup();
            self.apply_fetched_accounts(&keys)?;
            let clock = self.clock_from_store().unwrap_or(clock);
            let mut required_with_bootstrap = bootstrap_keys.to_vec();
            required_with_bootstrap.extend(discovered.required.iter().copied());
            required_with_bootstrap.sort_unstable();
            required_with_bootstrap.dedup();
            let view = match self
                .engine
                .bundle_keys(&required_with_bootstrap, &[], clock)
            {
                Ok(view) => view,
                Err(err) => {
                    self.log_snapshot_slots(&required_with_bootstrap, "loop bundle incoherent");
                    return Err(err);
                }
            };
            let next = self.engine.discover_keys(loop_def, &view)?;
            if next == discovered {
                // Atomic final fetch: one getMultipleAccounts chunk
                // (<=100 keys) carries a single RPC context slot for
                // every account, so the zero-skew fallback bundle is
                // coherent even though `bundle_live` now rejects
                // HTTP-provider snapshots. Clearing the keys first
                // prevents lagging confirmed fetches from mixing
                // with newer WebSocket snapshots in the store.
                let clock = self.atomic_refresh_accounts(&keys, clock)?;
                return self.build_loop_accounts(loop_def, clock, wallet);
            }
            discovered = next;
        }
        let mut keys = bootstrap_keys.to_vec();
        keys.push(solana_sdk::sysvar::clock::ID);
        keys.extend(discovered.required.iter().copied());
        keys.extend(discovered.optional.iter().copied());
        keys.sort_unstable();
        keys.dedup();
        let clock = self.atomic_refresh_accounts(&keys, clock)?;
        self.build_loop_accounts(loop_def, clock, wallet)
    }

    /// Re-fetch `keys` atomically: when the set fits one
    /// `getMultipleAccounts` chunk (<=100), clear stored snapshots
    /// first so every returned account shares the single RPC context
    /// slot, then apply. Returns the freshest store clock.
    fn atomic_refresh_accounts(
        &self,
        keys: &[Pubkey],
        fallback_clock: ClockContext,
    ) -> ArbResult<ClockContext> {
        if keys.len() <= 100 {
            self.store.remove_many(keys);
        }
        self.apply_fetched_accounts(keys)?;
        Ok(self.clock_from_store().unwrap_or(fallback_clock))
    }

    fn build_loop_accounts(
        &self,
        loop_def: &ArbLoop,
        clock: ClockContext,
        wallet: &Pubkey,
    ) -> ArbResult<LoopAccountBuild> {
        let view = match self.engine.build_view(loop_def, clock) {
            Ok(view) => view,
            Err(err) => {
                // Identify the stale keys poisoning this loop's bundle:
                // dump stored slots for the loop's discovered key set.
                let bootstrap_keys = [
                    loop_def.flash_reserve,
                    loop_def.loan_mint,
                    loop_def.pool_a,
                    loop_def.pool_b,
                ];
                if let Ok(bootstrap) = self.engine.bundle_keys(&bootstrap_keys, &[], clock) {
                    if let Ok(discovered) = self.engine.discover_keys(loop_def, &bootstrap) {
                        let mut keys = discovered.required.clone();
                        keys.extend(discovered.optional.iter().copied());
                        self.log_snapshot_slots(&keys, "build_view bundle incoherent");
                    }
                }
                return Err(err);
            }
        };
        let pair_a = self.engine.dex.pool_mints(&loop_def.pool_a, &view)?;
        let mid_mint = pair_a.other(&loop_def.loan_mint).ok_or_else(|| {
            ArbError::Routing(format!(
                "pool {}: loan mint {} is not a pool side",
                loop_def.pool_a, loop_def.loan_mint
            ))
        })?;
        let loan_program = view
            .get(&loop_def.loan_mint)
            .map(|snapshot| snapshot.owner)
            .ok_or_else(|| {
                ArbError::State(StateError::MissingSnapshot(loop_def.loan_mint.to_string()))
            })?;
        let mid_program = view
            .get(&mid_mint)
            .map(|snapshot| snapshot.owner)
            .ok_or_else(|| ArbError::State(StateError::MissingSnapshot(mid_mint.to_string())))?;
        let user_loan_ata = derive_ata(wallet, &loop_def.loan_mint, &loan_program);
        let user_mid_ata = derive_ata(wallet, &mid_mint, &mid_program);
        Ok((
            FlashArbAccounts {
                user: *wallet,
                user_loan_ata,
                user_mid_ata,
                ata_setup_instructions: Vec::new(),
                temporary_token_accounts: Vec::new(),
            },
            vec![
                (user_loan_ata, loop_def.loan_mint, loan_program),
                (user_mid_ata, mid_mint, mid_program),
            ],
        ))
    }
}

#[cfg(test)]
mod route_universe_graph_tests {
    use super::*;

    #[test]
    fn multi_hop_http_hydration_prioritizes_required_and_deduplicates_keys() {
        let required_a = Pubkey::new_unique();
        let required_b = Pubkey::new_unique();
        let optional_a = Pubkey::new_unique();
        let required = [required_a, required_b].into_iter().collect();
        let optional = [required_a, optional_a].into_iter().collect();
        let attempted = [required_b].into_iter().collect();

        let batch = bounded_multi_hop_http_batch(&required, &optional, &attempted, 2);
        assert_eq!(batch.len(), 2);
        assert!(batch.contains(&required_a));
        assert!(batch.contains(&optional_a));
        assert!(!batch.contains(&required_b));
        assert_eq!(
            batch.iter().copied().collect::<HashSet<_>>().len(),
            batch.len()
        );

        let required_only = bounded_multi_hop_http_batch(&required, &optional, &attempted, 1);
        assert_eq!(required_only, vec![required_a]);
    }

    fn wallet_token_snapshot(
        ata: Pubkey,
        token_program: Pubkey,
        mint: Pubkey,
        wallet: Pubkey,
        state: u8,
    ) -> arb_types::AccountSnapshot {
        let mut data = vec![0u8; 165];
        data[..32].copy_from_slice(mint.as_ref());
        data[32..64].copy_from_slice(wallet.as_ref());
        data[108] = state;
        arb_types::AccountSnapshot {
            pubkey: ata,
            owner: token_program,
            data: std::sync::Arc::from(data.into_boxed_slice()),
            slot: arb_types::Slot(1),
            write_version: arb_types::WriteVersion(1),
            provider: arb_types::ProviderId::new("ata-preflight-test"),
            received_at_ns: arb_types::UnixTimestampNs(0),
        }
    }

    #[test]
    fn wallet_receiving_ata_preflight_checks_owner_mint_and_initialized_state() {
        let wallet = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let token_program = spl_token::ID;
        let ata = derive_ata(&wallet, &mint, &token_program);
        let expected = [(ata, mint, token_program)];
        let valid = wallet_token_snapshot(ata, token_program, mint, wallet, 1);
        let valid_map = [(ata, valid)].into_iter().collect();
        assert!(validate_wallet_token_account_set(&wallet, &expected, &valid_map).is_ok());

        let wrong_mint = wallet_token_snapshot(ata, token_program, Pubkey::new_unique(), wallet, 1);
        let wrong_mint_map = [(ata, wrong_mint)].into_iter().collect();
        assert!(validate_wallet_token_account_set(&wallet, &expected, &wrong_mint_map).is_err());

        let frozen = wallet_token_snapshot(ata, token_program, mint, wallet, 2);
        let frozen_map = [(ata, frozen)].into_iter().collect();
        assert!(validate_wallet_token_account_set(&wallet, &expected, &frozen_map).is_err());

        let missing = std::collections::HashMap::new();
        let (setup, temporary) = validate_wallet_token_account_set(&wallet, &expected, &missing)
            .expect("missing loan ATA should receive an idempotent create instruction");
        assert_eq!(setup.len(), 1);
        assert_eq!(setup[0].data.as_slice(), &[1]);
        assert!(temporary.is_empty(), "loan ATA must remain persistent");

        let mid_mint = Pubkey::new_unique();
        let mid_ata = derive_ata(&wallet, &mid_mint, &token_program);
        let missing_pair = std::collections::HashMap::new();
        let (setup, temporary) = validate_wallet_token_account_set(
            &wallet,
            &[
                (ata, mint, token_program),
                (mid_ata, mid_mint, token_program),
            ],
            &missing_pair,
        )
        .expect("missing loan and intermediate ATAs should be prepared");
        assert_eq!(setup.len(), 2);
        assert_eq!(
            setup[0].data.as_slice(),
            &[1],
            "loan ATA remains idempotent"
        );
        assert_eq!(
            setup[1].data.as_slice(),
            &[0],
            "temporary ATA uses strict create"
        );
        assert_eq!(temporary.len(), 1);
        assert_eq!(temporary[0].address, mid_ata);
        assert_eq!(temporary[0].token_program, spl_token::ID);

        let wrong_program = wallet_token_snapshot(ata, Pubkey::new_unique(), mint, wallet, 1);
        let wrong_program_map = [(ata, wrong_program)].into_iter().collect();
        assert!(validate_wallet_token_account_set(&wallet, &expected, &wrong_program_map).is_err());
    }

    #[test]
    fn every_selected_pool_is_registered_once_in_the_route_graph() {
        let mut inventory = Vec::new();
        for dex_index in 0..4 {
            for rank in 0..600u128 {
                inventory.push(InventoryPool {
                    key: Pubkey::new_unique(),
                    mint_x: Pubkey::new_unique(),
                    mint_y: Pubkey::new_unique(),
                    dex: format!("dex-{dex_index}"),
                    rank,
                });
            }
        }
        // Inventory files can contain duplicate pool rows; selection must
        // eliminate them before graph construction.
        inventory.push(inventory[0].clone());

        let selected = crate::universe::select_route_universe(inventory, 500);
        assert_eq!(selected.len(), 2_000);
        for dex_index in 0..4 {
            assert_eq!(
                selected
                    .iter()
                    .filter(|pool| pool.dex == format!("dex-{dex_index}"))
                    .count(),
                500
            );
        }

        let graph = route_graph_from_inventory(&selected);
        assert_eq!(
            graph.pool_count(),
            selected.len(),
            "every selected inventory pool must contribute exactly one graph pool"
        );
        for pool in &selected {
            assert!(
                graph.edges_from(&pool.mint_x).iter().any(|edge| {
                    edge.pool == pool.key
                        && edge.input_mint == pool.mint_x
                        && edge.output_mint == pool.mint_y
                }),
                "missing X-to-Y graph edge for {}",
                pool.key
            );
            assert!(
                graph.edges_from(&pool.mint_y).iter().any(|edge| {
                    edge.pool == pool.key
                        && edge.input_mint == pool.mint_y
                        && edge.output_mint == pool.mint_x
                }),
                "missing Y-to-X graph edge for {}",
                pool.key
            );
        }
    }

    #[test]
    fn hydration_cursor_advances_only_by_routes_actually_scanned() {
        let route_count = 2_048;
        let mut cursor = 0usize;
        let mut visited = vec![false; route_count];

        for _ in 0..(route_count / 32) {
            let start = cursor;
            let processed = 32; // Simulates the required-subscription budget stopping early.
            for offset in 0..processed {
                visited[(start + offset) % route_count] = true;
            }
            cursor = advance_route_cursor(start, processed, route_count);
        }

        assert!(visited.into_iter().all(|was_visited| was_visited));
        assert_eq!(cursor, 0);
        assert_eq!(advance_route_cursor(17, 0, route_count), 17);
        assert_eq!(advance_route_cursor(17, 32, route_count), 49);
        assert_eq!(advance_route_cursor(17, 128, 64), 17);
        assert_eq!(advance_route_cursor(17, 128, 0), 0);
    }

    #[test]
    fn expired_subscription_lease_candidates_are_lru_and_never_include_protected_or_active_keys() {
        let old_a = Pubkey::new_unique();
        let old_b = Pubkey::new_unique();
        let protected = Pubkey::new_unique();
        let active = Pubkey::new_unique();
        let recently_used = Pubkey::new_unique();
        let already_unsubscribed = Pubkey::new_unique();

        let protected_keys = [protected].into_iter().collect();
        let active_keys = [active].into_iter().collect();
        let subscribed_keys = [old_a, old_b, protected, active, recently_used]
            .into_iter()
            .collect();
        let last_used = [
            (old_a, 2),
            (old_b, 10),
            (protected, 1),
            (active, 3),
            (recently_used, 90),
            (already_unsubscribed, 1),
        ]
        .into_iter()
        .collect();

        let candidates = expired_multi_hop_subscription_candidates(
            &protected_keys,
            &active_keys,
            &subscribed_keys,
            &last_used,
            100,
            MULTI_HOP_SUBSCRIPTION_LEASE_CYCLES,
        );

        assert_eq!(candidates, vec![(2, old_a), (10, old_b)]);
    }

    #[test]
    fn loop_prices_reject_zero_and_scale_decimals_accurately() {
        assert_eq!(
            compute_loop_prices(Some((0, 10)), Some((10, 10)), Some(9), Some(6)),
            (None, None, None)
        );
        assert_eq!(
            compute_loop_prices(Some((10, 0)), Some((10, 10)), Some(9), Some(6)),
            (None, None, None)
        );
        assert_eq!(
            compute_loop_prices(Some((10, 10)), Some((0, 10)), Some(9), Some(6)),
            (None, None, None)
        );

        let (pa, pb, spread) = compute_loop_prices(
            Some((150_000_000, 1_000_000_000)),
            Some((1_002_000_000, 150_000_000)),
            Some(9),
            Some(6),
        );
        let pa = pa.expect("pool a price");
        let pb = pb.expect("pool b price");
        let spread = spread.expect("spread");
        assert!((pa - 150.0).abs() < 1e-9);
        assert!((pb - (150.0 / 1.002)).abs() < 1e-6);
        assert!((spread - 20.0).abs() < 1e-6);
    }

    #[test]
    fn ws_dirty_key_invalidates_only_dependent_loops() {
        // WS -> RouteGraph propagation: a pool/vault/bin-array update must
        // invalidate exactly the loops registered against that key.
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let bin_array = Pubkey::new_unique();
        let index: std::collections::HashMap<Pubkey, Vec<usize>> = [
            (pool_a, vec![0usize, 3]),
            (pool_b, vec![1usize]),
            (bin_array, vec![3usize, 7]),
        ]
        .into_iter()
        .collect();

        let one = affected_loop_indices(&HashSet::from([pool_a]), &index);
        assert_eq!(one, HashSet::from([0usize, 3]));

        let many = affected_loop_indices(&HashSet::from([bin_array, pool_b]), &index);
        assert_eq!(many, HashSet::from([1usize, 3, 7]));

        // Clock-only churn dirties no loop (it fires every slot).
        let clock_only =
            affected_loop_indices(&HashSet::from([solana_sdk::sysvar::clock::ID]), &index);
        assert!(clock_only.is_empty());

        // Unknown keys (not registered to any loop) affect nothing, and an
        // empty dirty set re-evaluates nothing.
        assert!(affected_loop_indices(&HashSet::from([Pubkey::new_unique()]), &index).is_empty());
        assert!(affected_loop_indices(&HashSet::new(), &index).is_empty());
    }

    #[test]
    fn saturating_i128_to_i64_clamps_extremes() {
        assert_eq!(saturating_i128_to_i64(i128::MAX), i64::MAX);
        assert_eq!(saturating_i128_to_i64(i128::MIN), i64::MIN);
        assert_eq!(saturating_i128_to_i64(-42), -42);
    }
}
