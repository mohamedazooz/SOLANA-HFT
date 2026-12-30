#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Flash-loan arbitrage transaction composition — Solana Transaction v1
//! (SIMD-0296 / SIMD-0385).
//!
//! Canonical instruction order:
//! `[tip transfer] -> [missing ATA setup] -> borrow -> swaps -> repay -> [close empty temporary ATAs]`
//! with the borrow/repay sharing the `borrow_index` recorded at composition time.
//!
//! v1 rules enforced here:
//! - No `ComputeBudgetProgram` instructions. On v1 they are no-ops; the
//!   compute-unit limit, the loaded-accounts-data-size limit and the priority
//!   fee (a **total in lamports**, not micro-lamports per CU) live in the
//!   message `TransactionConfig`. An unset limit budgets **zero**, so both
//!   resource limits are mandatory here.
//! - No address lookup tables (removed in v1); all keys are inline.
//! - Duplicate account addresses are rejected: v1 sanitization fails the
//!   whole transaction on a duplicate static address, so a duplicate inside
//!   any instruction's account list is a typed pre-compile rejection.
//! - The sealed envelope is `0x81 | message | signatures(tail)`, capped at
//!   4096 bytes with at most 64 inline addresses.
//! - Wire transport is base64 only (base58 stays capped at 1232 bytes).
//!
//! Hard guarantees:
//! - The composed priority fee, network fee and tip reconcile exactly with the
//!   plan's cost ledger; any mismatch is a typed rejection, never a silent
//!   underestimate.
//! - `min_amount_out` of the closing leg must cover the total repayment;
//!   anything lower would fail on-chain at repay time and is rejected here.

use arb_errors::{ArbError, ArbResult, TransactionError};
use arb_protocol_interface::{DexAdapter, FlashLoanSource};
use arb_strategy::{ArbPlan, MultiHopArbPlan};
use arb_types::SnapshotView;
use base64::Engine as _;
use solana_instruction::{AccountMeta, Instruction};
pub use solana_keypair_4::{Keypair as KeypairV1, Signer as KeypairSignerTrait};
use solana_message_4::{v1, VersionedMessage as VersionedMessageV1};
use solana_pubkey::Pubkey;
use solana_sdk::hash::Hash;
use solana_sdk::signature::Signature;
use solana_system_interface::instruction as system_instruction;

pub mod ata_inventory;
pub use ata_inventory::{
    assumed_token_account_space, close_token_account_instruction, dedupe_requirements,
    derive_ata_address, dust_disposal_worthwhile, rent_exempt_lamports, AtaAccountingMetrics,
    AtaFundingError, AtaInventory, AtaInventoryEntry, AtaKey, AtaRequirement, AtaSetupPlan,
    DustCleanupPlan, DustCleanupPolicy, DustDecision, DustKeepReason, CLASSIC_TOKEN_PROGRAM_ID,
    TOKEN_2022_PROGRAM_ID, WSOL_MINT as WRAPPED_SOL_MINT,
};

/// Highest transaction version this workspace builds (SIMD-0385). Pass this
/// value as `maxSupportedTransactionVersion` on every RPC method that parses
/// transactions (`getTransaction`, `getBlock`, `blockSubscribe`).
pub const MAX_SUPPORTED_TRANSACTION_VERSION: u8 = 1;

/// Leading version byte of a serialized v1 transaction
/// (`MESSAGE_VERSION_PREFIX | 1`); the first byte of the envelope.
pub const TX_V1_VERSION_BYTE: u8 = 0x81;

/// Serialized-size cap of the v1 format (SIMD-0296).
pub const TX_V1_MAX_SIZE: usize = 4_096;

/// Maximum inline account addresses in a v1 message (SIMD-0385).
/// SIMD-0596 would raise this to 96 but is still a draft with no feature
/// gate; transactions above 64 accounts are rejected by the runtime today.
pub const TX_V1_MAX_ADDRESSES: usize = 64;

/// Jito-enforced minimum bundle tip (lamports). A tip transfer below this is
/// not counted by the block-engine auction, so this bot never composes one.
pub const MIN_BUNDLE_TIP_LAMPORTS: u64 = 1_000;

/// Maximum compute units the runtime grants a transaction.
pub const MAX_COMPUTE_UNIT_LIMIT: u32 = 1_400_000;

/// Maximum loaded accounts data size the runtime grants a transaction (64 MiB).
pub const MAX_LOADED_ACCOUNTS_DATA_SIZE_BYTES: u32 = 64 * 1024 * 1024;

const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
const SYSTEM_PROGRAM_ID: Pubkey = Pubkey::from_str_const("11111111111111111111111111111111");

/// Build the canonical Associated Token Program `Create` or `CreateIdempotent` instruction.
/// The caller must only request this for a verified SPL Token or Token-2022 mint.
/// The derived ATA is deterministic from owner, token program and mint.
fn associated_token_account_instruction(
    payer: &Pubkey,
    owner: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
    idempotent: bool,
) -> Instruction {
    let ata = Pubkey::find_program_address(
        &[owner.as_ref(), token_program.as_ref(), mint.as_ref()],
        &ASSOCIATED_TOKEN_PROGRAM_ID,
    )
    .0;
    Instruction {
        program_id: ASSOCIATED_TOKEN_PROGRAM_ID,
        accounts: vec![
            AccountMeta::new(*payer, true),
            AccountMeta::new(ata, false),
            AccountMeta::new_readonly(*owner, false),
            AccountMeta::new_readonly(*mint, false),
            AccountMeta::new_readonly(SYSTEM_PROGRAM_ID, false),
            AccountMeta::new_readonly(*token_program, false),
        ],
        // AssociatedTokenInstruction::Create = 0; CreateIdempotent = 1.
        data: vec![u8::from(idempotent)],
    }
}

/// Create a new ATA and fail if it already exists. Use for ephemeral ATAs
/// that will be closed later in this same transaction: this prevents a
/// preflight-to-execution race from closing an account created elsewhere.
pub fn create_associated_token_account(
    payer: &Pubkey,
    owner: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
) -> Instruction {
    associated_token_account_instruction(payer, owner, mint, token_program, false)
}

/// Create an ATA if it is missing; safe for persistent user token accounts.
pub fn create_associated_token_account_idempotent(
    payer: &Pubkey,
    owner: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
) -> Instruction {
    associated_token_account_instruction(payer, owner, mint, token_program, true)
}

/// Ed25519 signature size; v1 signatures are appended un-prefixed at the tail.
const SIGNATURE_SIZE: usize = 64;

/// Solana precompile program IDs whose instruction data byte[0] carries the
/// number of embedded signature verifications billed at `lamports_per_signature`.
const ED25519_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("Ed25519SigVerify111111111111111111111111111");
const SECP256K1_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("KeccakSecp256k11111111111111111111111111111");
const SECP256R1_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("Secp256r1SigVerify1111111111111111111111111");

/// Counts the number of precompile signatures embedded in `instructions`.
pub fn count_precompile_signatures(instructions: &[Instruction]) -> u64 {
    let mut total = 0u64;
    for ix in instructions {
        if (ix.program_id == ED25519_PROGRAM_ID
            || ix.program_id == SECP256K1_PROGRAM_ID
            || ix.program_id == SECP256R1_PROGRAM_ID)
            && !ix.data.is_empty()
        {
            total = total.saturating_add(u64::from(ix.data[0]));
        }
    }
    total
}

/// Counts unique signer keys across `payer` and `instructions`.
pub fn count_required_signers(payer: &Pubkey, instructions: &[Instruction]) -> u64 {
    let mut signers = std::collections::HashSet::new();
    signers.insert(*payer);
    for ix in instructions {
        for meta in &ix.accounts {
            if meta.is_signer {
                signers.insert(meta.pubkey);
            }
        }
    }
    u64::try_from(signers.len()).unwrap_or(u64::MAX)
}

/// Computes exact network base signature fee from required signers + precompile
/// signatures (A1/F11), rejecting unexpected per-signature fee hikes above `max_lamports_per_signature`.
pub fn estimate_signature_fee(
    payer: &Pubkey,
    instructions: &[Instruction],
    lamports_per_signature: u64,
    max_lamports_per_signature: u64,
) -> ArbResult<u64> {
    if lamports_per_signature == 0 || lamports_per_signature > max_lamports_per_signature {
        return Err(ArbError::Risk(
            arb_errors::RiskRejection::UnknownFeeInput(format!(
                "lamports_per_signature {lamports_per_signature} outside 1..={max_lamports_per_signature}"
            )),
        ));
    }
    let sigs = count_required_signers(payer, instructions)
        .saturating_add(count_precompile_signatures(instructions));
    sigs.checked_mul(lamports_per_signature)
        .ok_or_else(|| ArbError::from(arb_errors::MathError::MulOverflow))
}

/// Computes exact base fee from a compiled [`SealedV1`] message and its original instructions.
pub fn signature_fee(
    sealed: &SealedV1,
    instructions: &[Instruction],
    lamports_per_signature: u64,
    max_lamports_per_signature: u64,
) -> ArbResult<u64> {
    if lamports_per_signature == 0 || lamports_per_signature > max_lamports_per_signature {
        return Err(ArbError::Risk(
            arb_errors::RiskRejection::UnknownFeeInput(format!(
                "lamports_per_signature {lamports_per_signature} outside 1..={max_lamports_per_signature}"
            )),
        ));
    }
    let sigs =
        u64::from(sealed.num_signatures).saturating_add(count_precompile_signatures(instructions));
    sigs.checked_mul(lamports_per_signature)
        .ok_or_else(|| ArbError::from(arb_errors::MathError::MulOverflow))
}

/// Validate a [`arb_strategy::FeeSnapshot`] against a composed V1
/// transaction: the snapshot's base fee must equal the signature fee
/// recomputed from the actual composed instructions (required signers +
/// precompile verifications), its billed signature count must match, and
/// its absolute priority fee / tip must equal what composition committed
/// to. This is the builder-side half of optimizer↔builder fee equality;
/// any mismatch rejects instead of silently repricing after optimization.
pub fn validate_fee_snapshot(
    snapshot: &arb_strategy::FeeSnapshot,
    composed: &ComposedFlashArb,
    payer: &Pubkey,
    lamports_per_signature: u64,
    max_lamports_per_signature: u64,
) -> ArbResult<()> {
    let billed = count_required_signers(payer, &composed.instructions)
        .saturating_add(count_precompile_signatures(&composed.instructions));
    if snapshot.signature_count != billed {
        return Err(ArbError::Risk(
            arb_errors::RiskRejection::TransactionConstraints(format!(
                "fee snapshot billed signature count {} != composed billed signatures {billed} \
                 (required signers + precompile verifications)",
                snapshot.signature_count
            )),
        ));
    }
    let recomputed_base = estimate_signature_fee(
        payer,
        &composed.instructions,
        lamports_per_signature,
        max_lamports_per_signature,
    )?;
    if recomputed_base != composed.network_fee_lamports {
        return Err(ArbError::Risk(
            arb_errors::RiskRejection::TransactionConstraints(format!(
                "composed network fee {recomputed_base} != recorded {}",
                composed.network_fee_lamports
            )),
        ));
    }
    snapshot.validate_against(
        composed.network_fee_lamports,
        composed.priority_fee_lamports,
        composed.tip_lamports,
    )
}

/// Signer allowlist policy enforced before any signing key touches a transaction (Phase 5 §10.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignerPolicy {
    /// Programs an instruction may target; SystemProgram transfers are
    /// additionally constrained to tip transfers (see `validate`).
    pub allowed_programs: Vec<Pubkey>,
    /// Permitted destination accounts for the SystemProgram Jito tip transfer.
    pub allowed_tip_accounts: Vec<Pubkey>,
    /// Cap on total committed value: base fee + priority fee + tips.
    pub max_tx_value_lamports: u64,
    /// Cap on the total priority fee in lamports.
    pub max_priority_fee_lamports: u64,
    /// Cap on any single tip transfer, in lamports.
    pub max_tip_lamports: u64,
}

