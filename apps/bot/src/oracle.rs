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
use std::collections::HashMap;
use std::sync::Arc;

pub(crate) struct KaminoSnapshotOracle {
    store: Arc<AccountStore>,
    adapter: KaminoKlendAdapter,
    wsol_reserves: Vec<Pubkey>,
    reserves_by_mint: HashMap<Pubkey, Vec<Pubkey>>,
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

        let mut reserves_by_mint: HashMap<Pubkey, Vec<Pubkey>> = HashMap::new();
        for reserve in reserves {
            reserves_by_mint
                .entry(reserve.mint)
                .or_default()
                .push(reserve.key);
        }
        for loop_def in loops {
            reserves_by_mint
                .entry(loop_def.loan_mint)
                .or_default()
                .push(loop_def.flash_reserve);
        }
        for keys in reserves_by_mint.values_mut() {
            keys.sort_unstable();
            keys.dedup();
        }

        Self {
            store,
            adapter,
            wsol_reserves,
            reserves_by_mint,
            max_age_ms,
        }
    }

    fn select_freshest_reserve(
        &self,
        mint: &Pubkey,
        candidates: &[Pubkey],
        slot: u64,
        cluster_unix_timestamp: i64,
        max_age_secs: u64,
    ) -> ArbResult<(Pubkey, Reserve)> {
        let mut selected: Option<(Pubkey, Reserve, i64)> = None;
        let mut missing = 0usize;
        let mut future = 0usize;
        let mut stale_or_zero = 0usize;
        let mut decode_failed = 0usize;
        for key in candidates {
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
            if reserve.liquidity.mint_pubkey != *mint {
                decode_failed += 1;
                continue;
            }
            let Ok(updated) = i64::try_from(reserve.liquidity.market_price_last_updated_ts) else {
                decode_failed += 1;
                continue;
            };
            let effective_max_age_secs = effective_price_max_age_secs(
                reserve.config.token_info.max_age_price_seconds,
                max_age_secs,
            );
            if !reserve_price_is_fresh(
                reserve.market_price(),
                updated,
                cluster_unix_timestamp,
                effective_max_age_secs,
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

        selected
            .map(|(key, reserve, _)| (key, reserve))
            .ok_or_else(|| {
                ArbError::Protocol(format!(
                    "no fresh Kamino reserve market price for mint {mint} at route slot {slot}: candidates={}, missing={missing}, future={future}, stale_or_zero={stale_or_zero}, decode_failed={decode_failed}, max_age_secs={max_age_secs}",
                    candidates.len()
                ))
            })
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
        let (wsol_key, wsol) = self.select_freshest_reserve(
            &WSOL_MINT,
            &self.wsol_reserves,
            slot,
            cluster_unix_timestamp,
            max_age_secs,
        )?;
        let loan_effective_max_age_secs = effective_price_max_age_secs(
            loan.config.token_info.max_age_price_seconds,
            max_age_secs,
        );
        let loan_is_fresh =
            i64::try_from(loan.liquidity.market_price_last_updated_ts).is_ok_and(|updated| {
                reserve_price_is_fresh(
                    loan.market_price(),
                    updated,
                    cluster_unix_timestamp,
                    loan_effective_max_age_secs,
                )
            });
        let (loan_price_key, loan_price_reserve) = if loan_is_fresh {
            (*loan_reserve, loan)
        } else if let Some(candidates) = self.reserves_by_mint.get(loan_mint) {
            self.select_freshest_reserve(
                loan_mint,
                candidates,
                slot,
                cluster_unix_timestamp,
                max_age_secs,
            )
            .unwrap_or((*loan_reserve, loan))
        } else {
            (*loan_reserve, loan)
        };
        let (price_num, price_den) = raw_units_per_lamport(
            &wsol,
            &loan_price_reserve,
            cluster_unix_timestamp,
            max_age_secs,
        )?;
        Ok(OracleQuote {
            price_num,
            price_den,
            confidence_bps: 0,
            slot,
            timestamp_ms: now_ms,
            source: "kamino-reserve".to_string(),
            oracle_id: format!("loan={loan_price_key};wsol={wsol_key}"),
        })
    }
}

/// Effective freshness bound for one reserve: the protocol's own
/// `max_age_price_seconds` (enforced on-chain by Kamino), tightened by
/// the operator's local cap when one is configured (`0` = protocol only).
/// Mirrors `fresh_price` in the Kamino adapter so anchor selection and
/// pricing agree on which reserves are usable.
fn effective_price_max_age_secs(protocol_max_age_secs: u64, local_max_age_secs: u64) -> u64 {
    if local_max_age_secs == 0 {
        protocol_max_age_secs
    } else {
        protocol_max_age_secs.min(local_max_age_secs)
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
    use super::{effective_price_max_age_secs, reserve_price_is_fresh};

    #[test]
    fn effective_price_age_bound_is_protocol_capped_by_local() {
        assert_eq!(effective_price_max_age_secs(300, 0), 300);
        assert_eq!(effective_price_max_age_secs(300, 60), 60);
        assert_eq!(effective_price_max_age_secs(120, 300), 120);
        assert_eq!(effective_price_max_age_secs(0, 60), 0);
    }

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
