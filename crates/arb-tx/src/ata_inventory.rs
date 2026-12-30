//! Wallet ATA inventory: pure owner/mint/token-program accounting with no
//! RPC ownership (the bot app layer fetches snapshots into this cache).
//!
//! Invariants this module enforces:
//! - ATA rent is wallet state, never a route trading cost. Nothing here is
//!   subtracted from `net_profit_raw` anywhere; creation funding and locked
//!   rent are reported separately from trading PnL.
//! - Requirements are deduplicated by `(owner, mint, token program)`, so
//!   multi-hop/multi-route reuse of one mint yields one requirement.
//! - Only genuinely missing accounts get creation instructions, always the
//!   idempotent associated-token variant for persistent accounts.
//! - Dust cleanup closes only zero-balance, unprotected, unrestricted
//!   accounts; WSOL accounts instead recover all lamports (wrapped SOL +
//!   rent) through the token program's native close semantics.

use solana_instruction::Instruction;
use solana_pubkey::Pubkey;
use std::collections::{BTreeMap, HashSet};
use std::fmt;

/// Classic SPL Token account data length in bytes.
pub const CLASSIC_TOKEN_ACCOUNT_SPACE: u64 = 165;
/// Conservative Token-2022 account space (165 + extension headroom) used
/// only when the exact TLV length of the mint is unknown. Callers that know
/// the real length pass it via [`AtaRequirement::with_space`].
pub const TOKEN_2022_ASSUMED_ACCOUNT_SPACE: u64 = 421;
/// Wrapped SOL mint (native token account; closing returns all lamports).
pub const WSOL_MINT: Pubkey = Pubkey::from_str_const("So11111111111111111111111111111111111111112");
/// Classic SPL Token program id.
pub const CLASSIC_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
/// Token-2022 program id.
pub const TOKEN_2022_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");

const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

/// Deterministic associated token account address for owner/mint/program.
pub fn derive_ata_address(owner: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[owner.as_ref(), token_program.as_ref(), mint.as_ref()],
        &ASSOCIATED_TOKEN_PROGRAM_ID,
    )
    .0
}

/// Assumed account space for rent purposes when the exact length is unknown:
/// exact 165 for classic SPL, conservative headroom for Token-2022.
pub fn assumed_token_account_space(token_program: &Pubkey) -> u64 {
    if *token_program == TOKEN_2022_PROGRAM_ID {
        TOKEN_2022_ASSUMED_ACCOUNT_SPACE
    } else {
        CLASSIC_TOKEN_ACCOUNT_SPACE
    }
}

/// Rent-exempt minimum balance for an account of `space_bytes`.
pub fn rent_exempt_lamports(space_bytes: u64) -> u64 {
    solana_sdk::rent::Rent::default()
        .minimum_balance(usize::try_from(space_bytes).unwrap_or(usize::MAX))
}

/// Identity of one associated token account: owner + mint + token program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AtaKey {
    /// Token account authority / ATA owner.
    pub owner: Pubkey,
    /// Mint of the token account.
    pub mint: Pubkey,
    /// Owning token program (classic SPL Token or Token-2022).
    pub token_program: Pubkey,
}

impl AtaKey {
    /// Build a key from its three identity components.
    pub fn new(owner: Pubkey, mint: Pubkey, token_program: Pubkey) -> Self {
        Self {
            owner,
            mint,
            token_program,
        }
    }

    /// Derived ATA address for this key.
    pub fn address(&self) -> Pubkey {
        derive_ata_address(&self.owner, &self.mint, &self.token_program)
    }

    /// Whether this key uses the Token-2022 program.
    pub fn is_token_2022(&self) -> bool {
        self.token_program == TOKEN_2022_PROGRAM_ID
    }
}

/// One route-universe requirement: an ATA that execution may need, plus the
/// account space used for its creation-funding estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AtaRequirement {
    /// ATA identity (owner, mint, token program).
    pub key: AtaKey,
    /// Account space in bytes for rent-exempt funding estimates.
    pub account_space_bytes: u64,
}

impl AtaRequirement {
    /// Requirement with the conservative assumed space for its program.
    pub fn new(owner: Pubkey, mint: Pubkey, token_program: Pubkey) -> Self {
        Self {
            key: AtaKey::new(owner, mint, token_program),
            account_space_bytes: assumed_token_account_space(&token_program),
        }
    }