impl SignerPolicy {
    /// Validates a sealed v1 message and its composed instructions before signing.
    ///
    /// Enforced, in order:
    /// - sealed-envelope integrity (v1 shape, signature count, address and
    ///   instruction counts consistent with the composed list);
    /// - fail-closed v1 resource limits (compute-unit and loaded-accounts
    ///   budgets must be explicitly set);
    /// - every instruction program is on `allowed_programs`, except
    ///   SystemProgram transfers, which are additionally constrained below;
    /// - every SystemProgram transfer is a Jito tip: destination on
    ///   `allowed_tip_accounts`, source is the fee payer, amount within
    ///   `max_tip_lamports`;
    /// - priority fee within `max_priority_fee_lamports`;
    /// - total committed value (base fee + priority fee + tips) within
    ///   `max_tx_value_lamports`;
    /// - no account other than the fee payer is marked as a signer.
    pub fn validate(&self, sealed: &SealedV1, instructions: &[Instruction]) -> ArbResult<()> {
        let violation = |reason: &str| {
            ArbError::Risk(arb_errors::RiskRejection::SignerPolicyViolation(
                reason.to_string(),
            ))
        };

        // Sealed-envelope integrity.
        if sealed.num_signatures == 0 {
            return Err(violation("sealed v1 message declares zero signatures"));
        }
        if sealed.size_bytes > TX_V1_MAX_SIZE {
            return Err(ArbError::Transaction(TransactionError::TooLarge {
                size: sealed.size_bytes,
                max: TX_V1_MAX_SIZE,
            }));
        }
        let msg = match &sealed.message {
            VersionedMessageV1::V1(msg) => msg,
            _ => return Err(violation("signer policy only validates sealed v1 messages")),
        };
        if usize::from(msg.header.num_required_signatures) != usize::from(sealed.num_signatures) {
            return Err(violation(
                "sealed signature count does not match message header",
            ));
        }
        if msg.account_keys.is_empty() {
            return Err(violation("sealed message has no account keys"));
        }
        if msg.account_keys.len() > TX_V1_MAX_ADDRESSES {
            return Err(ArbError::Transaction(TransactionError::TooManyAccounts {
                max: TX_V1_MAX_ADDRESSES,
            }));
        }
        if msg.instructions.len() != instructions.len() {
            return Err(violation(
                "sealed instruction count differs from composed instruction list",
            ));
        }

        // Fail-closed resource limits: v1 budgets zero when unset.
        let Some(cu) = msg.config.compute_unit_limit else {
            return Err(violation(
                "sealed v1 message has unset compute_unit_limit (v1 budgets zero when unset)",
            ));
        };
        if cu == 0 || cu > MAX_COMPUTE_UNIT_LIMIT {
            return Err(ArbError::Transaction(TransactionError::ComputeBudget {
                cu,
                max: MAX_COMPUTE_UNIT_LIMIT,
            }));
        }
        let Some(loaded_limit) = msg.config.loaded_accounts_data_size_limit else {
            return Err(violation(
                "sealed v1 message has unset loaded_accounts_data_size_limit",
            ));
        };
        if loaded_limit == 0 {
            return Err(violation(
                "sealed v1 message has zero loaded_accounts_data_size_limit",
            ));
        }

        let to_pubkey =
            |address: &solana_address::Address| Pubkey::new_from_array(address.to_bytes());
        let payer = to_pubkey(&msg.account_keys[0]);
        let sys_program = solana_sdk::system_program::ID;
        let priority_fee = msg.config.priority_fee.unwrap_or(0);
        if priority_fee > self.max_priority_fee_lamports {
            return Err(violation(&format!(
                "priority fee {priority_fee} exceeds max {}",
                self.max_priority_fee_lamports
            )));
        }

        let mut tx_value = priority_fee;
        for (idx, ix) in instructions.iter().enumerate() {
            let compiled = msg
                .instructions
                .get(idx)
                .ok_or_else(|| violation("sealed message is missing a composed instruction"))?;
            let program = msg
                .account_keys
                .get(usize::from(compiled.program_id_index))
                .map(to_pubkey)
                .ok_or_else(|| violation("instruction references an unknown program index"))?;
            if compiled.data != ix.data {
                return Err(violation(
                    "sealed instruction data differs from composed data",
                ));
            }
            if compiled.accounts.len() != ix.accounts.len() {
                return Err(violation(
                    "sealed instruction account count differs from composed accounts",
                ));
            }

            if program == sys_program {
                // Only SystemProgram transfers are acceptable, and only as
                // allowlisted Jito tips funded by the fee payer.
                if ix.data.len() != 12 {
                    return Err(violation(
                        "non-transfer SystemProgram instruction rejected by signer policy",
                    ));
                }
                let selector = u32::from_le_bytes(
                    ix.data[0..4]
                        .try_into()
                        .map_err(|_| violation("system transfer selector truncated"))?,
                );
                if selector != 2 {
                    return Err(violation(
                        "non-transfer SystemProgram instruction rejected by signer policy",
                    ));
                }
                let lamports = u64::from_le_bytes(
                    ix.data[4..12]
                        .try_into()
                        .map_err(|_| violation("system transfer lamports truncated"))?,
                );
                let source = ix.accounts.first().map(|m| m.pubkey);
                if source != Some(payer) {
                    return Err(violation(
                        "SystemProgram transfer does not originate from the fee payer",
                    ));
                }
                let dest_idx = compiled
                    .accounts
                    .get(1)
                    .copied()
                    .ok_or_else(|| violation("system transfer missing destination account"))?;
                let dest = msg
                    .account_keys
                    .get(usize::from(dest_idx))
                    .map(to_pubkey)
                    .ok_or_else(|| violation("system transfer destination index out of range"))?;
                if !self.allowed_tip_accounts.contains(&dest) {
                    return Err(violation(&format!(
                        "SystemProgram transfer destination {dest} is not an allowed tip account"
                    )));
                }
                if lamports > self.max_tip_lamports {
                    return Err(violation(&format!(
                        "tip {lamports} exceeds max tip {}",
                        self.max_tip_lamports
                    )));
                }
                tx_value = arb_math::checked_add(tx_value, lamports).map_err(ArbError::from)?;
            } else if !self.allowed_programs.contains(&program) {
                return Err(violation(&format!(
                    "instruction program {program} is not on the signer allowlist"
                )));
            }
        }

        // Total committed lamports leaving the payer: base signature fee plus
        // priority fee plus tips. Base fee is pinned to the composition-time
        // constant; the risk layer caps it via max_tx_value_lamports.
        // Keep the signer cap aligned with transaction fee accounting:
        // precompile verifications are charged as signatures even though they
        // do not appear in the message header's required signer count.
        let base_fee = signature_fee(
            sealed,
            instructions,
            BASE_FEE_LAMPORTS_PER_SIGNATURE,
            BASE_FEE_LAMPORTS_PER_SIGNATURE,
        )?;
        tx_value = arb_math::checked_add(tx_value, base_fee).map_err(ArbError::from)?;
        if tx_value > self.max_tx_value_lamports {
            return Err(violation(&format!(
                "total transaction value {tx_value} exceeds max {}",
                self.max_tx_value_lamports
            )));
        }

        // Unexpected signer privileges: only the fee payer may sign.
        for ix in instructions {
            for meta in &ix.accounts {
                if meta.is_signer && meta.pubkey != payer {
                    return Err(violation(&format!(
                        "unexpected signer {} on instruction; only the fee payer {payer} may sign",
                        meta.pubkey
                    )));
                }
            }
        }

        Ok(())
    }
}

/// Optional composition flags beyond the minimal flash-arb chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComposeOptions {
    /// Base fee charged per required signature, in lamports.
    pub lamports_per_signature: u64,
    /// Upper bound the per-signature fee must not exceed to be accepted.
    pub max_lamports_per_signature: u64,
    /// Optional Jito dont-front account appended read-only to swap
    /// instructions; must be a `jitodontfront…` account when set.
    pub dont_front_account: Option<Pubkey>,
}

impl Default for ComposeOptions {
    fn default() -> Self {
        Self {
            lamports_per_signature: BASE_FEE_LAMPORTS_PER_SIGNATURE,
            max_lamports_per_signature: BASE_FEE_LAMPORTS_PER_SIGNATURE.saturating_mul(2),
            dont_front_account: None,
        }
    }
}

/// v1 message resource limits and fee. The priority fee is a total in
/// lamports, unlike the v0 per-CU price.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V1Budget {
    /// Compute-unit limit written to `config.computeUnitLimit`. An unset
    /// limit budgets zero on v1, so this must be in `1..=MAX_COMPUTE_UNIT_LIMIT`.
    pub compute_unit_limit: u32,
    /// Loaded-accounts-data cap written to
    /// `config.loadedAccountsDataSizeLimit`. Unset budgets zero bytes on v1
    /// and fail at account loading with `MaxLoadedAccountsDataSizeExceeded`.
    pub loaded_accounts_data_size_limit: u32,
    /// Total priority fee in lamports written to `config.priorityFee`.
    pub priority_fee_lamports: u64,
    /// Optional heap size in bytes (multiple of 1024, 32 KiB..=256 KiB).
    /// Invalid heap sizes are v1 sanitization failures: the transaction is
    /// rejected before execution, so it is validated here, before signing.
    pub heap_size: Option<u32>,
}

impl V1Budget {
    /// Validates the compute-unit limit, loaded-accounts cap, and optional
    /// heap size against the v1 limits, rejecting unset (zero) budgets.
    pub fn validate(&self) -> ArbResult<()> {
        if self.compute_unit_limit == 0 || self.compute_unit_limit > MAX_COMPUTE_UNIT_LIMIT {
            return Err(ArbError::Transaction(TransactionError::ComputeBudget {
                cu: self.compute_unit_limit,
                max: MAX_COMPUTE_UNIT_LIMIT,
            }));
        }
        if self.loaded_accounts_data_size_limit == 0
            || self.loaded_accounts_data_size_limit > MAX_LOADED_ACCOUNTS_DATA_SIZE_BYTES
        {
            return Err(ArbError::Transaction(TransactionError::Compile(format!(
                "loaded_accounts_data_size_limit {} must be in 1..={MAX_LOADED_ACCOUNTS_DATA_SIZE_BYTES}",
                self.loaded_accounts_data_size_limit
            ))));
        }
        if let Some(heap) = self.heap_size {
            let valid = heap % 1024 == 0 && (32 * 1024..=256 * 1024).contains(&heap);
            if !valid {
                return Err(ArbError::Transaction(TransactionError::Compile(format!(
                    "heap size {heap} must be a multiple of 1024 in 32768..=262144"
                ))));
            }
        }
        Ok(())
    }
}

/// Composition-time caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxConstraints {
    /// Cap on the total priority fee carried in the v1 message config.
    pub max_priority_fee_lamports: u64,
    /// Cap on the validator tip.
    pub max_tip_lamports: u64,
    /// Serialized-envelope size cap (v1 hard limit is 4096).
    pub max_message_size: usize,
}

fn validate_composition_cost_caps(
    priority_fee_lamports: u64,
    tip_lamports: Option<u64>,
    constraints: &TxConstraints,
) -> ArbResult<()> {
    if priority_fee_lamports > constraints.max_priority_fee_lamports {
        return Err(ArbError::Transaction(TransactionError::Compile(format!(
            "priority fee {priority_fee_lamports} exceeds max_priority_fee_lamports {}",
            constraints.max_priority_fee_lamports
        ))));
    }

    if let Some(tip_lamports) = tip_lamports {
        if tip_lamports > constraints.max_tip_lamports {
            return Err(ArbError::Transaction(TransactionError::Compile(format!(
                "Jito tip {tip_lamports} exceeds max_tip_lamports {}",
                constraints.max_tip_lamports
            ))));
        }
    }

    Ok(())
}

/// A newly-created intermediate SPL Token account that is expected to be
/// empty after its downstream swap. It is closed only after flash repayment.
/// Token-2022 accounts are deliberately excluded because extensions can add
/// withheld balances and additional close-account preconditions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TemporaryTokenAccount {
    /// Address of the newly-created temporary token account.
    pub address: Pubkey,
    /// Classic SPL Token program owning the account (Token-2022 excluded).
    pub token_program: Pubkey,
}

/// Trader token accounts used by both swap legs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashArbAccounts {
    /// Fee payer and swap authority.
    pub user: Pubkey,
    /// User's loan-mint token account: receives the flash-borrow principal,
    /// feeds leg A, receives leg B output, and repays the loan. It is persistent
    /// because the route's profit can remain in this account.
    pub user_loan_ata: Pubkey,
    /// User's mid-mint token account: receives leg A output, feeds leg B.
    pub user_mid_ata: Pubkey,
    /// ATA setup instructions run before flash borrow. The loan ATA uses
    /// idempotent creation; closable intermediate ATAs use strict Create.
    pub ata_setup_instructions: Vec<Instruction>,
    /// Newly-created intermediate accounts to close after the repay instruction.
    pub temporary_token_accounts: Vec<TemporaryTokenAccount>,
}

/// Append cleanup only for verified intermediate ATAs created in this same
/// transaction. The loan ATA is never closed: it can contain the route profit.
/// Token-2022 is excluded because extension state may prevent a safe close.
fn append_temporary_token_account_closures(
    instructions: &mut Vec<Instruction>,
    user: &Pubkey,
    loan_ata: &Pubkey,
    intermediate_atas: &[Pubkey],
    setup_instructions: &[Instruction],
    temporary_accounts: &[TemporaryTokenAccount],
) -> ArbResult<()> {
    let mut seen = std::collections::HashSet::with_capacity(temporary_accounts.len());
    for temporary in temporary_accounts {
        if temporary.address == *loan_ata {
            return Err(ArbError::Protocol(
                "refusing to close the loan ATA because it may hold route profit".into(),
            ));
        }
        if !intermediate_atas.contains(&temporary.address) {
            return Err(ArbError::Protocol(format!(
                "temporary token account {} is not a route intermediate ATA",
                temporary.address
            )));
        }
        if temporary.token_program != spl_token::ID {
            return Err(ArbError::Protocol(format!(
                "automatic cleanup is restricted to classic SPL Token accounts; {} uses {}",
                temporary.address, temporary.token_program
            )));
        }
        if !seen.insert(temporary.address) {
            return Err(ArbError::Protocol(format!(
                "duplicate temporary token account cleanup: {}",
                temporary.address
            )));
        }
        let created_by_this_transaction = setup_instructions.iter().any(|setup| {
            if setup.program_id != ASSOCIATED_TOKEN_PROGRAM_ID
                || setup.data.as_slice() != [0]
                || setup.accounts.len() != 6
            {
                return false;
            }
            let payer = setup.accounts[0].pubkey;
            let ata = setup.accounts[1].pubkey;
            let owner = setup.accounts[2].pubkey;
            let mint = setup.accounts[3].pubkey;
            let token_program = setup.accounts[5].pubkey;
            let derived = Pubkey::find_program_address(
                &[owner.as_ref(), token_program.as_ref(), mint.as_ref()],
                &ASSOCIATED_TOKEN_PROGRAM_ID,
            )
            .0;
            payer == *user
                && owner == *user
                && ata == temporary.address
                && derived == temporary.address
                && token_program == temporary.token_program
        });
        if !created_by_this_transaction {
            return Err(ArbError::Protocol(format!(
                "refusing to close {}: no matching idempotent ATA setup instruction",
                temporary.address
            )));
        }
        let close = spl_token::instruction::close_account(
            &temporary.token_program,
            &temporary.address,
            user,
            user,
            &[],
        )
        .map_err(|error| {
            ArbError::Protocol(format!(
                "failed to build close instruction for {}: {error:?}",
                temporary.address
            ))
        })?;
        instructions.push(close);
    }
    Ok(())
}

/// Optional validator tip transfer included in the transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TipTransfer {
    /// Validator tip destination account receiving the transfer.
    pub tip_account: Pubkey,
    /// Tip amount in lamports.
    pub lamports: u64,
}

