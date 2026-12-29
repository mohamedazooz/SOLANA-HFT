//! Wallet ATA inventory manager (bot app layer; the only owner of the
//! `getTokenAccountsByOwner` / `getBalance` RPC calls for this feature).
//!
//! Startup fetch builds the cache keyed by (owner, mint, token program)
//! for both SPL Token and Token-2022. Execution planning consumes it via
//! [`AtaInventoryManager::ensure_setup_funded`]; cycle validation refreshes
//! it from fresh account snapshots, and a successful finalized transaction
//! triggers a full refetch. ATA rent is reported in
//! [`arb_tx::AtaAccountingMetrics`] and is never deducted from route
//! trading profit anywhere in the scanner, optimizer, or executor.

use arb_tx::{
    assumed_token_account_space, dedupe_requirements, rent_exempt_lamports, AtaAccountingMetrics,
    AtaInventory, AtaInventoryEntry, AtaKey, AtaRequirement, DustCleanupPlan, DustCleanupPolicy,
    CLASSIC_TOKEN_PROGRAM_ID, TOKEN_2022_PROGRAM_ID,
};
use solana_client::rpc_client::RpcClient;
use solana_client::rpc_request::TokenAccountsFilter;
use solana_client::rpc_response::RpcKeyedAccount;
use solana_pubkey::Pubkey;
use std::str::FromStr;
use std::sync::Mutex;
use tracing::{info, warn};

const TOKEN_PROGRAMS: [Pubkey; 2] = [CLASSIC_TOKEN_PROGRAM_ID, TOKEN_2022_PROGRAM_ID];

/// Thread-safe wallet ATA inventory plus the universe it tracks.
pub(crate) struct AtaInventoryManager {
    wallet: Pubkey,
    rpc_urls: Vec<String>,
    universe: Vec<AtaRequirement>,
    inventory: Mutex<AtaInventory>,
}

impl AtaInventoryManager {
    /// Manager for `wallet` over the deduplicated execution universe.
    pub(crate) fn new(
        wallet: Pubkey,
        rpc_urls: Vec<String>,
        universe: Vec<AtaRequirement>,
    ) -> Self {
        Self {
            wallet,
            rpc_urls,
            universe: dedupe_requirements(&universe),
            inventory: Mutex::new(AtaInventory::new(wallet)),
        }
    }

    /// Configured execution-universe requirements (deduplicated).
    /// Reporting surface; exercised by tests and future metrics wiring.
    #[allow(dead_code)]
    pub(crate) fn universe(&self) -> &[AtaRequirement] {
        &self.universe
    }