    /// Requirement with an explicit space (e.g. exact Token-2022 TLV len).
    pub fn with_space(owner: Pubkey, mint: Pubkey, token_program: Pubkey, space: u64) -> Self {
        Self {
            key: AtaKey::new(owner, mint, token_program),
            account_space_bytes: space,
        }
    }

    /// Derived ATA address.
    pub fn address(&self) -> Pubkey {
        self.key.address()
    }

    /// Rent-exempt lamports required to create this account.
    pub fn creation_rent_lamports(&self) -> u64 {
        rent_exempt_lamports(self.account_space_bytes)
    }
}

/// Deduplicate requirements by ATA identity, preserving first-seen order.
pub fn dedupe_requirements(requirements: &[AtaRequirement]) -> Vec<AtaRequirement> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(requirements.len());
    for requirement in requirements {
        if seen.insert(requirement.key) {
            out.push(*requirement);
        }
    }
    out
}

/// Snapshot of one wallet token account as observed by the bot RPC layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtaInventoryEntry {
    /// ATA identity (owner, mint, token program).
    pub key: AtaKey,
    /// On-chain account address (the derived ATA for ATA entries).
    pub address: Pubkey,
    /// Whether the account exists on-chain.
    pub exists: bool,
    /// Raw token balance; `None` when unknown (fail-closed for cleanup).
    pub balance_raw: Option<u64>,
    /// SPL token account state byte: 0 uninitialized, 1 initialized, 2 frozen.
    pub state: Option<u8>,
    /// Lamports held by the account (rent, plus wrapped SOL for WSOL).
    pub lamports: u64,
    /// True when extensions/account state restrict closing (e.g. a
    /// Token-2022 account carrying extensions the cleanup service does not
    /// clear). Set by the fetching layer; cleanup fails closed on it.
    pub close_restricted: bool,
}

impl AtaInventoryEntry {
    /// An existing account as fetched from RPC.
    pub fn existing(
        key: AtaKey,
        address: Pubkey,
        balance_raw: Option<u64>,
        state: Option<u8>,
        lamports: u64,
    ) -> Self {
        Self {
            key,
            address,
            exists: true,
            balance_raw,
            state,
            lamports,
            close_restricted: false,
        }
    }

    /// A known-missing account (requirement with no on-chain account).
    pub fn missing(key: AtaKey) -> Self {
        let address = key.address();
        Self {
            key,
            address,
            exists: false,
            balance_raw: Some(0),
            state: None,
            lamports: 0,
            close_restricted: false,
        }
    }

    /// Whether this entry's address is the canonical ATA for its key.
    pub fn is_canonical_ata(&self) -> bool {
        self.address == self.key.address()
    }
}

/// Wallet-level ATA cache keyed by `(owner, mint, token program)`.
#[derive(Debug, Clone, Default)]
pub struct AtaInventory {
    owner: Pubkey,
    entries: BTreeMap<AtaKey, AtaInventoryEntry>,
    recovered_rent_lamports: u64,
}

impl AtaInventory {
    /// Empty inventory for `owner`.
    pub fn new(owner: Pubkey) -> Self {
        Self {
            owner,
            entries: BTreeMap::new(),
            recovered_rent_lamports: 0,
        }
    }

    /// Wallet owner of this inventory.
    pub fn owner(&self) -> Pubkey {
        self.owner
    }

    /// All entries, in key order.
    pub fn entries(&self) -> impl Iterator<Item = &AtaInventoryEntry> {
        self.entries.values()
    }

    /// Entry for one key, if observed.
    pub fn get(&self, key: &AtaKey) -> Option<&AtaInventoryEntry> {
        self.entries.get(key)
    }

    /// Whether `key` is known to exist and be initialized (state 1).
    /// Unknown state is treated as not usable (fail closed), except that a
    /// fetched entry with no parsed state still counts as existing for
    /// funding purposes via [`Self::exists`].
    pub fn exists(&self, key: &AtaKey) -> bool {
        self.entries.get(key).is_some_and(|entry| entry.exists)
    }

    /// Record an observed/fetched entry. Entries for another owner are
    /// rejected. On a key collision the canonical ATA entry wins over a
    /// plain (non-ATA) token account for the same mint.
    pub fn record(&mut self, entry: AtaInventoryEntry) -> bool {
        if entry.key.owner != self.owner {
            return false;
        }
        match self.entries.get(&entry.key) {
            Some(existing) if existing.is_canonical_ata() && !entry.is_canonical_ata() => false,
            _ => {
                self.entries.insert(entry.key, entry);
                true
            }
        }
    }