/// Fully composed instruction list plus the fee numbers it commits to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedFlashArb {
    /// Fully composed instruction list in execution order.
    pub instructions: Vec<Instruction>,
    /// Position of the flash-borrow instruction (and of the matching repay's
    /// borrow-index argument).
    pub borrow_index: u8,
    /// Total priority fee (lamports) carried in the v1 message config.
    pub priority_fee_lamports: u64,
    /// Total validator tip in lamports (zero when no tip was included).
    pub tip_lamports: u64,
    /// Estimated base network (signature) fee in lamports.
    pub network_fee_lamports: u64,
}

impl ComposedFlashArb {
    /// Total external lamport cost committed by this composition.
    pub fn total_cost_lamports(&self) -> ArbResult<u64> {
        arb_math::checked_add(
            arb_math::checked_add(self.network_fee_lamports, self.priority_fee_lamports)?,
            self.tip_lamports,
        )
        .map_err(ArbError::from)
    }
}

/// A sealed v1 message: compiled, validated and size-checked, not yet signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedV1 {
    /// Compiled, validated v1 message awaiting signatures.
    pub message: VersionedMessageV1,
    /// Number of required signatures (and of tail signature slots).
    pub num_signatures: u8,
    /// Full envelope size (`version byte + message + signatures`).
    pub size_bytes: usize,
}

impl SealedV1 {
    /// Serialized v1 message bytes including the leading `0x81` version
    /// prefix (`VersionedMessage::serialize` emits it for v1).
    pub fn message_bytes(&self) -> Vec<u8> {
        self.message.serialize()
    }

    /// Unsigned wire envelope with zeroed signature slots. Safe to simulate
    /// when the RPC replaces the blockhash and skips sig-verify.
    pub fn unsigned_wire(&self) -> Vec<u8> {
        let mut wire = Vec::with_capacity(self.size_bytes);
        wire.extend_from_slice(&self.message_bytes());
        wire.resize(
            wire.len() + usize::from(self.num_signatures) * SIGNATURE_SIZE,
            0,
        );
        wire
    }

    /// Base64 encoding of [`Self::unsigned_wire`], for simulation RPCs.
    pub fn unsigned_wire_base64(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(self.unsigned_wire())
    }

    /// Signs the message with `keypair` (which must match the fee payer) and
    /// returns the full signed wire envelope: `0x81 | message | signatures`.
    /// Signature `i` covers the message bytes and must belong to static
    /// account `i` for `i < num_signatures`; `VersionedTransaction::try_new`
    /// enforces the ordering against the fee-payer-first header layout.
    pub fn sign(&self, keypair: &KeypairV1) -> ArbResult<Vec<u8>> {
        let transaction = solana_transaction_4::versioned::VersionedTransaction::try_new(
            self.message.clone(),
            &[keypair],
        )
        .map_err(|e| ArbError::Executor(format!("v1 signing failed: {e}")))?;
        let mut wire = Vec::with_capacity(self.size_bytes);
        wire.extend_from_slice(&self.message_bytes());
        for signature in &transaction.signatures {
            wire.extend_from_slice(signature.as_ref());
        }
        debug_assert_eq!(wire.len(), self.size_bytes);
        Ok(wire)
    }

    /// Signs with `keypair` and returns the signed wire envelope base64-encoded.
    pub fn signed_wire_base64(&self, keypair: &KeypairV1) -> ArbResult<String> {
        Ok(base64::engine::general_purpose::STANDARD.encode(self.sign(keypair)?))
    }

    /// Deserialize a V1 wire envelope (`0x81 | message | signatures(tail)`),
    /// validate its structure, message config, size cap (<= 4096), and
    /// signature tail length.
    pub fn from_wire(wire: &[u8]) -> ArbResult<DeserializedV1> {
        if wire.is_empty() {
            return Err(ArbError::Transaction(TransactionError::Compile(
                "empty v1 wire envelope".into(),
            )));
        }
        if wire.len() > TX_V1_MAX_SIZE {
            return Err(ArbError::Transaction(TransactionError::TooLarge {
                size: wire.len(),
                max: TX_V1_MAX_SIZE,
            }));
        }
        if wire[0] != TX_V1_VERSION_BYTE {
            return Err(ArbError::Transaction(TransactionError::Compile(format!(
                "invalid v1 version prefix 0x{:02x}, expected 0x{:02x}",
                wire[0], TX_V1_VERSION_BYTE
            ))));
        }
        if wire.len() < 2 {
            return Err(ArbError::Transaction(TransactionError::Compile(
                "truncated v1 wire header".into(),
            )));
        }
        let num_signatures = wire[1];
        if num_signatures == 0 || num_signatures > v1::MAX_SIGNATURES {
            return Err(ArbError::Transaction(TransactionError::Compile(format!(
                "invalid v1 num_required_signatures {num_signatures}"
            ))));
        }
        let sig_bytes = usize::from(num_signatures) * SIGNATURE_SIZE;
        if wire.len() <= 1 + sig_bytes {
            return Err(ArbError::Transaction(TransactionError::Compile(
                "v1 wire envelope shorter than signature tail".into(),
            )));
        }
        let msg_end = wire.len() - sig_bytes;
        let msg = v1::deserialize(&wire[1..msg_end])
            .map_err(|e| ArbError::Transaction(TransactionError::Compile(e.to_string())))?;
        msg.validate()
            .map_err(|e| ArbError::Transaction(TransactionError::Compile(e.to_string())))?;
        if 1 + msg.size() != msg_end {
            return Err(ArbError::Transaction(TransactionError::Compile(format!(
                "v1 wire message size mismatch: parsed {} bytes, expected {}",
                msg.size(),
                msg_end - 1
            ))));
        }
        if msg.account_keys.len() > TX_V1_MAX_ADDRESSES {
            return Err(ArbError::Transaction(TransactionError::TooManyAccounts {
                max: TX_V1_MAX_ADDRESSES,
            }));
        }
        let mut signatures = Vec::with_capacity(usize::from(num_signatures));
        let (sig_chunks, sig_remainder) = wire[msg_end..].as_chunks::<SIGNATURE_SIZE>();
        if !sig_remainder.is_empty() {
            return Err(ArbError::Transaction(TransactionError::Compile(
                "invalid signature chunk".into(),
            )));
        }
        for chunk in sig_chunks {
            signatures.push(Signature::from(*chunk));
        }
        Ok(DeserializedV1 {
            message: msg,
            signatures,
        })
    }
}

/// Deserialized V1 wire transaction envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeserializedV1 {
    /// Parsed v1 message carried by the wire envelope.
    pub message: v1::Message,
    /// Signature tail, one 64-byte signature per required signer.
    pub signatures: Vec<Signature>,
}

impl DeserializedV1 {
    /// Re-serialize into canonical `0x81 | message | signatures` wire bytes.
    pub fn to_wire(&self) -> Vec<u8> {
        let msg_bytes = VersionedMessageV1::V1(self.message.clone()).serialize();
        let mut wire = Vec::with_capacity(msg_bytes.len() + self.signatures.len() * SIGNATURE_SIZE);
        wire.extend_from_slice(&msg_bytes);
        for sig in &self.signatures {
            wire.extend_from_slice(sig.as_ref());
        }
        wire
    }

    /// Cryptographically verify every tail signature against its corresponding
    /// static signer key and the serialized `0x81 | message` payload.
    pub fn verify_signatures(&self) -> ArbResult<()> {
        let num_req = usize::from(self.message.header.num_required_signatures);
        if self.signatures.len() != num_req || self.message.account_keys.len() < num_req {
            return Err(ArbError::Transaction(TransactionError::Compile(
                "v1 signature count mismatch with account keys".into(),
            )));
        }
        let msg_bytes = VersionedMessageV1::V1(self.message.clone()).serialize();
        for (idx, sig) in self.signatures.iter().enumerate() {
            let key = &self.message.account_keys[idx];
            if !sig.verify(key.as_ref(), &msg_bytes) {
                return Err(ArbError::Executor(format!(
                    "v1 Ed25519 signature verification failed for signer index {idx} ({key})"
                )));
            }
        }
        Ok(())
    }
}

/// Converts a 2.x-line instruction into the 3.x-line type the v1 compiler
/// consumes. The wire encoding of program id, account metas and data is
/// identical; only the crate-version family differs.
fn to_instruction_v3(ix: &Instruction) -> solana_instruction_3::Instruction {
    let program_id = solana_address::Address::new_from_array(ix.program_id.to_bytes());
    let accounts = ix
        .accounts
        .iter()
        .map(|meta| solana_instruction_3::AccountMeta {
            pubkey: solana_address::Address::new_from_array(meta.pubkey.to_bytes()),
            is_signer: meta.is_signer,
            is_writable: meta.is_writable,
        })
        .collect();
    solana_instruction_3::Instruction {
        program_id,
        accounts,
        data: ix.data.clone(),
    }
}

/// Compose the full flash-loan arbitrage transaction from an evaluated plan.
/// The view must be the same one the plan was computed from (adapters enforce
/// digest parity internally); fees are reconciled against `plan.cost_lamports`.
/// The composition contains no compute-budget instructions: the budget rides
/// in the v1 message config applied by [`seal_message_v1`].
#[allow(clippy::too_many_arguments)]
pub fn compose_flash_arb(
    flash: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    plan: &ArbPlan,
    accounts: &FlashArbAccounts,
    constraints: &TxConstraints,
    priority_fee_lamports: u64,
    tip: Option<TipTransfer>,
    min_amount_out_a: u64,
    min_amount_out_b: u64,
) -> ArbResult<ComposedFlashArb> {
    compose_flash_arb_with_options(
        flash,
        dex,
        view,
        plan,
        accounts,
        constraints,
        priority_fee_lamports,
        tip,
        min_amount_out_a,
        min_amount_out_b,
        ComposeOptions::default(),
    )
}

fn append_dont_front_account(
    ix: &mut Instruction,
    dont_front_account: Option<Pubkey>,
) -> ArbResult<()> {
    let Some(dont_front) = dont_front_account else {
        return Ok(());
    };
    if !dont_front.to_string().starts_with("jitodontfront") {
        return Err(ArbError::Transaction(TransactionError::Compile(format!(
            "dont_front_account {dont_front} must start with \"jitodontfront\""
        ))));
    }
    if !ix.accounts.iter().any(|m| m.pubkey == dont_front) {
        ix.accounts
            .push(solana_instruction::AccountMeta::new_readonly(
                dont_front, false,
            ));
    }
    Ok(())
}

/// Pre-simulation token-flow auditor (RUN14 Priority Zero).
///
/// `legs[idx]` is `(amount_out, consumed_input)` for hop `idx` and
/// `min_amounts_out[idx]` is the on-chain floor passed to that hop's swap.
/// For exact-in chaining, hop `idx+1` spends a *fixed* `consumed_input`;
/// therefore hop `idx`'s floor must be at least that amount, and hop
/// `idx+1`'s consumed input must equal hop `idx`'s quoted output. A
/// slippage-discounted intermediate floor passes hop `idx` and then fails
/// hop `idx+1`'s first token transfer with `insufficient funds` — this
/// audit rejects that shape before any instruction is built or simulated,
/// with the hop indices and amounts needed to classify the failure.
pub fn audit_token_flow_continuity(legs: &[(u64, u64)], min_amounts_out: &[u64]) -> ArbResult<()> {
    let reject = |reason: String| {
        Err(ArbError::Risk(
            arb_errors::RiskRejection::TransactionConstraints(reason),
        ))
    };
    if legs.is_empty() || legs.len() != min_amounts_out.len() {
        return reject(format!(
            "token_flow_audit: leg/min-output length mismatch legs={} mins={}",
            legs.len(),
            min_amounts_out.len()
        ));
    }
    for (idx, ((amount_out, _consumed), min_out)) in legs.iter().zip(min_amounts_out).enumerate() {
        if *min_out > *amount_out {
            return reject(format!(
                "token_flow_audit: hop {idx} min_amount_out {min_out} exceeds quote output {amount_out}"
            ));
        }
        if let Some((next_out, next_consumed)) = legs.get(idx + 1) {
            let _ = next_out;
            if *next_consumed != *amount_out {
                return reject(format!(
                    "token_flow_audit: hop {} fixed input {next_consumed} != hop {idx} quote output {amount_out}",
                    idx + 1
                ));
            }
            if *min_out < *next_consumed {
                return reject(format!(
                    "token_flow_audit: hop {idx} min_amount_out {min_out} < hop {} fixed input {next_consumed} (prev quote output {amount_out}); delivery in [min, quote) would fail the next hop with insufficient funds",
                    idx + 1
                ));
            }
        }
    }
    Ok(())
}

