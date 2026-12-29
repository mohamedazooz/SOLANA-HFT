use super::topology::{MultiHopArbPlan, MultiHopRoute, MAX_ROUTE_HOPS};
use crate::{
    combined_provenance, convert_costs_conservative, derive_leg_direction,
    require_same_mint_identity, ExternalCosts,
};
use arb_errors::{ArbError, ArbResult, MathError};
use arb_protocol_interface::{DexAdapter, FlashLoanSource};
use arb_types::{now_unix_ns, FeeComponent, FeeLedger, SnapshotView, UnixTimestampNs};
use solana_pubkey::Pubkey;
use std::collections::HashSet;

/// Evaluate a multi-hop route at `loan_amount` by chaining exact DEX quotes:
pub(super) fn validate_multi_hop_route_topology(
    route: &MultiHopRoute,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
) -> ArbResult<()> {
    view.coherent(0).map_err(ArbError::from)?;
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

pub(super) fn evaluate_multi_hop_route_validated(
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
