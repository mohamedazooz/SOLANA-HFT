//! Loan-mint valuation from Kamino reserve prices already captured by the
//! account store. The route's exact flash-loan reserve is used for the borrowed
//! mint; the freshest coherent WSOL reserve is selected as the price anchor.

use crate::universe::InventoryReserve;
use arb_errors::{ArbError, ArbResult, StateError};
use arb_kamino_klend::{raw_units_per_lamport, KaminoKlendAdapter};
use arb_state::AccountStore;
use arb_strategy::costs::{OracleQuote, PriceOracle, WSOL_MINT};
use arb_strategy::ArbLoop;
use klend_interface::state::Reserve;
use solana_pubkey::Pubkey;
use std::sync::Arc;

pub(crate) struct KaminoSnapshotOracle {
    store: Arc<AccountStore>,
    adapter: KaminoKlendAdapter,
    wsol_reserves: Vec<Pubkey>,
    max_age_ms: u64,
}

impl KaminoSnapshotOracle {
    pub(crate) fn new(
        store: Arc<AccountStore>,
        adapter: KaminoKlendAdapter,
        loops: &[ArbLoop],
        reserves: &[InventoryReserve],
        max_age_ms: u64,
    ) -> Self {
        let mut wsol_reserves = reserves
            .iter()
            .filter(|reserve| reserve.mint == WSOL_MINT)
            .map(|reserve| reserve.key)
            .collect::<Vec<_>>();
        wsol_reserves.extend(
            loops
                .iter()
                .filter(|loop_def| loop_def.loan_mint == WSOL_MINT)
                .map(|loop_def| loop_def.flash_reserve),
        );
        wsol_reserves.sort_unstable();
        wsol_reserves.dedup();
        Self {
            store,
            adapter,
            wsol_reserves,
            max_age_ms,
        }
    }
}

impl PriceOracle for KaminoSnapshotOracle {
    fn quote_lamports_to_loan(
        &self,
        loan_mint: &Pubkey,
        loan_reserve: &Pubkey,
        slot: u64,
        now_ms: u64,
        cluster_unix_timestamp: i64,
    ) -> ArbResult<OracleQuote> {
        if *loan_mint == WSOL_MINT {
            return Ok(OracleQuote::wsol_identity(slot, now_ms));
        }
        if self.max_age_ms < 1_000 {
            return Err(ArbError::Protocol(format!(
                "MAX_PRICE_AGE_MS={} is below Kamino's 1-second timestamp precision",
                self.max_age_ms
            )));
        }

        let loan_snap = self.store.get(loan_reserve).ok_or_else(|| {
            ArbError::State(StateError::MissingSnapshot(loan_reserve.to_string()))
        })?;
        if loan_snap.slot.0 > slot {
            return Err(ArbError::State(StateError::Incoherent(format!(
                "loan reserve {loan_reserve} snapshot slot {} is newer than route slot {slot}",
                loan_snap.slot.0
            ))));
        }
        let loan = self.adapter.decode_reserve(&loan_snap)?;
        if loan.liquidity.mint_pubkey != *loan_mint {
            return Err(ArbError::Protocol(format!(
                "Kamino loan reserve {loan_reserve} mint {} does not match route loan mint {loan_mint}",
                loan.liquidity.mint_pubkey
            )));
        }

        let max_age_secs = self.max_age_ms / 1_000;
        let mut selected: Option<(Pubkey, Reserve, i64)> = None;
        let mut missing = 0usize;
        let mut future = 0usize;
        let mut stale_or_zero = 0usize;
        let mut decode_failed = 0usize;
        for key in &self.wsol_reserves {
            let Some(snapshot) = self.store.get(key) else {
                missing += 1;
                continue;
            };
            if snapshot.slot.0 > slot {
                future += 1;
                continue;
            }
            let reserve = match self.adapter.decode_reserve(&snapshot) {
                Ok(reserve) => reserve,
                Err(_) => {
                    decode_failed += 1;
                    continue;
                }
            };
            if reserve.liquidity.mint_pubkey != WSOL_MINT {
                decode_failed += 1;
                continue;
            }
            let updated =
                i64::try_from(reserve.liquidity.market_price_last_updated_ts).unwrap_or(0);
            if !reserve_price_is_fresh(
                reserve.market_price(),
                updated,
                cluster_unix_timestamp,
                max_age_secs,
            ) {
                stale_or_zero += 1;
                continue;
            }
            if selected
                .as_ref()
                .is_none_or(|(_, _, current_updated)| updated > *current_updated)
            {
                selected = Some((*key, reserve, updated));
            }
        }

        let (wsol_key, wsol, _) = selected.ok_or_else(|| {
            ArbError::Protocol(format!(
                "no fresh Kamino WSOL market-price reserve for route slot {slot}: candidates={}, missing={missing}, future={future}, stale_or_zero={stale_or_zero}, decode_failed={decode_failed}, max_age_secs={max_age_secs}",
                self.wsol_reserves.len()
            ))
        })?;
        let (price_num, price_den) =
            raw_units_per_lamport(&wsol, &loan, cluster_unix_timestamp, max_age_secs)?;
        Ok(OracleQuote {
            price_num,
            price_den,
            confidence_bps: 0,
            slot,
            timestamp_ms: now_ms,
            source: "kamino-reserve".to_string(),
            oracle_id: format!("loan={loan_reserve};wsol={wsol_key}"),
        })
    }
}

fn reserve_price_is_fresh(price: u128, updated_at: i64, now: i64, max_age_secs: u64) -> bool {
    if price == 0 || updated_at <= 0 {
        return false;
    }
    let age = now.saturating_sub(updated_at);
    age >= 0 && u64::try_from(age).is_ok_and(|seconds| seconds <= max_age_secs)
}

#[cfg(test)]
mod tests {
    use super::reserve_price_is_fresh;

    #[test]
    fn kamino_price_freshness_uses_cluster_clock_not_host_clock() {
        let reserve_updated_at = 1_700_000_000;
        let cluster_clock = reserve_updated_at + 2;
        let host_clock = cluster_clock + 3_600;
        assert!(reserve_price_is_fresh(
            1,
            reserve_updated_at,
            cluster_clock,
            30
        ));
        assert!(!reserve_price_is_fresh(
            1,
            reserve_updated_at,
            host_clock,
            30
        ));
        assert!(!reserve_price_is_fresh(
            0,
            reserve_updated_at,
            cluster_clock,
            30
        ));
        assert!(!reserve_price_is_fresh(
            1,
            cluster_clock + 1,
            cluster_clock,
            30
        ));
    }
}
