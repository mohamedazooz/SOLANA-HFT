//! Loan-mint valuation from Kamino reserve prices already in the account store.
//! Pool swap prices stay inside each DEX quote. This oracle only converts
//! lamport costs into the borrowed mint.

use crate::universe::InventoryReserve;
use arb_errors::{ArbError, ArbResult, StateError};
use arb_kamino_klend::{raw_units_per_lamport, KaminoKlendAdapter};
use arb_state::AccountStore;
use arb_strategy::costs::{OracleQuote, PriceOracle, WSOL_MINT};
use arb_strategy::ArbLoop;
use solana_pubkey::Pubkey;
use std::collections::HashMap;
use std::sync::Arc;

pub(crate) struct KaminoSnapshotOracle {
    store: Arc<AccountStore>,
    adapter: KaminoKlendAdapter,
    wsol_reserve: Option<Pubkey>,
    by_mint: HashMap<Pubkey, Pubkey>,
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
        let mut by_mint = HashMap::new();
        let mut wsol_reserve = None;
        // `select_route_starts` returns a deterministic (mint, reserve) order;
        // use the first reserve for each mint as the conservative price source.
        for reserve in reserves {
            by_mint.entry(reserve.mint).or_insert(reserve.key);
            if reserve.mint == WSOL_MINT && wsol_reserve.is_none() {
                wsol_reserve = Some(reserve.key);
            }
        }
        for loop_def in loops {
            by_mint
                .entry(loop_def.loan_mint)
                .or_insert(loop_def.flash_reserve);
            if loop_def.loan_mint == WSOL_MINT && wsol_reserve.is_none() {
                wsol_reserve = Some(loop_def.flash_reserve);
            }
        }
        Self {
            store,
            adapter,
            wsol_reserve,
            by_mint,
            max_age_ms,
        }
    }
}

impl PriceOracle for KaminoSnapshotOracle {
    fn quote_lamports_to_loan(
        &self,
        loan_mint: &Pubkey,
        slot: u64,
        now_ms: u64,
    ) -> ArbResult<OracleQuote> {
        if *loan_mint == WSOL_MINT {
            return Ok(OracleQuote::wsol_identity(slot, now_ms));
        }
        let reserve_key = self.by_mint.get(loan_mint).ok_or_else(|| {
            ArbError::State(StateError::MissingSnapshot(format!(
                "no Kamino reserve for loan mint {loan_mint}"
            )))
        })?;
        let wsol_key = self.wsol_reserve.ok_or_else(|| {
            ArbError::Protocol(
                "non-WSOL loan mint needs a monitored WSOL Kamino reserve for the price ratio"
                    .into(),
            )
        })?;
        let loan_snap = self
            .store
            .get(reserve_key)
            .ok_or_else(|| ArbError::State(StateError::MissingSnapshot(reserve_key.to_string())))?;
        let wsol_snap = self
            .store
            .get(&wsol_key)
            .ok_or_else(|| ArbError::State(StateError::MissingSnapshot(wsol_key.to_string())))?;
        let loan = self.adapter.decode_reserve(&loan_snap)?;
        let wsol = self.adapter.decode_reserve(&wsol_snap)?;
        let now_unix = i64::try_from(now_ms / 1_000).unwrap_or(i64::MAX);
        let max_age_secs = self.max_age_ms / 1_000;
        let (price_num, price_den) = raw_units_per_lamport(&wsol, &loan, now_unix, max_age_secs)?;
        Ok(OracleQuote {
            price_num,
            price_den,
            confidence_bps: 0,
            slot,
            timestamp_ms: now_ms,
            source: "kamino-reserve".to_string(),
            oracle_id: reserve_key.to_string(),
        })
    }
}