    /// Mark a requirement as created on-chain (post-transaction refresh):
    /// exists, zero balance, initialized, rent lamports supplied by caller.
    pub fn record_created(&mut self, requirement: &AtaRequirement, lamports: u64) {
        let mut entry = AtaInventoryEntry::existing(
            requirement.key,
            requirement.address(),
            Some(0),
            Some(1),
            lamports,
        );
        entry.close_restricted = false;
        self.entries.insert(requirement.key, entry);
    }

    /// Forget/mark-missing an account after a confirmed close.
    pub fn record_closed(&mut self, key: &AtaKey) {
        self.entries.insert(*key, AtaInventoryEntry::missing(*key));
    }

    /// Add recovered rent (separate from trading PnL, never netted into it).
    pub fn record_recovered_rent(&mut self, lamports: u64) {
        self.recovered_rent_lamports = self.recovered_rent_lamports.saturating_add(lamports);
    }

    /// Requirements in `requirements` that are not known to exist.
    /// Deduplicated by identity.
    pub fn missing_requirements(&self, requirements: &[AtaRequirement]) -> Vec<AtaRequirement> {
        dedupe_requirements(requirements)
            .into_iter()
            .filter(|requirement| !self.exists(&requirement.key))
            .collect()
    }

    /// Rent-exempt lamports needed to create every missing requirement.
    /// This is wallet funding, never a route-profit deduction.
    pub fn creation_funding_lamports(&self, requirements: &[AtaRequirement]) -> u64 {
        self.missing_requirements(requirements)
            .iter()
            .map(AtaRequirement::creation_rent_lamports)
            .fold(0u64, u64::saturating_add)
    }

    /// Lamports currently locked as rent (plus wrapped SOL for a WSOL
    /// entry) in existing wallet token accounts.
    pub fn locked_rent_lamports(&self) -> u64 {
        self.entries
            .values()
            .filter(|entry| entry.exists)
            .map(|entry| entry.lamports)
            .fold(0u64, u64::saturating_add)
    }

    /// Recovered rent recorded so far (dust cleanup / temporary closes).
    pub fn recovered_rent_lamports(&self) -> u64 {
        self.recovered_rent_lamports
    }

    /// Existing accounts that are not frozen (usable token accounts).
    pub fn active_ata_count(&self) -> u64 {
        self.entries
            .values()
            .filter(|entry| entry.exists && entry.state != Some(2))
            .count() as u64
    }

    /// Existing zero-balance accounts (dust-cleanup candidates, before
    /// protection/restriction screening).
    pub fn dust_token_account_count(&self) -> u64 {
        self.entries
            .values()
            .filter(|entry| entry.exists && entry.balance_raw == Some(0))
            .count() as u64
    }

    /// Separated accounting view. `trading_net_profit_lamports` is supplied
    /// by the caller and is never modified by rent amounts in this struct.
    pub fn metrics(
        &self,
        trading_net_profit_lamports: Option<i128>,
        universe: &[AtaRequirement],
    ) -> AtaAccountingMetrics {
        AtaAccountingMetrics {
            trading_net_profit_lamports,
            wallet_locked_rent_lamports: self.locked_rent_lamports(),
            missing_ata_creation_funding_lamports: self.creation_funding_lamports(universe),
            recovered_rent_lamports: self.recovered_rent_lamports,
            dust_token_accounts: self.dust_token_account_count(),
            active_ata_count: self.active_ata_count(),
        }
    }
}

/// Separated rent/trading accounting. Rent fields must never be summed
/// into `trading_net_profit_lamports`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AtaAccountingMetrics {
    /// Route trading net profit in lamports (caller-supplied, rent-free).
    pub trading_net_profit_lamports: Option<i128>,
    /// Lamports locked in existing wallet token accounts.
    pub wallet_locked_rent_lamports: u64,
    /// Lamports needed to create currently-missing universe ATAs.
    pub missing_ata_creation_funding_lamports: u64,
    /// Rent recovered by cleanup closes (never arbitrage profit).
    pub recovered_rent_lamports: u64,
    /// Existing zero-balance token accounts.
    pub dust_token_accounts: u64,
    /// Existing non-frozen token accounts.
    pub active_ata_count: u64,
}

/// Execution-readiness failure: wallet SOL cannot fund missing ATA creation.
/// Deliberately distinct from a negative-profit rejection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtaFundingError {
    /// Wallet balance below the creation funding requirement.
    InsufficientSol {
        /// Total rent-exempt lamports required.
        required_lamports: u64,
        /// Lamports available in the wallet.
        available_lamports: u64,
        /// Number of missing ATAs that must be created.
        missing_ata_count: usize,
    },
}