    /// Snapshot clone of the current inventory.
    pub(crate) fn snapshot(&self) -> AtaInventory {
        self.inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Separated accounting metrics for the current inventory.
    /// Reporting surface; exercised by tests and future metrics wiring.
    #[allow(dead_code)]
    pub(crate) fn metrics(
        &self,
        trading_net_profit_lamports: Option<i128>,
    ) -> AtaAccountingMetrics {
        self.snapshot()
            .metrics(trading_net_profit_lamports, &self.universe)
    }

    /// Fetch every SPL Token and Token-2022 account of the wallet and
    /// rebuild the cache, marking universe ATAs without an account as
    /// missing. Recovered-rent accounting is carried across rebuilds.
    /// Returns the metrics summary implied by the fetched state.
    pub(crate) fn refresh_from_rpc(&self) -> Result<AtaAccountingMetrics, String> {
        let mut fresh = AtaInventory::new(self.wallet);
        let mut fetched_any = false;
        for program in TOKEN_PROGRAMS {
            match self.fetch_program_accounts(program) {
                Ok(entries) => {
                    fetched_any = true;
                    for entry in entries {
                        fresh.record(entry);
                    }
                }
                Err(error) => {
                    warn!(wallet = %self.wallet, token_program = %program, error = %error,
                        "ATA inventory fetch failed for token program; entries for it stay unknown this refresh");
                }
            }
        }
        if !fetched_any {
            return Err("ATA inventory fetch failed for both token programs".to_string());
        }
        for requirement in &self.universe {
            if !fresh.exists(&requirement.key) {
                fresh.record(AtaInventoryEntry::missing(requirement.key));
            }
        }
        let recovered = self.snapshot().recovered_rent_lamports();
        fresh.record_recovered_rent(recovered);
        let metrics = fresh.metrics(None, &self.universe);
        *self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = fresh;
        info!(
            wallet = %self.wallet,
            active_ata_count = metrics.active_ata_count,
            missing_ata_count = self
                .snapshot()
                .missing_requirements(&self.universe)
                .len(),
            wallet_locked_rent_lamports = metrics.wallet_locked_rent_lamports,
            missing_ata_creation_funding_lamports = metrics.missing_ata_creation_funding_lamports,
            recovered_rent_lamports = metrics.recovered_rent_lamports,
            dust_token_accounts = metrics.dust_token_accounts,
            "wallet ATA inventory refreshed (rent tracked separately from trading PnL)"
        );
        Ok(metrics)
    }

    /// Refresh after a successful finalized transaction (best-effort:
    /// failures are logged by the caller path, never conflated with PnL).
    pub(crate) fn refresh_after_success(&self) {
        if let Err(error) = self.refresh_from_rpc() {
            warn!(error = %error, "post-transaction ATA inventory refresh failed; next cycle snapshot validation remains authoritative");
        }
    }

    /// Fold fresh cycle-validation snapshots into the cache: expected
    /// `(ata, mint, token_program)` tuples present in `by_key` become
    /// existing entries (balance/state parsed from raw account data,
    /// lamports estimated at the rent-exempt minimum for the assumed
    /// space since snapshots carry no lamport field); absent tuples are
    /// recorded missing.
    pub(crate) fn observe_snapshots(
        &self,
        expected: &[(Pubkey, Pubkey, Pubkey)],
        by_key: &std::collections::HashMap<Pubkey, arb_types::AccountSnapshot>,
    ) {
        let mut inventory = self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (ata, mint, program) in expected {
            let key = AtaKey::new(self.wallet, *mint, *program);
            match by_key.get(ata) {
                Some(snapshot) if snapshot.data.len() >= 165 => {
                    let balance =
                        u64::from_le_bytes(snapshot.data[64..72].try_into().unwrap_or([0u8; 8]));
                    let mut entry = AtaInventoryEntry::existing(
                        key,
                        *ata,
                        Some(balance),
                        Some(snapshot.data[108]),
                        rent_exempt_lamports(assumed_token_account_space(program)),
                    );
                    entry.close_restricted = key.is_token_2022()
                        && inventory
                            .get(&key)
                            .is_some_and(|prior| prior.close_restricted);
                    inventory.record(entry);
                }
                _ => {
                    inventory.record(AtaInventoryEntry::missing(key));
                }
            }
        }
    }

    /// Wallet SOL lamports via the first reachable configured RPC.
    pub(crate) fn fetch_wallet_lamports(&self) -> Result<u64, String> {
        let mut last_error = None;
        for url in &self.rpc_urls {
            match RpcClient::new(url.clone()).get_balance(&self.wallet) {
                Ok(lamports) => return Ok(lamports),
                Err(error) => last_error = Some(error.to_string()),
            }
        }
        Err(last_error.unwrap_or_else(|| "no RPC url configured".to_string()))
    }

    /// Execution-readiness gate for a validate step's ATA setup
    /// instructions: when creation instructions exist, wallet SOL must
    /// cover their rent-exempt funding. With no setup instructions this is
    /// a no-op (no RPC call, zero additional funding). Funding failure is
    /// an execution-readiness error, never a profit verdict.
    pub(crate) fn ensure_setup_funded(
        &self,
        setup_instructions: &[solana_sdk::instruction::Instruction],
    ) -> Result<(), String> {
        if setup_instructions.is_empty() {
            return Ok(());
        }
        let mut funding = 0u64;
        let mut missing = 0usize;
        for instruction in setup_instructions {
            let Some(meta) = instruction.accounts.get(5) else {
                continue;
            };
            funding = funding.saturating_add(rent_exempt_lamports(assumed_token_account_space(
                &meta.pubkey,
            )));
            missing += 1;
        }
        if missing == 0 {
            return Ok(());
        }
        let available = self.fetch_wallet_lamports()?;
        let plan = arb_tx::AtaSetupPlan {
            missing: Vec::new(),
            funding_lamports: funding,
        };
        plan.ensure_funded_with_count(available, missing)
            .map_err(|error| error.to_string())
    }

    /// Dust cleanup plan over the current inventory. Protected keys are
    /// the configured universe (active strategies/routes). Plan only:
    /// nothing is submitted by this manager.
    pub(crate) fn dust_cleanup_plan(
        &self,
        estimated_fee_lamports: u64,
    ) -> Result<DustCleanupPlan, String> {
        let protected: std::collections::HashSet<AtaKey> = self
            .universe
            .iter()
            .map(|requirement| requirement.key)
            .collect();
        let policy = DustCleanupPolicy {
            protected,
            min_recoverable_lamports: 0,
            estimated_fee_lamports,
        };
        DustCleanupPlan::build(&self.snapshot(), &policy)
    }

    fn fetch_program_accounts(&self, program: Pubkey) -> Result<Vec<AtaInventoryEntry>, String> {
        let mut last_error = None;
        for url in &self.rpc_urls {
            let client = RpcClient::new(url.clone());
            let filter = TokenAccountsFilter::ProgramId(program);
            match client.get_token_accounts_by_owner(&self.wallet, filter) {
                Ok(accounts) => {
                    let mut entries = Vec::with_capacity(accounts.len());
                    for account in accounts {
                        if let Some(entry) = parse_ui_token_account(&account, program, &self.wallet)
                        {
                            entries.push(entry);
                        }
                    }
                    return Ok(entries);
                }
                Err(error) => last_error = Some(error.to_string()),
            }
        }
        Err(last_error.unwrap_or_else(|| "no RPC url configured".to_string()))
    }
}

/// Parse one `getTokenAccountsByOwner` parsed-data account into an
/// inventory entry. Returns `None` for malformed accounts (skipped, never
/// guessed). Token-2022 accounts carrying extensions are marked
/// close-restricted (fail closed) until their extension set is reviewed.
fn parse_ui_token_account(
    account: &RpcKeyedAccount,
    token_program: Pubkey,
    wallet: &Pubkey,
) -> Option<AtaInventoryEntry> {
    let parsed = match &account.account.data {
        solana_account_decoder_client_types::UiAccountData::Json(parsed) => &parsed.parsed,
        _ => return None,
    };
    let info = parsed.get("info")?;
    let mint = Pubkey::from_str(info.get("mint")?.as_str()?).ok()?;
    let owner = Pubkey::from_str(info.get("owner")?.as_str()?).ok()?;
    if owner != *wallet {
        // The RPC filter already scoped by owner; a mismatch is malformed.
        // (`AtaInventory::record` rejects foreign owners as a second line.)
        return None;
    }
    let amount: u64 = info
        .get("tokenAmount")?
        .get("amount")?
        .as_str()?
        .parse()
        .ok()?;
    let state = match info.get("state").and_then(|v| v.as_str()) {
        Some("initialized") => Some(1u8),
        Some("frozen") => Some(2u8),
        Some("uninitialized") => Some(0u8),
        _ => None,
    };
    let has_extensions = info
        .get("extensions")
        .and_then(|v| v.as_array())
        .is_some_and(|extensions| !extensions.is_empty());
    let key = AtaKey::new(owner, mint, token_program);
    let address = Pubkey::from_str(&account.pubkey).ok()?;
    let mut entry =
        AtaInventoryEntry::existing(key, address, Some(amount), state, account.account.lamports);
    entry.close_restricted = token_program == TOKEN_2022_PROGRAM_ID && has_extensions;
    Some(entry)
}

/// Resolve token programs for universe mints via mint account snapshots
/// (owner program). Mints whose snapshot is missing/unfetchable are
/// skipped (never guessed as classic or Token-2022).
/// Snapshot-fetch callback shape for universe resolution.
pub(crate) type AccountSnapshotFetch<'a> =
    dyn Fn(&[Pubkey]) -> Result<Vec<arb_types::AccountSnapshot>, String> + 'a;

pub(crate) fn resolve_universe_requirements(
    wallet: Pubkey,
    mints: &[Pubkey],
    fetch: &AccountSnapshotFetch<'_>,
) -> Vec<AtaRequirement> {
    let mut unique: Vec<Pubkey> = mints.to_vec();
    unique.sort_unstable();
    unique.dedup();
    let mut requirements = Vec::with_capacity(unique.len());
    for chunk in unique.chunks(80) {
        let snapshots = match fetch(chunk) {
            Ok(snapshots) => snapshots,
            Err(error) => {
                warn!(error = %error, requested = chunk.len(),
                    "mint snapshot fetch failed while resolving ATA universe; those mints are skipped this startup");
                continue;
            }
        };
        for snapshot in &snapshots {
            if snapshot.owner == CLASSIC_TOKEN_PROGRAM_ID || snapshot.owner == TOKEN_2022_PROGRAM_ID
            {
                requirements.push(AtaRequirement::new(wallet, snapshot.pubkey, snapshot.owner));
            } else {
                warn!(mint = %snapshot.pubkey, owner = %snapshot.owner,
                    "mint owned by unsupported token program; excluded from ATA universe");
            }
        }
    }
    dedupe_requirements(&requirements)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(
        ata: Pubkey,
        mint: Pubkey,
        wallet: Pubkey,
        program: Pubkey,
        balance: u64,
        state: u8,
    ) -> arb_types::AccountSnapshot {
        let mut data = vec![0u8; 165];
        data[0..32].copy_from_slice(mint.as_ref());
        data[32..64].copy_from_slice(wallet.as_ref());
        data[64..72].copy_from_slice(&balance.to_le_bytes());
        data[108] = state;
        arb_types::AccountSnapshot {
            pubkey: ata,
            owner: program,
            data: std::sync::Arc::from(data.into_boxed_slice()),
            slot: arb_types::Slot(1),
            write_version: arb_types::WriteVersion(1),
            provider: arb_types::ProviderId::new("ata-inventory-test"),
            received_at_ns: arb_types::UnixTimestampNs(0),
        }
    }

    #[test]
    fn observe_snapshots_records_existing_and_missing() {
        let wallet = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let ata = arb_tx::derive_ata_address(&wallet, &mint, &CLASSIC_TOKEN_PROGRAM_ID);
        let manager = AtaInventoryManager::new(wallet, Vec::new(), Vec::new());
        let by_key: std::collections::HashMap<_, _> = [(
            ata,
            snapshot(ata, mint, wallet, CLASSIC_TOKEN_PROGRAM_ID, 7, 1),
        )]
        .into_iter()
        .collect();
        manager.observe_snapshots(&[(ata, mint, CLASSIC_TOKEN_PROGRAM_ID)], &by_key);
        let entry = manager
            .snapshot()
            .get(&AtaKey::new(wallet, mint, CLASSIC_TOKEN_PROGRAM_ID))
            .unwrap()
            .clone();
        assert!(entry.exists);
        assert_eq!(entry.balance_raw, Some(7));

        let empty: std::collections::HashMap<Pubkey, arb_types::AccountSnapshot> =
            std::collections::HashMap::new();
        manager.observe_snapshots(&[(ata, mint, CLASSIC_TOKEN_PROGRAM_ID)], &empty);
        assert!(
            !manager
                .snapshot()
                .get(&AtaKey::new(wallet, mint, CLASSIC_TOKEN_PROGRAM_ID))
                .unwrap()
                .exists
        );
    }

    #[test]
    fn universe_requirements_deduplicate_across_routes() {
        let wallet = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let manager = AtaInventoryManager::new(
            wallet,
            Vec::new(),
            vec![
                AtaRequirement::new(wallet, mint, CLASSIC_TOKEN_PROGRAM_ID),
                AtaRequirement::new(wallet, mint, CLASSIC_TOKEN_PROGRAM_ID),
                AtaRequirement::new(wallet, mint, TOKEN_2022_PROGRAM_ID),
            ],
        );
        assert_eq!(manager.universe().len(), 2);
        let metrics = manager.metrics(Some(0));
        // Two missing (classic + T22), zero trading deduction.
        assert_eq!(metrics.trading_net_profit_lamports, Some(0));
        assert!(metrics.missing_ata_creation_funding_lamports > 0);
        assert_eq!(metrics.active_ata_count, 0);
    }

    #[test]
    fn empty_setup_needs_no_funding_check() {
        let manager = AtaInventoryManager::new(Pubkey::new_unique(), Vec::new(), Vec::new());
        assert!(manager.ensure_setup_funded(&[]).is_ok());
    }
}