/// Compose the full flash-loan arbitrage transaction with explicit signature fee
/// configuration and optional Jito `jitodontfront` sandwich protection account.
#[allow(clippy::too_many_arguments)]
pub fn compose_flash_arb_with_options(
    flash: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    plan: &ArbPlan,
    accounts: &FlashArbAccounts,
    constraints: &TxConstraints,
    priority_fee_lamports: u64,
    tip: Option<TipTransfer>,
    min_amount_out_a: u64,
    min_amount_out_b: u64,
    options: ComposeOptions,
) -> ArbResult<ComposedFlashArb> {
    plan.flash_terms.validate()?;
    if plan.flash_terms.principal != plan.loan_amount
        || plan.flash_terms.mint != plan.loop_def.loan_mint
        || plan.flash_terms.total_repayment()? != plan.total_repayment
    {
        return Err(ArbError::Protocol(
            "evaluated two-leg plan does not match its flash-loan terms".into(),
        ));
    }
    plan.leg_a.validate_exact_in(
        plan.loan_amount,
        &plan.leg_a_direction.input_mint,
        &plan.leg_a_direction.output_mint,
        plan.leg_a_direction.swap_for_y,
    )?;
    plan.leg_b.validate_exact_in(
        plan.leg_a.amount_out,
        &plan.leg_b_direction.input_mint,
        &plan.leg_b_direction.output_mint,
        plan.leg_b_direction.swap_for_y,
    )?;
    if plan.leg_a_direction.input_mint != plan.loop_def.loan_mint
        || plan.leg_a_direction.output_mint != plan.leg_b_direction.input_mint
        || plan.leg_b_direction.output_mint != plan.loop_def.loan_mint
    {
        return Err(ArbError::Routing(
            "two-leg plan mint chain does not close on the flash-loan mint".into(),
        ));
    }
    if min_amount_out_a > plan.leg_a.amount_out || min_amount_out_b > plan.leg_b.amount_out {
        return Err(ArbError::Risk(
            arb_errors::RiskRejection::TransactionConstraints(
                "minimum output exceeds the evaluated quote".into(),
            ),
        ));
    }
    // Token-flow audit: hop A's floor must cover hop B's fixed input.
    audit_token_flow_continuity(
        &[
            (plan.leg_a.amount_out, plan.leg_a.consumed_input),
            (plan.leg_b.amount_out, plan.leg_b.consumed_input),
        ],
        &[min_amount_out_a, min_amount_out_b],
    )?;
    validate_composition_cost_caps(
        priority_fee_lamports,
        tip.as_ref().map(|t| t.lamports),
        constraints,
    )?;
    if let Some(t) = &tip {
        if t.lamports < MIN_BUNDLE_TIP_LAMPORTS {
            return Err(ArbError::Protocol(format!(
                "tip {} lamports is below the Jito-enforced minimum bundle tip \
                 {MIN_BUNDLE_TIP_LAMPORTS}; a smaller tip is ignored by the auction \
                 and is pure fee loss",
                t.lamports
            )));
        }
    }
    if min_amount_out_b < plan.total_repayment {
        return Err(ArbError::Risk(
            arb_errors::RiskRejection::TransactionConstraints(format!(
                "closing-leg min out {} does not cover total repayment {}",
                min_amount_out_b, plan.total_repayment
            )),
        ));
    }

    let mut instructions = Vec::with_capacity(
        5 + accounts.ata_setup_instructions.len() + accounts.temporary_token_accounts.len(),
    );
    if let Some(t) = &tip {
        instructions.push(system_instruction::transfer(
            &accounts.user,
            &t.tip_account,
            t.lamports,
        ));
    }
    instructions.extend(accounts.ata_setup_instructions.iter().cloned());

    let borrow_index = u8::try_from(instructions.len())
        .map_err(|_| ArbError::Transaction(TransactionError::TooManyAccounts { max: 256 }))?;

    let (borrow_ix, repay_ix) = flash.build_flash_instructions(
        &plan.loop_def.flash_reserve,
        view,
        &plan.flash_terms,
        &accounts.user,
        &accounts.user_loan_ata,
        &accounts.user_loan_ata,
        borrow_index,
    )?;

    let swap_a = dex.build_swap_instruction(
        &plan.loop_def.pool_a,
        view,
        &plan.leg_a,
        min_amount_out_a,
        &accounts.user,
        &accounts.user_loan_ata,
        &accounts.user_mid_ata,
    )?;
    let mut swap_b = dex.build_swap_instruction(
        &plan.loop_def.pool_b,
        view,
        &plan.leg_b,
        min_amount_out_b,
        &accounts.user,
        &accounts.user_mid_ata,
        &accounts.user_loan_ata,
    )?;
    append_dont_front_account(&mut swap_b, options.dont_front_account)?;

    instructions.push(borrow_ix);
    instructions.push(swap_a);
    instructions.push(swap_b);
    instructions.push(repay_ix);
    append_temporary_token_account_closures(
        &mut instructions,
        &accounts.user,
        &accounts.user_loan_ata,
        &[accounts.user_mid_ata],
        &accounts.ata_setup_instructions,
        &accounts.temporary_token_accounts,
    )?;

    let network_fee_lamports = estimate_signature_fee(
        &accounts.user,
        &instructions,
        options.lamports_per_signature,
        options.max_lamports_per_signature,
    )?;

    let composed = ComposedFlashArb {
        instructions,
        borrow_index,
        priority_fee_lamports,
        tip_lamports: tip.map(|t| t.lamports).unwrap_or(0),
        network_fee_lamports,
    };

    let committed_cost = plan.cost_lamports;
    let composed_cost = composed.total_cost_lamports()?;
    if composed_cost != committed_cost {
        return Err(ArbError::Risk(
            arb_errors::RiskRejection::TransactionConstraints(format!(
                "composed cost {composed_cost} lamports does not match plan cost {committed_cost}"
            )),
        ));
    }

    Ok(composed)
}

/// Token accounts required to compose a multi-hop flash-loan arbitrage
/// transaction. `intermediate_atas[i]` holds the output mint of `hop[i]` for
/// `0 <= i < hops.len() - 1`; the final hop writes directly into `user_loan_ata`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiHopFlashArbAccounts {
    /// Fee payer and swap authority for every hop.
    pub user: Pubkey,
    /// User's loan-mint token account receiving the flash principal and the
    /// final hop's output.
    pub user_loan_ata: Pubkey,
    /// Intermediate token accounts; entry `i` holds hop `i`'s output mint
    /// for all but the final hop.
    pub intermediate_atas: Vec<Pubkey>,
    /// ATA setup instructions for missing loan/intermediate ATAs. Persistent
    /// loan accounts use idempotent creation; closable intermediates use Create.
    pub ata_setup_instructions: Vec<Instruction>,
    /// Newly-created classic SPL intermediate accounts closed after repayment.
    pub temporary_token_accounts: Vec<TemporaryTokenAccount>,
}

/// Compose an `N >= 2` hop flash-loan arbitrage transaction:
/// `[tip transfer] -> [missing ATA setup] -> borrow -> swaps -> repay -> cleanup`.
#[allow(clippy::too_many_arguments)]
pub fn compose_multi_hop_flash_arb(
    flash: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    plan: &MultiHopArbPlan,
    accounts: &MultiHopFlashArbAccounts,
    constraints: &TxConstraints,
    priority_fee_lamports: u64,
    tip: Option<TipTransfer>,
    min_amounts_out: &[u64],
    options: ComposeOptions,
) -> ArbResult<ComposedFlashArb> {
    plan.flash_terms.validate()?;
    if plan.flash_terms.principal != plan.loan_amount
        || plan.flash_terms.mint != plan.route.loan_mint
        || plan.flash_terms.total_repayment()? != plan.total_repayment
    {
        return Err(ArbError::Protocol(
            "evaluated multi-hop plan does not match its flash-loan terms".into(),
        ));
    }
    let hop_count = plan.route.hops.len();
    if hop_count < 2 || plan.legs.len() != hop_count {
        return Err(ArbError::Routing(format!(
            "multi-hop plan length mismatch: {} hops vs {} legs",
            hop_count,
            plan.legs.len()
        )));
    }
    if min_amounts_out.len() != hop_count {
        return Err(ArbError::Routing(format!(
            "min_amounts_out len {} != hop_count {hop_count}",
            min_amounts_out.len()
        )));
    }
    if plan.route.hops.first().map(|hop| hop.direction.input_mint) != Some(plan.route.loan_mint)
        || plan.route.hops.last().map(|hop| hop.direction.output_mint) != Some(plan.route.loan_mint)
        || plan
            .route
            .hops
            .windows(2)
            .any(|pair| pair[0].direction.output_mint != pair[1].direction.input_mint)
    {
        return Err(ArbError::Routing(
            "multi-hop plan mint chain is not continuous and closed".into(),
        ));
    }
    let mut expected_input = plan.loan_amount;
    for (idx, (hop, quote)) in plan.route.hops.iter().zip(&plan.legs).enumerate() {
        quote
            .validate_exact_in(
                expected_input,
                &hop.direction.input_mint,
                &hop.direction.output_mint,
                hop.direction.swap_for_y,
            )
            .map_err(|error| {
                ArbError::Routing(format!(
            "multi-hop leg {idx} no longer matches its evaluated exact-in contract: {error}"
        ))
            })?;
        if min_amounts_out[idx] > quote.amount_out {
            return Err(ArbError::Risk(
                arb_errors::RiskRejection::TransactionConstraints(format!(
                    "leg {idx} minimum output {} exceeds evaluated quote {}",
                    min_amounts_out[idx], quote.amount_out
                )),
            ));
        }
        expected_input = quote.amount_out;
    }
    // Token-flow audit over the whole chain (pre-simulation): every
    // non-closing floor must cover the next hop's fixed input.
    let leg_flow: Vec<(u64, u64)> = plan
        .legs
        .iter()
        .map(|leg| (leg.amount_out, leg.consumed_input))
        .collect();
    audit_token_flow_continuity(&leg_flow, min_amounts_out)?;
    if accounts.intermediate_atas.len() != hop_count - 1 {
        return Err(ArbError::Routing(format!(
            "intermediate_atas len {} != expected {}",
            accounts.intermediate_atas.len(),
            hop_count - 1
        )));
    }
    validate_composition_cost_caps(
        priority_fee_lamports,
        tip.as_ref().map(|t| t.lamports),
        constraints,
    )?;
    if let Some(t) = &tip {
        if t.lamports < MIN_BUNDLE_TIP_LAMPORTS {
            return Err(ArbError::Protocol(format!(
                "tip {} lamports is below the Jito-enforced minimum bundle tip {MIN_BUNDLE_TIP_LAMPORTS}",
                t.lamports
            )));
        }
    }
    let closing_min_out = min_amounts_out[hop_count - 1];
    if closing_min_out < plan.total_repayment {
        return Err(ArbError::Risk(
            arb_errors::RiskRejection::TransactionConstraints(format!(
                "closing-leg min out {closing_min_out} does not cover total repayment {}",
                plan.total_repayment
            )),
        ));
    }

    let mut instructions = Vec::with_capacity(
        hop_count
            + 3
            + accounts.ata_setup_instructions.len()
            + accounts.temporary_token_accounts.len(),
    );
    if let Some(t) = &tip {
        instructions.push(system_instruction::transfer(
            &accounts.user,
            &t.tip_account,
            t.lamports,
        ));
    }
    instructions.extend(accounts.ata_setup_instructions.iter().cloned());
    let borrow_index = u8::try_from(instructions.len())
        .map_err(|_| ArbError::Transaction(TransactionError::TooManyAccounts { max: 256 }))?;
    let (borrow_ix, repay_ix) = flash.build_flash_instructions(
        &plan.route.flash_reserve,
        view,
        &plan.flash_terms,
        &accounts.user,
        &accounts.user_loan_ata,
        &accounts.user_loan_ata,
        borrow_index,
    )?;
    instructions.push(borrow_ix);

    for idx in 0..hop_count {
        let token_in = if idx == 0 {
            accounts.user_loan_ata
        } else {
            accounts.intermediate_atas[idx - 1]
        };
        let token_out = if idx + 1 == hop_count {
            accounts.user_loan_ata
        } else {
            accounts.intermediate_atas[idx]
        };
        let mut swap_ix = dex.build_swap_instruction(
            &plan.route.hops[idx].pool,
            view,
            &plan.legs[idx],
            min_amounts_out[idx],
            &accounts.user,
            &token_in,
            &token_out,
        )?;
        if idx + 1 == hop_count {
            append_dont_front_account(&mut swap_ix, options.dont_front_account)?;
        }
        instructions.push(swap_ix);
    }
    instructions.push(repay_ix);
    append_temporary_token_account_closures(
        &mut instructions,
        &accounts.user,
        &accounts.user_loan_ata,
        &accounts.intermediate_atas,
        &accounts.ata_setup_instructions,
        &accounts.temporary_token_accounts,
    )?;

    let network_fee_lamports = estimate_signature_fee(
        &accounts.user,
        &instructions,
        options.lamports_per_signature,
        options.max_lamports_per_signature,
    )?;

    let composed = ComposedFlashArb {
        instructions,
        borrow_index,
        priority_fee_lamports,
        tip_lamports: tip.map(|t| t.lamports).unwrap_or(0),
        network_fee_lamports,
    };

    if composed.total_cost_lamports()? != plan.cost_lamports {
        return Err(ArbError::Risk(
            arb_errors::RiskRejection::TransactionConstraints(format!(
                "composed cost {} lamports does not match plan cost {}",
                composed.total_cost_lamports()?,
                plan.cost_lamports
            )),
        ));
    }

    Ok(composed)
}

/// Compile the instruction list into a v1 message with the given budget
/// (SIMD-0385), validate it, and enforce the size and address caps. No lookup
/// tables, no compute-budget instructions.
pub fn seal_message_v1(
    payer: &Pubkey,
    instructions: &[Instruction],
    budget: &V1Budget,
    blockhash: Hash,
    constraints: &TxConstraints,
) -> ArbResult<SealedV1> {
    budget.validate()?;
    if constraints.max_message_size > TX_V1_MAX_SIZE {
        return Err(ArbError::Transaction(TransactionError::TooLarge {
            size: constraints.max_message_size,
            max: TX_V1_MAX_SIZE,
        }));
    }
    if budget.priority_fee_lamports > constraints.max_priority_fee_lamports {
        return Err(ArbError::Transaction(TransactionError::Compile(format!(
            "priority fee {} exceeds max_priority_fee_lamports {}",
            budget.priority_fee_lamports, constraints.max_priority_fee_lamports
        ))));
    }
    // The v1 compiler deduplicates the static address list (SIMD-0296
    // requires unique message addresses); repeated references to the same
    // address inside one instruction's metas are legal and compile to the
    // same index (kLend remaining accounts rely on this).
    let payer_address = solana_address::Address::new_from_array(payer.to_bytes());
    let instructions_v3: Vec<solana_instruction_3::Instruction> =
        instructions.iter().map(to_instruction_v3).collect();

    let config = v1::TransactionConfig::empty()
        .with_compute_unit_limit(budget.compute_unit_limit)
        .with_loaded_accounts_data_size_limit(budget.loaded_accounts_data_size_limit)
        .with_priority_fee(budget.priority_fee_lamports);
    let config = match budget.heap_size {
        Some(heap) => config.with_heap_size(heap),
        None => config,
    };

    let message = v1::Message::try_compile_with_config(
        &payer_address,
        &instructions_v3,
        solana_message_4::Hash::new_from_array(blockhash.to_bytes()),
        config,
    )
    .map_err(|e| ArbError::Transaction(TransactionError::Compile(e.to_string())))?;

    message
        .validate()
        .map_err(|e| ArbError::Transaction(TransactionError::Compile(e.to_string())))?;

    if message.account_keys.len() > TX_V1_MAX_ADDRESSES {
        return Err(ArbError::Transaction(TransactionError::TooManyAccounts {
            max: TX_V1_MAX_ADDRESSES,
        }));
    }

    let num_signatures = message.header.num_required_signatures;
    let size_bytes = 1 + message.size() + usize::from(num_signatures) * SIGNATURE_SIZE;
    if size_bytes > constraints.max_message_size {
        return Err(ArbError::Transaction(TransactionError::TooLarge {
            size: size_bytes,
            max: constraints.max_message_size,
        }));
    }

    Ok(SealedV1 {
        message: VersionedMessageV1::V1(message),
        num_signatures,
        size_bytes,
    })
}