impl fmt::Display for AtaFundingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InsufficientSol {
                required_lamports,
                available_lamports,
                missing_ata_count,
            } => write!(
                f,
                "execution not ready: wallet SOL {available_lamports} lamports cannot fund \
                 {missing_ata_count} missing ATA creation(s) requiring {required_lamports} \
                 lamports rent-exempt funding (this is a funding-readiness failure, not a \
                 trading-profit rejection)"
            ),
        }
    }
}

impl std::error::Error for AtaFundingError {}

/// Creation plan for one requirement set: exactly the missing ATAs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtaSetupPlan {
    /// Deduplicated missing requirements to create.
    pub missing: Vec<AtaRequirement>,
    /// Total rent-exempt funding required.
    pub funding_lamports: u64,
}

impl AtaSetupPlan {
    /// Build the plan for `requirements` against `inventory`.
    pub fn build(inventory: &AtaInventory, requirements: &[AtaRequirement]) -> Self {
        let missing = inventory.missing_requirements(requirements);
        let funding_lamports = missing
            .iter()
            .map(AtaRequirement::creation_rent_lamports)
            .fold(0u64, u64::saturating_add);
        Self {
            missing,
            funding_lamports,
        }
    }

    /// Whether nothing needs creating.
    pub fn is_empty(&self) -> bool {
        self.missing.is_empty()
    }

    /// Idempotent creation instructions for exactly the missing ATAs.
    /// `payer` funds rent; each requirement's owner receives the account
    /// (in this bot payer == owner).
    pub fn instructions(&self, payer: &Pubkey) -> Vec<Instruction> {
        self.missing
            .iter()
            .map(|requirement| {
                crate::create_associated_token_account_idempotent(
                    payer,
                    &requirement.key.owner,
                    &requirement.key.mint,
                    &requirement.key.token_program,
                )
            })
            .collect()
    }

    /// Fail with a clear readiness error when wallet SOL cannot cover the
    /// actual creation funding.
    pub fn ensure_funded(&self, wallet_lamports: u64) -> Result<(), AtaFundingError> {
        self.ensure_funded_with_count(wallet_lamports, self.missing.len())
    }

    /// [`Self::ensure_funded`] with an explicit missing count, for callers
    /// that derived funding from already-built setup instructions rather
    /// than from an inventory requirement list.
    pub fn ensure_funded_with_count(
        &self,
        wallet_lamports: u64,
        missing_count: usize,
    ) -> Result<(), AtaFundingError> {
        if wallet_lamports >= self.funding_lamports {
            Ok(())
        } else {
            Err(AtaFundingError::InsufficientSol {
                required_lamports: self.funding_lamports,
                available_lamports: wallet_lamports,
                missing_ata_count: missing_count,
            })
        }
    }
}

/// Why an account must not be closed by the dust service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DustKeepReason {
    /// Account is not present in inventory.
    NotPresent,
    /// Required by an active strategy / configured route.
    ProtectedAccount,
    /// Frozen, uninitialized, or unknown account state.
    FrozenOrUninitialized,
    /// Nonzero token balance (dust is never burned/transferred/swapped).
    NonZeroBalance,
    /// Unknown token balance (fail closed).
    BalanceUnknown,
    /// Token-2022 extension / account state restricts closing.
    CloseRestricted,
    /// Recoverable lamports do not exceed the estimated transaction fee.
    InsufficientRecoverableVsFee,
}

/// Outcome of screening one entry for dust cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DustDecision {
    /// Close the account; `recoverable_lamports` return to the wallet.
    /// `recovers_wrapped_sol` is true only for WSOL native closes.
    Close {
        /// Lamports recovered by the close (rent, plus SOL for WSOL).
        recoverable_lamports: u64,
        /// Whether wrapped SOL balance is recovered with the close.
        recovers_wrapped_sol: bool,
    },
    /// Leave the account untouched.
    Keep {
        /// Screening reason.
        reason: DustKeepReason,
    },
}

/// Dust cleanup policy: protected keys, and the fee/value gate.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DustCleanupPolicy {
    /// Keys required by active strategies/routes; never closed.
    pub protected: HashSet<AtaKey>,
    /// Minimum recoverable lamports worth a close.
    pub min_recoverable_lamports: u64,
    /// Estimated transaction fee lamports the close would cost.
    pub estimated_fee_lamports: u64,
}

