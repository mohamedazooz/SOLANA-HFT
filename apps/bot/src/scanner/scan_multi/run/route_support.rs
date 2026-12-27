//! Route-support data: DEX coverage lists, rescan candidate identity, and
//! strategy pool/reserve selection for the configured base currency.

use super::super::*;

/// DEX coverage reported for a mainnet scan: all nine wired adapters
/// (matching `router.rs` production registry order).
pub(super) const DEX_COVERAGE_MAINNET: [&str; 9] = [
    "Meteora-DLMM",
    "DAMM-V2",
    "Raydium-CPMM",
    "Raydium-CLMM",
    "Pump",
    "DAMM-V1",
    "DLMM-Pro",
    "Raydium-AMMv4",
    "Raydium-Stable",
];

/// DEX coverage reported for a devnet scan: only adapters with a devnet
/// deployment are wired there (DAMM v2 and the four expansion venues are
/// mainnet-only, mirroring `router.rs`).
pub(super) const DEX_COVERAGE_DEVNET: [&str; 4] =
    ["Meteora-DLMM", "Raydium-CLMM", "Raydium-CPMM", "Pump"];

pub(super) type RescanCandidateIdentity = (
    Pubkey,
    Pubkey,
    Option<Pubkey>,
    u8,
    Vec<(Pubkey, Pubkey, Pubkey)>,
);

pub(super) fn rescan_candidate_identity(candidate: &Candidate) -> RescanCandidateIdentity {
    if candidate.route_hops.len() == 2 {
        let (_, _, _, first_pool, second_pool) = two_leg_candidate_identity(
            candidate.flash_reserve,
            candidate.loan_mint,
            candidate.wsol_reserve,
            candidate.route_hops[0].pool,
            candidate.route_hops[1].pool,
        );
        (
            candidate.flash_reserve,
            candidate.loan_mint,
            candidate.wsol_reserve,
            0,
            vec![
                (first_pool, Pubkey::default(), Pubkey::default()),
                (second_pool, Pubkey::default(), Pubkey::default()),
            ],
        )
    } else {
        (
            candidate.flash_reserve,
            candidate.loan_mint,
            candidate.wsol_reserve,
            1,
            candidate
                .route_hops
                .iter()
                .map(|hop| {
                    (
                        hop.pool,
                        hop.direction.input_mint,
                        hop.direction.output_mint,
                    )
                })
                .collect(),
        )
    }
}

pub(super) fn strategy_pools_for_base_currency(
    pools: Vec<Pool>,
    _sol_base_only: bool,
) -> (Vec<Pool>, usize) {
    // The base currency constrains the flash-loan mint and route closure, not
    // the intermediate token universe. Keep non-WSOL pools for multi-hop paths.
    (pools, 0)
}

pub(super) fn strategy_reserves_for_base_currency(
    reserves: &HashMap<Pubkey, LoanReserve>,
    sol_base_only: bool,
) -> Result<HashMap<Pubkey, LoanReserve>, Box<dyn Error>> {
    if !sol_base_only {
        return Ok(reserves.clone());
    }
    let wsol_reserves = reserves
        .values()
        .filter(|reserve| reserve.mint == WSOL_MINT)
        .cloned()
        .map(|reserve| (reserve.key, reserve))
        .collect::<HashMap<_, _>>();
    if wsol_reserves.is_empty() {
        return Err(
            "SCAN_BASE_CURRENCY=SOL requires an active, flash-loanable Kamino WSOL reserve".into(),
        );
    }
    Ok(wsol_reserves)
}