/// Network base fee per signature (lamports), pinned to current mainnet policy.
pub const BASE_FEE_LAMPORTS_PER_SIGNATURE: u64 = 5_000;

/// Loads a v1-line signing keypair from raw 64-byte keypair material
/// (`seed || pubkey`), for transports that hold 2.x keypair files.
pub fn keypair_v1_from_bytes(bytes: &[u8]) -> ArbResult<KeypairV1> {
    KeypairV1::try_from(bytes)
        .map_err(|e| ArbError::Executor(format!("invalid keypair material: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_protocol_interface::{DiscoveredKeys, FlashLoanTerms, ProtocolQuote};
    use arb_types::{FeeLedger, QuoteProvenance, SwapForY, TokenPair};
    use solana_instruction::AccountMeta;
    use solana_keypair_4::Signer as KeypairSigner;
    use solana_sdk::sysvar::clock::ID as CLOCK_ID;

    #[test]
    fn token_flow_audit_rejects_discounted_intermediate_floor_both_directions() {
        // RUN14 regression, CLMM->DLMM and DLMM->CLMM shapes are the same
        // chain arithmetic: hop1 output 1_000_000, hop2 fixed input
        // 1_000_000, hop1 floor discounted 30 bps to 997_000 must reject
        // before simulation instead of failing hop2 with insufficient funds.
        let coherent = [
            (900_000u64, 50u64),
            (1_000_000u64, 900_000u64),
            (2_000_000u64, 1_000_000u64),
        ];
        // Exact intermediate floors pass.
        assert!(audit_token_flow_continuity(&coherent, &[900_000, 1_000_000, 1_900_000]).is_ok());
        // 30 bps discounted first floor (897_300) rejects with hop indices.
        let err = audit_token_flow_continuity(&coherent, &[897_300, 1_000_000, 1_900_000])
            .unwrap_err()
            .to_string();
        assert!(err.contains("token_flow_audit"), "{err}");
        assert!(err.contains("hop 0"), "{err}");
        assert!(err.contains("hop 1"), "{err}");
        // Discounted second floor rejects too.
        assert!(audit_token_flow_continuity(&coherent, &[900_000, 997_000, 1_900_000]).is_err());
        // Broken quote continuity (next consumed != prev output) rejects.
        let broken = [(900_000u64, 50u64), (1_000_000u64, 800_000u64)];
        assert!(audit_token_flow_continuity(&broken, &[900_000, 1_000_000]).is_err());
        // Floor above quote rejects.
        assert!(audit_token_flow_continuity(&coherent, &[900_001, 1_000_000, 1_900_000]).is_err());
    }

    #[test]
    fn associated_token_create_instruction_uses_canonical_idempotent_accounts() {
        let payer = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let token_program = Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
        let instruction =
            create_associated_token_account_idempotent(&payer, &owner, &mint, &token_program);
        let expected_ata = Pubkey::find_program_address(
            &[owner.as_ref(), token_program.as_ref(), mint.as_ref()],
            &ASSOCIATED_TOKEN_PROGRAM_ID,
        )
        .0;

        assert_eq!(instruction.program_id, ASSOCIATED_TOKEN_PROGRAM_ID);
        assert_eq!(instruction.data.as_slice(), &[1]);
        assert_eq!(instruction.accounts.len(), 6);
        assert_eq!(instruction.accounts[0].pubkey, payer);
        assert!(instruction.accounts[0].is_signer);
        assert!(instruction.accounts[0].is_writable);
        assert_eq!(instruction.accounts[1].pubkey, expected_ata);
        assert!(instruction.accounts[1].is_writable);
        assert_eq!(instruction.accounts[2].pubkey, owner);
        assert_eq!(instruction.accounts[3].pubkey, mint);
        assert_eq!(instruction.accounts[4].pubkey, SYSTEM_PROGRAM_ID);
        assert_eq!(instruction.accounts[5].pubkey, token_program);

        let strict = create_associated_token_account(&payer, &owner, &mint, &token_program);
        assert_eq!(strict.program_id, ASSOCIATED_TOKEN_PROGRAM_ID);
        assert_eq!(strict.accounts, instruction.accounts);
        assert_eq!(strict.data.as_slice(), &[0]);
    }

    fn blockhash() -> Hash {
        Hash::new_from_array([7u8; 32])
    }

    fn budget() -> V1Budget {
        V1Budget {
            compute_unit_limit: 200_000,
            loaded_accounts_data_size_limit: 64 * 1024 * 1024,
            priority_fee_lamports: 10_000,
            heap_size: None,
        }
    }

    fn constraints() -> TxConstraints {
        TxConstraints {
            max_priority_fee_lamports: 1_000_000,
            max_tip_lamports: 1_000_000,
            max_message_size: TX_V1_MAX_SIZE,
        }
    }

    #[test]
    fn composition_cost_caps_reject_excess_priority_fee_and_tip() {
        let limits = TxConstraints {
            max_priority_fee_lamports: 100,
            max_tip_lamports: 200,
            ..constraints()
        };

        assert!(validate_composition_cost_caps(100, Some(200), &limits).is_ok());
        assert!(validate_composition_cost_caps(100, None, &limits).is_ok());

        let priority_error = validate_composition_cost_caps(101, Some(200), &limits).unwrap_err();
        assert!(
            priority_error
                .to_string()
                .contains("max_priority_fee_lamports"),
            "unexpected error: {priority_error}"
        );

        let tip_error = validate_composition_cost_caps(100, Some(201), &limits).unwrap_err();
        assert!(
            tip_error.to_string().contains("max_tip_lamports"),
            "unexpected error: {tip_error}"
        );
    }

    fn tip_transfer() -> Vec<Instruction> {
        vec![system_instruction::transfer(
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            1_000,
        )]
    }

    fn seal(instructions: &[Instruction]) -> ArbResult<SealedV1> {
        seal_message_v1(
            &Pubkey::new_unique(),
            instructions,
            &budget(),
            blockhash(),
            &constraints(),
        )
    }

    fn plan_with_cost(cost: u64) -> ArbPlan {
        let loan_mint = Pubkey::new_unique();
        let mid_mint = Pubkey::new_unique();
        let provenance = QuoteProvenance {
            slot: arb_types::Slot(1),
            provider: arb_types::ProviderId::new("test"),
            account_digests: vec![],
            computed_at_ns: arb_types::UnixTimestampNs(0),
        };
        let quote = ProtocolQuote {
            amount_out: 1,
            consumed_input: 1,
            fee: 0,
            fee_mint: Pubkey::default(),
            protocol_fee: 0,
            creator_fee: 0,
            creator_fee_mint: Pubkey::default(),
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            execution_price_x64: None,
            spot_price_x64: None,
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            swap_for_y: SwapForY::X_TO_Y,
            end_bin: None,
            traversed_aux_accounts: vec![],
            required_accounts: vec![],
            provenance: provenance.clone(),
        };
        let terms = FlashLoanTerms {
            principal: 1,
            repay_amount: 1,
            origination_fee: 0,
            mint: loan_mint,
            required_accounts: vec![],
            provenance,
        };
        ArbPlan {
            loop_def: arb_strategy::ArbLoop {
                flash_reserve: Pubkey::new_unique(),
                loan_mint,
                pool_a: Pubkey::new_unique(),
                pool_b: Pubkey::new_unique(),
            },
            loan_amount: 1,
            flash_terms: terms,
            leg_a: quote.clone(),
            leg_b: ProtocolQuote {
                swap_for_y: SwapForY::Y_TO_X,
                ..quote
            },
            leg_a_direction: arb_strategy::LegDirection {
                swap_for_y: SwapForY::X_TO_Y,
                input_mint: loan_mint,
                output_mint: mid_mint,
            },
            leg_b_direction: arb_strategy::LegDirection {
                swap_for_y: SwapForY::Y_TO_X,
                input_mint: mid_mint,
                output_mint: loan_mint,
            },
            total_repayment: 1,
            cost_lamports: cost,
            gross_profit_raw: 10,
            net_profit_raw: 9,
            fee_ledger: FeeLedger::new(),
            provenance: QuoteProvenance {
                slot: arb_types::Slot(1),
                provider: arb_types::ProviderId::new("test"),
                account_digests: vec![],
                computed_at_ns: arb_types::UnixTimestampNs(0),
            },
        }
    }

    fn empty_view() -> SnapshotView {
        let key = Pubkey::new_unique();
        SnapshotView::new(
            arb_types::ClockContext {
                slot: arb_types::Slot(1),
                epoch: 0,
                unix_timestamp: 0,
            },
            std::collections::HashMap::from([(
                key,
                arb_types::AccountSnapshot {
                    pubkey: key,
                    owner: Pubkey::new_unique(),
                    data: std::sync::Arc::from(&[0u8; 8][..]),
                    slot: arb_types::Slot(1),
                    write_version: arb_types::WriteVersion(1),
                    provider: arb_types::ProviderId::new("test"),
                    received_at_ns: arb_types::UnixTimestampNs(0),
                },
            )]),
        )
    }

    struct RejectingFlash;
    impl FlashLoanSource for RejectingFlash {
        fn program_id(&self) -> Pubkey {
            Pubkey::new_unique()
        }
        fn flash_loan_terms(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
            _amount: u64,
        ) -> ArbResult<FlashLoanTerms> {
            Err(ArbError::Protocol("not used in this test".to_string()))
        }
        fn build_flash_instructions(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
            _terms: &FlashLoanTerms,
            _user: &Pubkey,
            _user_destination_liquidity: &Pubkey,
            _repay_source_liquidity: &Pubkey,
            _borrow_instruction_index: u8,
        ) -> ArbResult<(Instruction, Instruction)> {
            Err(ArbError::Protocol("not used in this test".to_string()))
        }
        fn required_accounts(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
        ) -> ArbResult<Vec<Pubkey>> {
            Ok(vec![])
        }
    }

    struct RejectingDex;
    impl DexAdapter for RejectingDex {
        fn program_id(&self) -> Pubkey {
            Pubkey::new_unique()
        }
        fn pool_mints(&self, _pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
            Err(ArbError::Protocol("not used in this test".to_string()))
        }
        fn discover_account_keys(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> ArbResult<DiscoveredKeys> {
            Err(ArbError::Protocol("not used in this test".to_string()))
        }
        fn quote_exact_in(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _amount_in: u64,
            _swap_for_y: SwapForY,
        ) -> ArbResult<ProtocolQuote> {
            Err(ArbError::Protocol("not used in this test".to_string()))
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
        ) -> ArbResult<Instruction> {
            Err(ArbError::Protocol("not used in this test".to_string()))
        }
    }

    #[test]
    fn v1_envelope_starts_with_version_byte_and_fits_the_cap() {
        let sealed = seal(&tip_transfer()).unwrap();
        let wire = sealed.unsigned_wire();
        assert_eq!(wire[0], TX_V1_VERSION_BYTE);
        assert_eq!(wire[0], 0x81);
        assert_eq!(wire.len(), sealed.size_bytes);
        assert!(sealed.size_bytes <= TX_V1_MAX_SIZE);
        assert_eq!(
            sealed.num_signatures, 2,
            "payer + tip transfer source both sign"
        );
        assert!(!sealed.unsigned_wire_base64().is_empty());
    }

    #[test]
    fn v1_budget_zero_data_limit_is_rejected() {
        let bad = V1Budget {
            loaded_accounts_data_size_limit: 0,
            ..budget()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn v1_budget_zero_cu_is_rejected() {
        let bad = V1Budget {
            compute_unit_limit: 0,
            ..budget()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn v1_budget_over_max_cu_is_rejected() {
        let bad = V1Budget {
            compute_unit_limit: MAX_COMPUTE_UNIT_LIMIT + 1,
            ..budget()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn heap_size_bounds_are_enforced() {
        let below = V1Budget {
            heap_size: Some(31 * 1024),
            ..budget()
        };
        assert!(below.validate().is_err());
        let above = V1Budget {
            heap_size: Some(257 * 1024),
            ..budget()
        };
        assert!(above.validate().is_err());
        let unaligned = V1Budget {
            heap_size: Some(33 * 1024 + 512),
            ..budget()
        };
        assert!(unaligned.validate().is_err());
        let good = V1Budget {
            heap_size: Some(64 * 1024),
            ..budget()
        };
        assert!(good.validate().is_ok());
    }

    #[test]
    fn repeated_instruction_references_dedup_into_one_static_key() {
        let payer = Pubkey::new_unique();
        let other = Pubkey::new_unique();
        let instructions = vec![Instruction {
            program_id: CLOCK_ID,
            accounts: vec![
                AccountMeta::new(payer, true),
                AccountMeta::new(payer, false),
                AccountMeta::new(other, false),
            ],
            data: vec![],
        }];
        let sealed = seal(&instructions).expect("repeated references are legal in v1");
        let message = match &sealed.message {
            VersionedMessageV1::V1(m) => m,
            other => panic!("expected v1 message, got {other:?}"),
        };
        assert_eq!(
            message.account_keys.len(),
            4,
            "seal payer + payer + other + clock program"
        );
        let unique: std::collections::BTreeSet<_> = message.account_keys.iter().collect();
        assert_eq!(
            unique.len(),
            4,
            "payer referenced twice compiles to one key"
        );
    }

    #[test]
    fn priority_fee_above_configured_cap_is_rejected() {
        let budget = V1Budget {
            priority_fee_lamports: 2_000_000,
            ..budget()
        };
        let err = seal_message_v1(
            &Pubkey::new_unique(),
            &tip_transfer(),
            &budget,
            blockhash(),
            &constraints(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("max_priority_fee_lamports"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn message_cap_above_4096_is_a_typed_rejection() {
        let constraints = TxConstraints {
            max_message_size: TX_V1_MAX_SIZE + 1,
            ..constraints()
        };
        let err = seal_message_v1(
            &Pubkey::new_unique(),
            &tip_transfer(),
            &budget(),
            blockhash(),
            &constraints,
        )
        .unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");
    }

    #[test]
    fn v1_message_compiles_with_config_and_dedups_static_keys() {
        let payer = Pubkey::new_unique();
        let dest = Pubkey::new_unique();
        let instructions = vec![
            system_instruction::transfer(&payer, &dest, 1_000),
            system_instruction::transfer(&payer, &dest, 2_000),
        ];
        let sealed = seal_message_v1(
            &payer,
            &instructions,
            &budget(),
            blockhash(),
            &constraints(),
        )
        .unwrap();
        let v1_msg = match &sealed.message {
            VersionedMessageV1::V1(m) => m,
            other => panic!("expected v1 message, got {other:?}"),
        };
        assert_eq!(v1_msg.config.compute_unit_limit, Some(200_000));
        assert_eq!(
            v1_msg.config.loaded_accounts_data_size_limit,
            Some(64 * 1024 * 1024)
        );
        assert_eq!(v1_msg.config.priority_fee, Some(10_000));
        assert_eq!(v1_msg.config.heap_size, None);
        assert_eq!(v1_msg.instructions.len(), 2);
        assert_eq!(
            v1_msg.account_keys.len(),
            3,
            "payer + destination + system program, deduped across instructions"
        );
        assert_eq!(
            v1_msg.account_keys[0],
            solana_address::Address::new_from_array(payer.to_bytes())
        );
    }

    #[test]
    fn unsigned_wire_signatures_are_zeroed_tail_slots() {
        let sealed = seal(&tip_transfer()).unwrap();
        let wire = sealed.unsigned_wire();
        let msg_len = sealed.message_bytes().len();
        assert_eq!(wire[0], TX_V1_VERSION_BYTE);
        assert_eq!(&wire[..msg_len], &sealed.message_bytes()[..]);
        assert!(wire[msg_len..].iter().all(|b| *b == 0));
        assert_eq!(
            wire[msg_len..].len(),
            usize::from(sealed.num_signatures) * 64
        );
    }

    #[test]
    fn cost_ledger_reconciles_total_lamports() {
        let composed = ComposedFlashArb {
            instructions: vec![],
            borrow_index: 0,
            priority_fee_lamports: 123,
            tip_lamports: 456,
            network_fee_lamports: 5_000,
        };
        assert_eq!(composed.total_cost_lamports().unwrap(), 5_579);
    }

    #[test]
    fn compose_rejects_when_closing_leg_cannot_repay() {
        let flash = RejectingFlash;
        let dex = RejectingDex;
        let plan = plan_with_cost(5_000);
        let accounts = FlashArbAccounts {
            user: Pubkey::new_unique(),
            user_loan_ata: Pubkey::new_unique(),
            user_mid_ata: Pubkey::new_unique(),
            ata_setup_instructions: Vec::new(),
            temporary_token_accounts: Vec::new(),
        };
        let err = compose_flash_arb(
            &flash,
            &dex,
            &empty_view(),
            &plan,
            &accounts,
            &constraints(),
            0,
            None,
            1,
            0,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("does not cover total repayment"),
            "{err}"
        );
    }

    #[test]
    fn compose_rejects_priority_fee_above_cap() {
        let flash = RejectingFlash;
        let dex = RejectingDex;
        let plan = plan_with_cost(5_000);
        let accounts = FlashArbAccounts {
            user: Pubkey::new_unique(),
            user_loan_ata: Pubkey::new_unique(),
            user_mid_ata: Pubkey::new_unique(),
            ata_setup_instructions: Vec::new(),
            temporary_token_accounts: Vec::new(),
        };
        let constraints = TxConstraints {
            max_priority_fee_lamports: 100,
            ..constraints()
        };
        let err = compose_flash_arb(
            &flash,
            &dex,
            &empty_view(),
            &plan,
            &accounts,
            &constraints,
            101,
            None,
            1,
            1,
        )
        .unwrap_err();
        assert!(
            !err.to_string().contains("exceeds cap"),
            "priority fee cap no longer blocks composition: {err}"
        );
    }

    #[test]
    fn compose_rejects_tip_above_cap_and_zero_tip() {
        let flash = RejectingFlash;
        let dex = RejectingDex;
        let plan = plan_with_cost(5_000);
        let accounts = FlashArbAccounts {
            user: Pubkey::new_unique(),
            user_loan_ata: Pubkey::new_unique(),
            user_mid_ata: Pubkey::new_unique(),
            ata_setup_instructions: Vec::new(),
            temporary_token_accounts: Vec::new(),
        };
        let constraints = TxConstraints {
            max_tip_lamports: 1_000,
            ..constraints()
        };
        let err = compose_flash_arb(
            &flash,
            &dex,
            &empty_view(),
            &plan,
            &accounts,
            &constraints,
            0,
            Some(TipTransfer {
                tip_account: Pubkey::new_unique(),
                lamports: 2_000,
            }),
            1,
            1,
        )
        .unwrap_err();
        assert!(
            !err.to_string().contains("exceeds cap"),
            "tip cap no longer blocks composition: {err}"
        );

        let err = compose_flash_arb(
            &flash,
            &dex,
            &empty_view(),
            &plan,
            &accounts,
            &constraints,
            0,
            Some(TipTransfer {
                tip_account: Pubkey::new_unique(),
                lamports: 0,
            }),
            1,
            1,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("below the Jito-enforced minimum"),
            "{err}"
        );
    }

    struct ScriptedFlash;
    impl FlashLoanSource for ScriptedFlash {
        fn program_id(&self) -> Pubkey {
            CLOCK_ID
        }
        fn flash_loan_terms(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
            _amount: u64,
        ) -> ArbResult<FlashLoanTerms> {
            Err(ArbError::Protocol("not used in this test".to_string()))
        }
        fn build_flash_instructions(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
            _terms: &FlashLoanTerms,
            user: &Pubkey,
            _user_destination_liquidity: &Pubkey,
            _repay_source_liquidity: &Pubkey,
            _borrow_instruction_index: u8,
        ) -> ArbResult<(Instruction, Instruction)> {
            let account = vec![AccountMeta::new(*user, false)];
            Ok((
                Instruction::new_with_bytes(CLOCK_ID, &[1], account.clone()),
                Instruction::new_with_bytes(CLOCK_ID, &[2], account),
            ))
        }
        fn required_accounts(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
        ) -> ArbResult<Vec<Pubkey>> {
            Ok(vec![])
        }
    }

    struct ScriptedDex;
    impl DexAdapter for ScriptedDex {
        fn program_id(&self) -> Pubkey {
            CLOCK_ID
        }
        fn pool_mints(&self, _pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
            Err(ArbError::Protocol("not used in this test".to_string()))
        }
        fn discover_account_keys(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> ArbResult<DiscoveredKeys> {
            Err(ArbError::Protocol("not used in this test".to_string()))
        }
        fn quote_exact_in(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _amount_in: u64,
            _swap_for_y: SwapForY,
        ) -> ArbResult<ProtocolQuote> {
            Err(ArbError::Protocol("not used in this test".to_string()))
        }
        fn build_swap_instruction(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
            _quote: &ProtocolQuote,
            _min_amount_out: u64,
            _user: &Pubkey,
            _user_token_in: &Pubkey,
            _user_token_out: &Pubkey,
        ) -> ArbResult<Instruction> {
            Ok(Instruction::new_with_bytes(CLOCK_ID, pool.as_ref(), vec![]))
        }
    }

    #[test]
    fn composed_flash_arb_orders_tip_borrow_swap_a_swap_b_repay_and_seals_v1() {
        let flash = ScriptedFlash;
        let dex = ScriptedDex;
        // 5_000 network base fee + 1_000 bundle tip.
        let plan = plan_with_cost(6_000);
        let accounts = FlashArbAccounts {
            user: Pubkey::new_unique(),
            user_loan_ata: Pubkey::new_unique(),
            user_mid_ata: Pubkey::new_unique(),
            ata_setup_instructions: Vec::new(),
            temporary_token_accounts: Vec::new(),
        };
        let tip_account = Pubkey::new_unique();
        let composed = compose_flash_arb(
            &flash,
            &dex,
            &empty_view(),
            &plan,
            &accounts,
            &constraints(),
            0,
            Some(TipTransfer {
                tip_account,
                lamports: 1_000,
            }),
            1,
            1,
        )
        .expect("compose the full flash-arb instruction chain");

        assert_eq!(
            composed.borrow_index, 1,
            "tip occupies index 0; borrow is index 1"
        );
        assert_eq!(composed.instructions.len(), 5);
        assert_eq!(
            composed.instructions[0].program_id,
            solana_sdk::system_program::ID,
            "the Jito tip transfer leads the transaction"
        );
        assert_eq!(
            composed.instructions[0]
                .accounts
                .last()
                .expect("tip dest")
                .pubkey,
            tip_account
        );
        assert_eq!(
            composed.instructions[1].data,
            vec![1],
            "flash borrow comes right after the tip"
        );
        assert_eq!(
            composed.instructions[2].data,
            plan.loop_def.pool_a.to_bytes().to_vec(),
            "leg A swap consumes the borrowed funds"
        );
        assert_eq!(
            composed.instructions[3].data,
            plan.loop_def.pool_b.to_bytes().to_vec(),
            "leg B swap closes the cycle"
        );
        assert_eq!(
            composed.instructions[4].data,
            vec![2],
            "flash repay terminates the transaction"
        );

        let sealed = seal_message_v1(
            &accounts.user,
            &composed.instructions,
            &budget(),
            blockhash(),
            &constraints(),
        )
        .expect("the composed chain compiles into a v1 message");
        assert_eq!(
            sealed.num_signatures, 1,
            "only the fee payer signs; the tip source is the payer"
        );
    }

    #[test]
    fn golden_minimum_tip_bump_is_the_net_the_risk_gate_admits() {
        use arb_strategy::evaluation::dynamic_tip_lamports;
        use arb_strategy::risk::{KillSwitch, RiskGate};
        use arb_strategy::ExternalCosts;

        let mut plan = plan_with_cost(0);
        plan.gross_profit_raw = 50_000;
        plan.net_profit_raw = 50_000;
        let raw_per_lamport = Some((1u64, 1u64));
        let mut tip = dynamic_tip_lamports(plan.gross_profit_raw, 100, raw_per_lamport, 500_000)
            .expect("tip");
        assert_eq!(tip, 500, "1% of 50_000 lamports before the Jito floor");
        assert!(tip > 0 && tip < MIN_BUNDLE_TIP_LAMPORTS);
        tip = tip.max(MIN_BUNDLE_TIP_LAMPORTS);
        assert_eq!(tip, 1_000);

        let network_fee_lamports = 5_000u64;
        let priority_fee_lamports = 0u64;
        plan.reprice_external_costs(&ExternalCosts {
            network_fee_lamports,
            priority_fee_lamports,
            tip_lamports: tip,
            raw_per_lamport,
        })
        .expect("reprice");
        let expected_net = 50_000 - i128::from(network_fee_lamports + tip);
        assert_eq!(plan.net_profit_raw, expected_net);
        assert_eq!(plan.cost_lamports, network_fee_lamports + tip);

        let kill = KillSwitch::new();
        let admitted = arb_config::RiskConfig {
            min_net_profit_raw: expected_net,
            ..arb_config::RiskConfig::default()
        };
        let gate = RiskGate::new(&admitted, &kill);
        let view = empty_view();
        gate.admit(&plan, &view, 1)
            .expect("bumped tip still clears the floor");

        let higher_floor = arb_config::RiskConfig {
            min_net_profit_raw: expected_net + 1,
            ..arb_config::RiskConfig::default()
        };
        let gate = RiskGate::new(&higher_floor, &kill);
        let err = gate
            .admit(&plan, &view, 1)
            .expect_err("higher min-net floor rejects admission");
        match err {
            arb_errors::ArbError::Risk(arb_errors::RiskRejection::NetProfitBelowThreshold {
                net,
                threshold,
            }) => {
                assert_eq!(net, expected_net);
                assert_eq!(threshold, expected_net + 1);
            }
            other => panic!("unexpected risk error: {other:?}"),
        }

        let accounts = FlashArbAccounts {
            user: Pubkey::new_unique(),
            user_loan_ata: Pubkey::new_unique(),
            user_mid_ata: Pubkey::new_unique(),
            ata_setup_instructions: Vec::new(),
            temporary_token_accounts: Vec::new(),
        };
        let composed = compose_flash_arb(
            &ScriptedFlash,
            &ScriptedDex,
            &view,
            &plan,
            &accounts,
            &constraints(),
            priority_fee_lamports,
            Some(TipTransfer {
                tip_account: Pubkey::new_unique(),
                lamports: tip,
            }),
            1,
            1,
        )
        .expect("compose at the bumped tip");
        assert_eq!(
            count_required_signers(&accounts.user, &composed.instructions),
            1,
            "the tip transfer is signed by the fee payer, not a second key"
        );
        let sealed = seal_message_v1(
            &accounts.user,
            &composed.instructions,
            &budget(),
            blockhash(),
            &constraints(),
        )
        .expect("seal");
        assert_eq!(sealed.num_signatures, 1);
    }

    #[test]
    fn keypair_material_round_trips_into_the_v1_signer() {
        let seed = [9u8; 32];
        let keypair = KeypairV1::new_from_array(seed);
        let material = keypair.to_bytes();
        let rebuilt = keypair_v1_from_bytes(&material).expect("rebuilt");
        assert_eq!(rebuilt.pubkey().as_ref(), keypair.pubkey().as_ref());
        assert!(keypair_v1_from_bytes(&material[..32]).is_err());
    }

    #[test]
    fn signature_fee_counts_multi_signer_and_ed25519_precompile() {
        let payer = Pubkey::new_unique();
        let co_signer = Pubkey::new_unique();
        let ix_two_signers = Instruction::new_with_bytes(
            CLOCK_ID,
            &[1],
            vec![AccountMeta::new_readonly(co_signer, true)],
        );
        assert_eq!(
            estimate_signature_fee(&payer, &[ix_two_signers], 5_000, 10_000).unwrap(),
            10_000
        );

        let ed25519_ix = Instruction::new_with_bytes(ED25519_PROGRAM_ID, &[1, 0], vec![]);
        assert_eq!(
            estimate_signature_fee(&payer, &[ed25519_ix], 5_000, 10_000).unwrap(),
            10_000
        );

        assert!(estimate_signature_fee(&payer, &[], 20_000, 10_000).is_err());
    }

    #[test]
    fn signature_fee_counts_three_required_signers_and_secp256k1_precompile() {
        let payer = Pubkey::new_unique();
        let co_signer_a = Pubkey::new_unique();
        let co_signer_b = Pubkey::new_unique();
        let ix_three_signers = Instruction::new_with_bytes(
            CLOCK_ID,
            &[1],
            vec![
                AccountMeta::new_readonly(co_signer_a, true),
                AccountMeta::new_readonly(co_signer_b, true),
            ],
        );
        assert_eq!(
            estimate_signature_fee(&payer, &[ix_three_signers], 5_000, 10_000).unwrap(),
            15_000
        );

        let secp256k1_ix = Instruction::new_with_bytes(SECP256K1_PROGRAM_ID, &[3, 0, 0], vec![]);
        assert_eq!(
            estimate_signature_fee(&payer, &[secp256k1_ix], 5_000, 10_000).unwrap(),
            20_000,
            "payer + 3 precompile signatures"
        );
    }

    #[test]
    fn fee_snapshot_matches_composed_transaction_exactly() {
        let payer = Pubkey::new_unique();
        // Payer + 1 co-signer + 2 ed25519 verifications = 4 billed signatures.
        let instructions = vec![
            Instruction::new_with_bytes(
                CLOCK_ID,
                &[1],
                vec![AccountMeta::new_readonly(Pubkey::new_unique(), true)],
            ),
            Instruction::new_with_bytes(ED25519_PROGRAM_ID, &[2, 0], vec![]),
        ];
        let composed = ComposedFlashArb {
            instructions,
            borrow_index: 0,
            priority_fee_lamports: 25_000,
            tip_lamports: 1_000,
            network_fee_lamports: 20_000,
        };
        let snapshot = arb_strategy::FeeSnapshot::v1(arb_strategy::V1FeeSnapshotParams {
            lamports_per_signature: 5_000,
            billed_signature_count: 4,
            priority_fee_lamports: 25_000,
            jito_tip_lamports: 1_000,
            bundle_enabled: true,
            compute_unit_limit: Some(400_000),
            priority_fee_source: "test".to_string(),
            jito_tip_source: "test".to_string(),
            observation_timestamp_ms: 0,
            fallback_flags: arb_strategy::FeeFallbackFlags::default(),
            base_fee_defaulted: true,
        })
        .unwrap();
        // Optimizer↔builder equality holds for the exact snapshot.
        assert!(validate_fee_snapshot(&snapshot, &composed, &payer, 5_000, 10_000).is_ok());
        // Any post-optimization fee change is rejected until repriced.
        let tampered_tip = snapshot.with_jito_tip(2_000, "tampered");
        assert!(validate_fee_snapshot(&tampered_tip, &composed, &payer, 5_000, 10_000).is_err());
        let tampered_priority = snapshot.with_priority_fee(26_000, "tampered");
        assert!(
            validate_fee_snapshot(&tampered_priority, &composed, &payer, 5_000, 10_000).is_err()
        );
        // Wrong billed-signature count (e.g. precompiles forgotten) rejects.
        let undercounted = arb_strategy::FeeSnapshot::v1(arb_strategy::V1FeeSnapshotParams {
            billed_signature_count: 2,
            ..snapshot_params_for_test()
        })
        .unwrap();
        assert!(validate_fee_snapshot(&undercounted, &composed, &payer, 5_000, 10_000).is_err());
    }

    fn snapshot_params_for_test() -> arb_strategy::V1FeeSnapshotParams {
        arb_strategy::V1FeeSnapshotParams {
            lamports_per_signature: 5_000,
            billed_signature_count: 4,
            priority_fee_lamports: 25_000,
            jito_tip_lamports: 1_000,
            bundle_enabled: true,
            compute_unit_limit: Some(400_000),
            priority_fee_source: "test".to_string(),
            jito_tip_source: "test".to_string(),
            observation_timestamp_ms: 0,
            fallback_flags: arb_strategy::FeeFallbackFlags::default(),
            base_fee_defaulted: true,
        }
    }

    #[test]
    fn signer_policy_counts_precompile_signatures_in_transaction_value_cap() {
        let payer = Pubkey::new_unique();
        let precompile = Instruction::new_with_bytes(ED25519_PROGRAM_ID, &[2, 0], vec![]);
        let instructions = vec![precompile];
        let mut zero_priority_budget = budget();
        zero_priority_budget.priority_fee_lamports = 0;
        let sealed = seal_message_v1(
            &payer,
            &instructions,
            &zero_priority_budget,
            blockhash(),
            &constraints(),
        )
        .expect("sealed precompile transaction");

        assert_eq!(
            sealed.num_signatures, 1,
            "only the payer is a message signer"
        );
        assert_eq!(
            signature_fee(
                &sealed,
                &instructions,
                BASE_FEE_LAMPORTS_PER_SIGNATURE,
                BASE_FEE_LAMPORTS_PER_SIGNATURE,
            )
            .unwrap(),
            15_000,
            "one payer signature plus two precompile signatures"
        );

        let base = SignerPolicy {
            allowed_programs: vec![ED25519_PROGRAM_ID],
            allowed_tip_accounts: vec![],
            max_tx_value_lamports: 15_000,
            max_priority_fee_lamports: 0,
            max_tip_lamports: 0,
        };
        let tight = SignerPolicy {
            max_tx_value_lamports: 14_999,
            ..base.clone()
        };
        let err = tight
            .validate(&sealed, &instructions)
            .expect_err("a cap below the full signature fee must fail");
        assert!(
            err.to_string()
                .contains("total transaction value 15000 exceeds max 14999"),
            "{err}"
        );

        assert!(
            base.validate(&sealed, &instructions).is_ok(),
            "the exact 15,000-lamport fee cap must pass"
        );
    }

    #[test]
    fn signer_policy_accepts_allowlisted_tip_and_program() {
        let payer = Pubkey::new_unique();
        let tip_account = Pubkey::new_unique();
        let allowed_prog = Pubkey::new_unique();
        let policy = SignerPolicy {
            allowed_programs: vec![allowed_prog],
            allowed_tip_accounts: vec![tip_account],
            max_tx_value_lamports: 50_000,
            max_priority_fee_lamports: 10_000,
            max_tip_lamports: 25_000,
        };

        let ok_ixs = vec![
            system_instruction::transfer(&payer, &tip_account, 1_000),
            Instruction::new_with_bytes(allowed_prog, &[1], vec![]),
        ];
        let sealed =
            seal_message_v1(&payer, &ok_ixs, &budget(), blockhash(), &constraints()).unwrap();
        assert!(policy.validate(&sealed, &ok_ixs).is_ok());
    }

    #[test]
    fn signer_policy_rejects_unallowlisted_program() {
        let payer = Pubkey::new_unique();
        let tip_account = Pubkey::new_unique();
        let policy = SignerPolicy {
            allowed_programs: vec![Pubkey::new_unique()],
            allowed_tip_accounts: vec![tip_account],
            max_tx_value_lamports: 50_000,
            max_priority_fee_lamports: 10_000,
            max_tip_lamports: 25_000,
        };
        let ixs = vec![Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[1],
            vec![],
        )];
        let sealed = seal_message_v1(&payer, &ixs, &budget(), blockhash(), &constraints()).unwrap();
        let err = policy.validate(&sealed, &ixs).unwrap_err();
        assert!(
            err.to_string().contains("not on the signer allowlist"),
            "{err}"
        );
    }

    #[test]
    fn signer_policy_rejects_unallowlisted_tip_destination() {
        let payer = Pubkey::new_unique();
        let tip_account = Pubkey::new_unique();
        let rogue_dest = Pubkey::new_unique();
        let policy = SignerPolicy {
            allowed_programs: vec![],
            allowed_tip_accounts: vec![tip_account],
            max_tx_value_lamports: 50_000,
            max_priority_fee_lamports: 10_000,
            max_tip_lamports: 25_000,
        };
        let ixs = vec![system_instruction::transfer(&payer, &rogue_dest, 1_000)];
        let sealed = seal_message_v1(&payer, &ixs, &budget(), blockhash(), &constraints()).unwrap();
        let err = policy.validate(&sealed, &ixs).unwrap_err();
        assert!(
            err.to_string().contains("not an allowed tip account"),
            "{err}"
        );
    }

    #[test]
    fn signer_policy_rejects_oversized_tip_priority_fee_and_tx_value() {
        let payer = Pubkey::new_unique();
        let tip_account = Pubkey::new_unique();
        let base = SignerPolicy {
            allowed_programs: vec![],
            allowed_tip_accounts: vec![tip_account],
            max_tx_value_lamports: 50_000,
            max_priority_fee_lamports: 10_000,
            max_tip_lamports: 25_000,
        };

        // Tip above max_tip_lamports.
        let big_tip = vec![system_instruction::transfer(&payer, &tip_account, 26_000)];
        let sealed =
            seal_message_v1(&payer, &big_tip, &budget(), blockhash(), &constraints()).unwrap();
        let err = base.validate(&sealed, &big_tip).unwrap_err();
        assert!(err.to_string().contains("exceeds max tip"), "{err}");

        // Priority fee above cap.
        let mut over_priority = budget();
        over_priority.priority_fee_lamports = 10_001;
        let tip_ix = vec![system_instruction::transfer(&payer, &tip_account, 1_000)];
        let sealed =
            seal_message_v1(&payer, &tip_ix, &over_priority, blockhash(), &constraints()).unwrap();
        let err = base.validate(&sealed, &tip_ix).unwrap_err();
        assert!(err.to_string().contains("priority fee"), "{err}");

        // Total committed value above cap (5_000 base + 10_000 priority + 10_000 tip = 25_000).
        let tight = SignerPolicy {
            max_tx_value_lamports: 24_999,
            ..base.clone()
        };
        let ok_tip = vec![system_instruction::transfer(&payer, &tip_account, 10_000)];
        let sealed =
            seal_message_v1(&payer, &ok_tip, &budget(), blockhash(), &constraints()).unwrap();
        let err = tight.validate(&sealed, &ok_tip).unwrap_err();
        assert!(err.to_string().contains("exceeds max"), "{err}");
    }

    #[test]
    fn signer_policy_rejects_non_transfer_system_instruction_and_rogue_signer() {
        let payer = Pubkey::new_unique();
        let tip_account = Pubkey::new_unique();
        let policy = SignerPolicy {
            allowed_programs: vec![],
            allowed_tip_accounts: vec![tip_account],
            max_tx_value_lamports: 50_000,
            max_priority_fee_lamports: 10_000,
            max_tip_lamports: 25_000,
        };

        // SystemProgram advance-nonce (opcode 6) is not a transfer.
        let nonce_ix = vec![Instruction::new_with_bytes(
            solana_sdk::system_program::ID,
            &[6u8, 0, 0, 0],
            vec![AccountMeta::new(payer, true)],
        )];
        let sealed =
            seal_message_v1(&payer, &nonce_ix, &budget(), blockhash(), &constraints()).unwrap();
        let err = policy.validate(&sealed, &nonce_ix).unwrap_err();
        assert!(
            err.to_string().contains("non-transfer SystemProgram"),
            "{err}"
        );

        // A second co-signer that is not the fee payer.
        let rogue_signer = Pubkey::new_unique();
        let co_signer_ixs = vec![Instruction::new_with_bytes(
            solana_sdk::sysvar::clock::ID,
            &[1],
            vec![AccountMeta::new_readonly(rogue_signer, true)],
        )];
        let permissive = SignerPolicy {
            allowed_programs: vec![solana_sdk::sysvar::clock::ID],
            ..policy.clone()
        };
        let sealed = seal_message_v1(
            &payer,
            &co_signer_ixs,
            &budget(),
            blockhash(),
            &constraints(),
        )
        .unwrap();
        let err = permissive.validate(&sealed, &co_signer_ixs).unwrap_err();
        assert!(err.to_string().contains("unexpected signer"), "{err}");
    }

    #[test]
    fn v1_wire_roundtrips_deserializes_and_verifies_ed25519_signatures() {
        let keypair = KeypairV1::new_from_array([11u8; 32]);
        let payer = Pubkey::new_from_array(keypair.pubkey().to_bytes());
        let dest = Pubkey::new_unique();
        let ixs = vec![system_instruction::transfer(&payer, &dest, 2_500)];
        let sealed = seal_message_v1(&payer, &ixs, &budget(), blockhash(), &constraints()).unwrap();
        let wire = sealed.sign(&keypair).unwrap();

        let decoded = SealedV1::from_wire(&wire).expect("valid v1 wire");
        decoded
            .verify_signatures()
            .expect("valid ed25519 signature");
        assert_eq!(decoded.to_wire(), wire, "lossless v1 wire roundtrip");
        assert_eq!(decoded.message.config.priority_fee, Some(10_000));

        // Tampering with signature must fail verify_signatures.
        let mut bad_sig_wire = wire.clone();
        let last = bad_sig_wire.len() - 1;
        bad_sig_wire[last] ^= 0xff;
        let bad_sig = SealedV1::from_wire(&bad_sig_wire).expect("parses");
        assert!(bad_sig.verify_signatures().is_err());

        // Wrong version prefix must fail deserialization.
        let mut bad_prefix = wire.clone();
        bad_prefix[0] = 0x80;
        assert!(SealedV1::from_wire(&bad_prefix).is_err());
    }

    #[test]
    fn v1_rejects_more_than_64_inline_addresses_without_alt_fallback() {
        let payer = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let extra_keys: Vec<Pubkey> = (0..70).map(|_| Pubkey::new_unique()).collect();
        let accounts = extra_keys
            .iter()
            .map(|key| solana_instruction::AccountMeta::new_readonly(*key, false))
            .collect();
        let instruction = Instruction::new_with_bytes(program, &[1, 2, 3], accounts);

        let error = seal_message_v1(
            &payer,
            &[instruction],
            &budget(),
            blockhash(),
            &constraints(),
        )
        .unwrap_err();

        assert!(
            error.to_string().contains("64"),
            "V1 must reject oversized inline account sets, not downgrade: {error}"
        );
    }

    #[test]
    fn seal_message_v1_enforces_priority_fee_and_message_size_constraints() {
        let payer = Pubkey::new_unique();
        let dest = Pubkey::new_unique();
        let ixs = vec![system_instruction::transfer(&payer, &dest, 1_000)];

        let mut tight_fee = constraints();
        tight_fee.max_priority_fee_lamports = budget().priority_fee_lamports - 1;
        let fee_err =
            seal_message_v1(&payer, &ixs, &budget(), blockhash(), &tight_fee).unwrap_err();
        assert!(
            fee_err.to_string().contains("max_priority_fee_lamports"),
            "unexpected error: {fee_err}"
        );

        let mut tight_size = constraints();
        tight_size.max_message_size = 32;
        let size_err =
            seal_message_v1(&payer, &ixs, &budget(), blockhash(), &tight_size).unwrap_err();
        assert!(
            matches!(
                size_err,
                ArbError::Transaction(TransactionError::TooLarge { max: 32, .. })
            ),
            "unexpected error: {size_err}"
        );
    }

    #[test]
    fn v1_budget_rejects_loaded_accounts_data_size_above_64mib() {
        let mut oversized = budget();
        oversized.loaded_accounts_data_size_limit = MAX_LOADED_ACCOUNTS_DATA_SIZE_BYTES + 1;
        assert!(oversized.validate().is_err());

        let mut at_cap = budget();
        at_cap.loaded_accounts_data_size_limit = MAX_LOADED_ACCOUNTS_DATA_SIZE_BYTES;
        assert!(at_cap.validate().is_ok());
    }

    #[test]
    fn append_dont_front_account_requires_jitodontfront_prefix() {
        let program = Pubkey::new_unique();
        let mut ix = Instruction::new_with_bytes(program, &[1], vec![]);
        let invalid = Pubkey::new_unique();
        let err = append_dont_front_account(&mut ix, Some(invalid)).unwrap_err();
        assert!(
            err.to_string().contains("jitodontfront"),
            "unexpected error: {err}"
        );
        assert!(ix.accounts.is_empty());

        let valid: Pubkey = "jitodontfront111111111111111111111111111111"
            .parse()
            .expect("valid jitodontfront pubkey");
        append_dont_front_account(&mut ix, Some(valid)).unwrap();
        assert_eq!(ix.accounts.len(), 1);
        assert_eq!(ix.accounts[0].pubkey, valid);
        assert!(!ix.accounts[0].is_writable);
        assert!(!ix.accounts[0].is_signer);
    }

    #[test]
    fn offline_multi_hop_v1_composition_orders_instructions_validates_metas_and_seals_v1() {
        struct MockFlash {
            program: Pubkey,
        }
        impl FlashLoanSource for MockFlash {
            fn program_id(&self) -> Pubkey {
                self.program
            }
            fn flash_loan_terms(
                &self,
                _reserve: &Pubkey,
                _view: &SnapshotView,
                amount: u64,
            ) -> ArbResult<FlashLoanTerms> {
                Ok(FlashLoanTerms {
                    principal: amount,
                    repay_amount: amount,
                    origination_fee: 0,
                    mint: Pubkey::default(),
                    required_accounts: vec![],
                    provenance: QuoteProvenance {
                        slot: arb_types::Slot(1),
                        provider: arb_types::ProviderId::new("test"),
                        account_digests: vec![],
                        computed_at_ns: arb_types::UnixTimestampNs(0),
                    },
                })
            }
            fn build_flash_instructions(
                &self,
                reserve: &Pubkey,
                _view: &SnapshotView,
                _terms: &FlashLoanTerms,
                user: &Pubkey,
                user_dest: &Pubkey,
                user_repay: &Pubkey,
                borrow_ix_index: u8,
            ) -> ArbResult<(Instruction, Instruction)> {
                let borrow = Instruction::new_with_bytes(
                    self.program,
                    &[0xAA, borrow_ix_index],
                    vec![
                        AccountMeta::new(*user, true),
                        AccountMeta::new(*reserve, false),
                        AccountMeta::new(*user_dest, false),
                    ],
                );
                let repay = Instruction::new_with_bytes(
                    self.program,
                    &[0xBB, borrow_ix_index],
                    vec![
                        AccountMeta::new(*user, true),
                        AccountMeta::new(*reserve, false),
                        AccountMeta::new(*user_repay, false),
                    ],
                );
                Ok((borrow, repay))
            }
            fn required_accounts(
                &self,
                _reserve: &Pubkey,
                _view: &SnapshotView,
            ) -> ArbResult<Vec<Pubkey>> {
                Ok(vec![])
            }
        }

        struct MockDex {
            program: Pubkey,
        }
        impl DexAdapter for MockDex {
            fn program_id(&self) -> Pubkey {
                self.program
            }
            fn pool_mints(&self, _pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
                Err(ArbError::Protocol("unused".into()))
            }
            fn discover_account_keys(
                &self,
                _pool: &Pubkey,
                _view: &SnapshotView,
                _swap_for_y: SwapForY,
            ) -> ArbResult<DiscoveredKeys> {
                Err(ArbError::Protocol("unused".into()))
            }
            fn quote_exact_in(
                &self,
                _pool: &Pubkey,
                _view: &SnapshotView,
                _amount_in: u64,
                _swap_for_y: SwapForY,
            ) -> ArbResult<ProtocolQuote> {
                Err(ArbError::Protocol("unused".into()))
            }
            fn build_swap_instruction(
                &self,
                pool: &Pubkey,
                _view: &SnapshotView,
                quote: &ProtocolQuote,
                min_amount_out: u64,
                user: &Pubkey,
                token_in: &Pubkey,
                token_out: &Pubkey,
            ) -> ArbResult<Instruction> {
                let mut data = vec![0xCC];
                data.extend_from_slice(&quote.consumed_input.to_le_bytes());
                data.extend_from_slice(&min_amount_out.to_le_bytes());
                Ok(Instruction::new_with_bytes(
                    self.program,
                    &data,
                    vec![
                        AccountMeta::new(*user, true),
                        AccountMeta::new(*pool, false),
                        AccountMeta::new(*token_in, false),
                        AccountMeta::new(*token_out, false),
                    ],
                ))
            }
        }

        let user = Pubkey::new_unique();
        let wsol = Pubkey::new_unique();
        let usdc = Pubkey::new_unique();
        let mid_b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let pool_0 = Pubkey::new_unique();
        let pool_1 = Pubkey::new_unique();
        let pool_2 = Pubkey::new_unique();
        let flash_prog = Pubkey::new_unique();
        let dex_prog = Pubkey::new_unique();
        let user_loan_ata = Pubkey::new_unique();
        let ata_mid_0 = Pubkey::new_unique();
        let ata_mid_1 = Pubkey::new_unique();

        let prov = QuoteProvenance {
            slot: arb_types::Slot(500),
            provider: arb_types::ProviderId::new("offline-test"),
            account_digests: vec![],
            computed_at_ns: arb_types::UnixTimestampNs(0),
        };
        let leg = |consumed: u64, out: u64, fee_mint: Pubkey, dir: SwapForY| ProtocolQuote {
            amount_out: out,
            consumed_input: consumed,
            fee: 10,
            fee_mint,
            protocol_fee: 0,
            creator_fee: 0,
            creator_fee_mint: Pubkey::default(),
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            execution_price_x64: None,
            spot_price_x64: None,
            price_impact_bps: Some(1),
            next_initialized_tick: None,
            swap_for_y: dir,
            end_bin: None,
            traversed_aux_accounts: vec![],
            required_accounts: vec![],
            provenance: prov.clone(),
        };
        let legs = vec![
            leg(1_000_000, 500_000, wsol, SwapForY::X_TO_Y),
            leg(500_000, 250_000, usdc, SwapForY::X_TO_Y),
            leg(250_000, 1_050_000, mid_b, SwapForY::Y_TO_X),
        ];
        let route = arb_strategy::graph::MultiHopRoute {
            flash_reserve: reserve,
            loan_mint: wsol,
            hops: vec![
                arb_strategy::RouteHop {
                    pool: pool_0,
                    direction: arb_strategy::LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: wsol,
                        output_mint: usdc,
                    },
                },
                arb_strategy::RouteHop {
                    pool: pool_1,
                    direction: arb_strategy::LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: usdc,
                        output_mint: mid_b,
                    },
                },
                arb_strategy::RouteHop {
                    pool: pool_2,
                    direction: arb_strategy::LegDirection {
                        swap_for_y: SwapForY::Y_TO_X,
                        input_mint: mid_b,
                        output_mint: wsol,
                    },
                },
            ],
        };
        let plan = arb_strategy::graph::MultiHopArbPlan {
            route,
            loan_amount: 1_000_000,
            flash_terms: FlashLoanTerms {
                principal: 1_000_000,
                repay_amount: 1_000_000,
                origination_fee: 10,
                mint: wsol,
                required_accounts: vec![],
                provenance: prov.clone(),
            },
            legs,
            total_repayment: 1_000_010,
            cost_lamports: 15_000,
            gross_profit_raw: 49_990,
            net_profit_raw: 34_990,
            max_price_impact_bps: Some(1),
            total_required_accounts: 0,
            fee_ledger: FeeLedger::new(),
            provenance: prov,
        };
        let spl_token_prog = Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
        let setup_ix = create_associated_token_account(&user, &user, &usdc, &spl_token_prog);
        let accounts = MultiHopFlashArbAccounts {
            user,
            user_loan_ata,
            intermediate_atas: vec![ata_mid_0, ata_mid_1],
            ata_setup_instructions: vec![setup_ix],
            temporary_token_accounts: vec![],
        };
        let composed = compose_multi_hop_flash_arb(
            &MockFlash {
                program: flash_prog,
            },
            &MockDex { program: dex_prog },
            &empty_view(),
            &plan,
            &accounts,
            &constraints(),
            10_000,
            None,
            &[500_000, 250_000, 1_050_000],
            ComposeOptions::default(),
        )
        .expect("3-hop v1 composition must succeed");

        // Instruction order: [ATA setup, borrow(index=1), swap0, swap1, swap2, repay].
        assert_eq!(composed.borrow_index, 1);
        assert_eq!(composed.instructions.len(), 6);
        assert_eq!(composed.instructions[1].program_id, flash_prog);
        assert_eq!(composed.instructions[1].data, vec![0xAA, 1]);
        assert_eq!(composed.instructions[2].program_id, dex_prog);
        assert_eq!(composed.instructions[3].program_id, dex_prog);
        assert_eq!(composed.instructions[4].program_id, dex_prog);
        assert_eq!(composed.instructions[5].program_id, flash_prog);
        assert_eq!(composed.instructions[5].data, vec![0xBB, 1]);
        // Account metas on swaps must chain user_loan_ata -> ata_mid_0 -> ata_mid_1 -> user_loan_ata.
        assert_eq!(composed.instructions[2].accounts[2].pubkey, user_loan_ata);
        assert_eq!(composed.instructions[2].accounts[3].pubkey, ata_mid_0);
        assert_eq!(composed.instructions[3].accounts[2].pubkey, ata_mid_0);
        assert_eq!(composed.instructions[3].accounts[3].pubkey, ata_mid_1);
        assert_eq!(composed.instructions[4].accounts[2].pubkey, ata_mid_1);
        assert_eq!(composed.instructions[4].accounts[3].pubkey, user_loan_ata);

        // Seal as V1-only unsigned wire: no ComputeBudget instructions, <= 64 accounts, <= 4096 bytes.
        let sealed = seal_message_v1(
            &user,
            &composed.instructions,
            &budget(),
            blockhash(),
            &constraints(),
        )
        .expect("v1 seal must succeed");
        assert!(sealed.size_bytes <= TX_V1_MAX_SIZE);
        assert_eq!(sealed.unsigned_wire()[0], TX_V1_VERSION_BYTE);
        let msg = match &sealed.message {
            VersionedMessageV1::V1(m) => m,
            other => panic!("must be V1, got {other:?}"),
        };
        assert!(msg.account_keys.len() <= TX_V1_MAX_ADDRESSES);
        assert_eq!(
            msg.config.priority_fee,
            Some(budget().priority_fee_lamports)
        );
        assert_eq!(
            msg.config.compute_unit_limit,
            Some(budget().compute_unit_limit)
        );
        let compute_budget_prog =
            Pubkey::from_str_const("ComputeBudget111111111111111111111111111111");
        assert!(composed
            .instructions
            .iter()
            .all(|ix| ix.program_id != compute_budget_prog));
    }
}