impl DustCleanupPolicy {
    /// Screen one inventory entry. WSOL accounts close regardless of token
    /// balance (the token program returns every lamport); all other
    /// accounts require an exactly-zero balance. Dust tokens are never
    /// burned, transferred, or swapped by this policy.
    pub fn evaluate(&self, entry: &AtaInventoryEntry) -> DustDecision {
        if !entry.exists {
            return DustDecision::Keep {
                reason: DustKeepReason::NotPresent,
            };
        }
        if self.protected.contains(&entry.key) {
            return DustDecision::Keep {
                reason: DustKeepReason::ProtectedAccount,
            };
        }
        if entry.close_restricted {
            return DustDecision::Keep {
                reason: DustKeepReason::CloseRestricted,
            };
        }
        if entry.state != Some(1) {
            return DustDecision::Keep {
                reason: DustKeepReason::FrozenOrUninitialized,
            };
        }
        let is_wsol = entry.key.mint == WSOL_MINT;
        if !is_wsol {
            match entry.balance_raw {
                None => {
                    return DustDecision::Keep {
                        reason: DustKeepReason::BalanceUnknown,
                    }
                }
                Some(0) => {}
                Some(_) => {
                    return DustDecision::Keep {
                        reason: DustKeepReason::NonZeroBalance,
                    }
                }
            }
        }
        if entry.lamports < self.min_recoverable_lamports
            || entry.lamports <= self.estimated_fee_lamports
        {
            return DustDecision::Keep {
                reason: DustKeepReason::InsufficientRecoverableVsFee,
            };
        }
        DustDecision::Close {
            recoverable_lamports: entry.lamports,
            recovers_wrapped_sol: is_wsol,
        }
    }
}

/// Whether spending `estimated_fee_lamports` to dispose of dust valued at
/// `dust_value_lamports` is worthwhile. False whenever fees meet/exceed
/// value; this service never auto-swaps dust regardless of the answer.
pub fn dust_disposal_worthwhile(dust_value_lamports: u64, estimated_fee_lamports: u64) -> bool {
    dust_value_lamports > estimated_fee_lamports
}

/// Build a token `close_account` instruction for a screened entry:
/// authority signs, all lamports (rent; plus wrapped SOL for WSOL) go to
/// `destination`. Callers must apply [`DustCleanupPolicy::evaluate`] first.
pub fn close_token_account_instruction(
    entry: &AtaInventoryEntry,
    authority: &Pubkey,
    destination: &Pubkey,
) -> Result<Instruction, String> {
    let result = if entry.key.token_program == TOKEN_2022_PROGRAM_ID {
        spl_token_2022::instruction::close_account(
            &entry.key.token_program,
            &entry.address,
            destination,
            authority,
            &[],
        )
    } else {
        spl_token::instruction::close_account(
            &entry.key.token_program,
            &entry.address,
            destination,
            authority,
            &[],
        )
    };
    result.map_err(|error| {
        format!(
            "failed to build close instruction for {}: {error:?}",
            entry.address
        )
    })
}

/// Result of planning dust cleanup over an inventory (plan only; building
/// instructions never submits anything).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DustCleanupPlan {
    /// Close instructions to run (destination = wallet).
    pub instructions: Vec<Instruction>,
    /// Entries selected for closing, parallel to `instructions`.
    pub closing: Vec<AtaInventoryEntry>,
    /// Expected rent/SOL lamports recovered (never trading PnL).
    pub expected_recovered_lamports: u64,
    /// Entries kept, with reasons.
    pub kept: Vec<(AtaInventoryEntry, DustKeepReason)>,
}

impl DustCleanupPlan {
    /// Plan closes for every closable entry under `policy`.
    pub fn build(inventory: &AtaInventory, policy: &DustCleanupPolicy) -> Result<Self, String> {
        let wallet = inventory.owner();
        let mut instructions = Vec::new();
        let mut closing = Vec::new();
        let mut kept = Vec::new();
        let mut expected_recovered_lamports = 0u64;
        for entry in inventory.entries() {
            match policy.evaluate(entry) {
                DustDecision::Close {
                    recoverable_lamports,
                    ..
                } => {
                    instructions.push(close_token_account_instruction(entry, &wallet, &wallet)?);
                    expected_recovered_lamports =
                        expected_recovered_lamports.saturating_add(recoverable_lamports);
                    closing.push(entry.clone());
                }
                DustDecision::Keep { reason } => kept.push((entry.clone(), reason)),
            }
        }
        Ok(Self {
            instructions,
            closing,
            expected_recovered_lamports,
            kept,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(mint_seed: u8, token_program: Pubkey) -> AtaKey {
        AtaKey::new(
            Pubkey::new_unique(),
            Pubkey::new_from_array([mint_seed; 32]),
            token_program,
        )
    }

    fn req(k: &AtaKey) -> AtaRequirement {
        AtaRequirement::new(k.owner, k.mint, k.token_program)
    }

    #[test]
    fn existing_ata_needs_zero_creation_funding() {
        let k = key(1, CLASSIC_TOKEN_PROGRAM_ID);
        let mut inv = AtaInventory::new(k.owner);
        inv.record(AtaInventoryEntry::existing(
            k,
            k.address(),
            Some(500),
            Some(1),
            rent_exempt_lamports(CLASSIC_TOKEN_ACCOUNT_SPACE),
        ));
        let plan = AtaSetupPlan::build(&inv, &[req(&k)]);
        assert!(plan.is_empty());
        assert_eq!(plan.funding_lamports, 0);
        assert!(plan.instructions(&k.owner).is_empty());
        assert!(plan.ensure_funded(0).is_ok());
    }

    #[test]
    fn missing_ata_requires_funding_but_not_route_profit_deduction() {
        let k = key(2, CLASSIC_TOKEN_PROGRAM_ID);
        let inv = AtaInventory::new(k.owner);
        let requirements = [req(&k)];
        let plan = AtaSetupPlan::build(&inv, &requirements);
        assert_eq!(plan.missing.len(), 1);
        assert_eq!(
            plan.funding_lamports,
            rent_exempt_lamports(CLASSIC_TOKEN_ACCOUNT_SPACE)
        );
        // One idempotent creation instruction for the derived ATA.
        let ixs = plan.instructions(&k.owner);
        assert_eq!(ixs.len(), 1);
        assert_eq!(ixs[0].data, vec![1]);
        assert_eq!(ixs[0].accounts[1].pubkey, k.address());
        // Metrics: trading profit untouched, funding reported separately.
        let trading_net = Some(123_456i128);
        let metrics = inv.metrics(trading_net, &requirements);
        assert_eq!(metrics.trading_net_profit_lamports, trading_net);
        assert_eq!(
            metrics.missing_ata_creation_funding_lamports,
            plan.funding_lamports
        );
        assert_eq!(metrics.wallet_locked_rent_lamports, 0);
        assert_eq!(metrics.active_ata_count, 0);
    }

    #[test]
    fn multiple_hops_and_routes_sharing_a_mint_deduplicate_to_one_requirement() {
        let owner = Pubkey::new_unique();
        let mint = Pubkey::new_from_array([7; 32]);
        let r = AtaRequirement::new(owner, mint, CLASSIC_TOKEN_PROGRAM_ID);
        // Same mint via 3 hops and 2 routes, plus a distinct mint.
        let other = AtaRequirement::new(
            owner,
            Pubkey::new_from_array([8; 32]),
            CLASSIC_TOKEN_PROGRAM_ID,
        );
        let all = [r, r, r, other, r, other];
        assert_eq!(dedupe_requirements(&all).len(), 2);
        let inv = AtaInventory::new(owner);
        let plan = AtaSetupPlan::build(&inv, &all);
        assert_eq!(plan.missing.len(), 2);
        assert_eq!(plan.instructions(&owner).len(), 2);
        // Same mint under Token-2022 is a distinct account.
        let r22 = AtaRequirement::new(owner, mint, TOKEN_2022_PROGRAM_ID);
        assert_eq!(dedupe_requirements(&[r, r22]).len(), 2);
        assert_ne!(r.address(), r22.address());
    }

    #[test]
    fn insufficient_wallet_sol_is_a_readiness_error_not_negative_profit() {
        let k = key(3, CLASSIC_TOKEN_PROGRAM_ID);
        let inv = AtaInventory::new(k.owner);
        let plan = AtaSetupPlan::build(&inv, &[req(&k), req(&key_fixed(&k))]);
        // key_fixed returns the same key: one missing ATA.
        assert_eq!(plan.missing.len(), 1);
        let short = plan.funding_lamports - 1;
        let err = plan.ensure_funded(short).unwrap_err();
        assert_eq!(
            err,
            AtaFundingError::InsufficientSol {
                required_lamports: plan.funding_lamports,
                available_lamports: short,
                missing_ata_count: 1,
            }
        );
        let msg = err.to_string();
        assert!(msg.contains("execution not ready"), "{msg}");
        assert!(msg.contains("not a trading-profit"), "{msg}");
        assert!(plan.ensure_funded(plan.funding_lamports).is_ok());
    }

    fn key_fixed(k: &AtaKey) -> AtaKey {
        *k
    }

    #[test]
    fn inventory_refresh_after_creation_records_existing_zero_balance() {
        let k = key(4, CLASSIC_TOKEN_PROGRAM_ID);
        let mut inv = AtaInventory::new(k.owner);
        let requirement = req(&k);
        assert_eq!(inv.missing_requirements(&[requirement]).len(), 1);
        inv.record_created(&requirement, requirement.creation_rent_lamports());
        assert!(inv.missing_requirements(&[requirement]).is_empty());
        let entry = inv.get(&k).unwrap();
        assert!(entry.exists);
        assert_eq!(entry.balance_raw, Some(0));
        assert_eq!(entry.state, Some(1));
        assert_eq!(inv.active_ata_count(), 1);
        assert_eq!(inv.dust_token_account_count(), 1);
        assert_eq!(
            inv.locked_rent_lamports(),
            requirement.creation_rent_lamports()
        );
        // Refresh is idempotent: recording again changes nothing.
        inv.record_created(&requirement, requirement.creation_rent_lamports());
        assert_eq!(inv.entries().count(), 1);
    }

    #[test]
    fn zero_balance_unprotected_account_is_closable() {
        let k = key(5, CLASSIC_TOKEN_PROGRAM_ID);
        let entry = AtaInventoryEntry::existing(
            k,
            k.address(),
            Some(0),
            Some(1),
            rent_exempt_lamports(CLASSIC_TOKEN_ACCOUNT_SPACE),
        );
        let policy = DustCleanupPolicy {
            estimated_fee_lamports: 5_000,
            ..DustCleanupPolicy::default()
        };
        assert_eq!(
            policy.evaluate(&entry),
            DustDecision::Close {
                recoverable_lamports: entry.lamports,
                recovers_wrapped_sol: false,
            }
        );
        let ix = close_token_account_instruction(&entry, &k.owner, &k.owner).unwrap();
        assert_eq!(ix.program_id, CLASSIC_TOKEN_PROGRAM_ID);
    }

    #[test]
    fn nonzero_dust_is_protected_and_never_auto_disposed() {
        let k = key(6, CLASSIC_TOKEN_PROGRAM_ID);
        let entry = AtaInventoryEntry::existing(k, k.address(), Some(42), Some(1), 2_039_280);
        let policy = DustCleanupPolicy::default();
        assert_eq!(
            policy.evaluate(&entry),
            DustDecision::Keep {
                reason: DustKeepReason::NonZeroBalance
            }
        );
        // Unknown balance fails closed too.
        let unknown = AtaInventoryEntry::existing(k, k.address(), None, Some(1), 2_039_280);
        assert_eq!(
            policy.evaluate(&unknown),
            DustDecision::Keep {
                reason: DustKeepReason::BalanceUnknown
            }
        );
        // Swap-to-dispose gate: fees >= value => not worthwhile.
        assert!(!dust_disposal_worthwhile(1_000, 1_000));
        assert!(!dust_disposal_worthwhile(1_000, 5_000));
        assert!(dust_disposal_worthwhile(10_000, 1_000));
    }

    #[test]
    fn protected_active_account_is_never_closed_even_when_empty() {
        let k = key(7, CLASSIC_TOKEN_PROGRAM_ID);
        let entry = AtaInventoryEntry::existing(k, k.address(), Some(0), Some(1), 2_039_280);
        let mut policy = DustCleanupPolicy::default();
        policy.protected.insert(k);
        assert_eq!(
            policy.evaluate(&entry),
            DustDecision::Keep {
                reason: DustKeepReason::ProtectedAccount
            }
        );
    }

    #[test]
    fn wsol_close_recovers_wrapped_sol_and_rent() {
        let owner = Pubkey::new_unique();
        let k = AtaKey::new(owner, WSOL_MINT, CLASSIC_TOKEN_PROGRAM_ID);
        // WSOL ATA holding 0.5 SOL of wrapped balance + rent lamports on top
        // is represented by total lamports; token balance may be nonzero.
        let entry =
            AtaInventoryEntry::existing(k, k.address(), Some(500_000_000), Some(1), 502_039_280);
        let policy = DustCleanupPolicy::default();
        assert_eq!(
            policy.evaluate(&entry),
            DustDecision::Close {
                recoverable_lamports: 502_039_280,
                recovers_wrapped_sol: true,
            }
        );
        // A protected WSOL (loan ATA of an active route) is still kept.
        let mut protected = DustCleanupPolicy::default();
        protected.protected.insert(k);
        assert_eq!(
            protected.evaluate(&entry),
            DustDecision::Keep {
                reason: DustKeepReason::ProtectedAccount
            }
        );
    }

    #[test]
    fn token_2022_restricted_and_frozen_accounts_are_kept() {
        let k = key(9, TOKEN_2022_PROGRAM_ID);
        let mut restricted =
            AtaInventoryEntry::existing(k, k.address(), Some(0), Some(1), 3_000_000);
        restricted.close_restricted = true;
        assert_eq!(
            DustCleanupPolicy::default().evaluate(&restricted),
            DustDecision::Keep {
                reason: DustKeepReason::CloseRestricted
            }
        );
        let frozen = AtaInventoryEntry::existing(k, k.address(), Some(0), Some(2), 3_000_000);
        assert_eq!(
            DustCleanupPolicy::default().evaluate(&frozen),
            DustDecision::Keep {
                reason: DustKeepReason::FrozenOrUninitialized
            }
        );
        // Unrestricted Token-2022 zero-balance accounts may close via the
        // Token-2022 program id.
        let open = AtaInventoryEntry::existing(k, k.address(), Some(0), Some(1), 3_000_000);
        assert!(matches!(
            DustCleanupPolicy::default().evaluate(&open),
            DustDecision::Close { .. }
        ));
        let ix = close_token_account_instruction(&open, &k.owner, &k.owner).unwrap();
        assert_eq!(ix.program_id, TOKEN_2022_PROGRAM_ID);
    }

    #[test]
    fn cleanup_plan_recovers_rent_separately_from_trading_profit() {
        let owner = Pubkey::new_unique();
        let empty = AtaKey::new(
            owner,
            Pubkey::new_from_array([11; 32]),
            CLASSIC_TOKEN_PROGRAM_ID,
        );
        let dusty = AtaKey::new(
            owner,
            Pubkey::new_from_array([12; 32]),
            CLASSIC_TOKEN_PROGRAM_ID,
        );
        let mut inv = AtaInventory::new(owner);
        inv.record(AtaInventoryEntry::existing(
            empty,
            empty.address(),
            Some(0),
            Some(1),
            2_039_280,
        ));
        inv.record(AtaInventoryEntry::existing(
            dusty,
            dusty.address(),
            Some(9),
            Some(1),
            2_039_280,
        ));
        let plan = DustCleanupPlan::build(&inv, &DustCleanupPolicy::default()).unwrap();
        assert_eq!(plan.instructions.len(), 1);
        assert_eq!(plan.expected_recovered_lamports, 2_039_280);
        assert_eq!(plan.kept.len(), 1);
        assert_eq!(plan.kept[0].1, DustKeepReason::NonZeroBalance);
        // Applying the outcome records recovered rent only.
        inv.record_closed(&empty);
        inv.record_recovered_rent(plan.expected_recovered_lamports);
        let metrics = inv.metrics(Some(-50i128), &[]);
        assert_eq!(metrics.trading_net_profit_lamports, Some(-50));
        assert_eq!(metrics.recovered_rent_lamports, 2_039_280);
        assert_eq!(metrics.dust_token_accounts, 0);
    }

    #[test]
    fn rent_values_match_canonical_exempt_minimums() {
        // Classic SPL token account: 165 bytes -> 2_039_280 lamports.
        assert_eq!(rent_exempt_lamports(165), 2_039_280);
        assert_eq!(
            assumed_token_account_space(&CLASSIC_TOKEN_PROGRAM_ID),
            CLASSIC_TOKEN_ACCOUNT_SPACE
        );
        assert_eq!(
            assumed_token_account_space(&TOKEN_2022_PROGRAM_ID),
            TOKEN_2022_ASSUMED_ACCOUNT_SPACE
        );
        assert!(rent_exempt_lamports(TOKEN_2022_ASSUMED_ACCOUNT_SPACE) > 2_039_280);
    }

    #[test]
    fn foreign_owner_entries_are_rejected() {
        let mut inv = AtaInventory::new(Pubkey::new_unique());
        let k = key(13, CLASSIC_TOKEN_PROGRAM_ID);
        assert!(!inv.record(AtaInventoryEntry::existing(
            k,
            k.address(),
            Some(0),
            Some(1),
            2_039_280
        )));
        assert_eq!(inv.active_ata_count(), 0);
    }
}
