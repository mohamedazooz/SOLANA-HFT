//! Solana Legacy and Versioned V0 (with Address Lookup Tables) transaction
//! compilation, sealing, deserialization, and format selection (`V1` vs `V0`
//! vs `Legacy`).
//!
//! Legacy and V0 packets are capped at `1_232` bytes (IPv6 MTU) and carry
//! explicit `ComputeBudgetInstruction`s; Priority fee is computed as
//! `ceil(compute_unit_price_micro_lamports * compute_unit_limit / 1_000_000)`.

use crate::{
    seal_message_v1, SealedV1, TxConstraints, V1Budget, MAX_COMPUTE_UNIT_LIMIT, TX_V1_MAX_ADDRESSES,
};
use arb_errors::{ArbError, ArbResult, TransactionError};
use base64::Engine as _;
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;
use solana_sdk::address_lookup_table::AddressLookupTableAccount;
use solana_sdk::compute_budget::ComputeBudgetInstruction;
use solana_sdk::hash::Hash;
use solana_sdk::message::{v0, Message as LegacyMessage, VersionedMessage};
use solana_sdk::signature::{Keypair, Signature};
use solana_sdk::transaction::VersionedTransaction;
use std::collections::HashSet;

/// Standard UDP/MTU packet limit for Legacy and V0 Solana transactions.
pub const TX_LEGACY_V0_MAX_SIZE: usize = 1_232;

/// Maximum static + ALT-free addressable accounts per Legacy transaction.
pub const TX_LEGACY_MAX_ACCOUNTS: usize = 32;

/// Target transaction wire version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionFormat {
    Legacy,
    V0,
    V1,
}

/// Compute budget and priority fee parameters for Legacy / V0 transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V0Budget {
    pub compute_unit_limit: u32,
    pub compute_unit_price_micro_lamports: u64,
}

impl V0Budget {
    /// Total priority fee in lamports:
    /// `ceil(compute_unit_price_micro_lamports * compute_unit_limit / 1_000_000)`.
    pub fn priority_fee_lamports(&self) -> u64 {
        let num = u128::from(self.compute_unit_price_micro_lamports)
            .saturating_mul(u128::from(self.compute_unit_limit));
        u64::try_from(num.div_ceil(1_000_000)).unwrap_or(u64::MAX)
    }

    pub fn validate(&self) -> ArbResult<()> {
        if self.compute_unit_limit == 0 || self.compute_unit_limit > MAX_COMPUTE_UNIT_LIMIT {
            return Err(ArbError::Transaction(TransactionError::ComputeBudget {
                cu: self.compute_unit_limit,
                max: MAX_COMPUTE_UNIT_LIMIT,
            }));
        }
        Ok(())
    }
}

/// Sealed Legacy or V0 message (compiled and size-validated <= 1,232 bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedV0 {
    pub format: TransactionFormat,
    pub message: VersionedMessage,
    pub num_signatures: u8,
    pub size_bytes: usize,
}

impl SealedV0 {
    pub fn unsigned_wire(&self) -> ArbResult<Vec<u8>> {
        let tx = VersionedTransaction {
            signatures: vec![Signature::default(); usize::from(self.num_signatures)],
            message: self.message.clone(),
        };
        bincode::serialize(&tx)
            .map_err(|e| ArbError::Transaction(TransactionError::Compile(e.to_string())))
    }

    pub fn sign(&self, keypair: &Keypair) -> ArbResult<Vec<u8>> {
        let tx = VersionedTransaction::try_new(self.message.clone(), &[keypair])
            .map_err(|e| ArbError::Executor(format!("v0/legacy signing failed: {e}")))?;
        let wire = bincode::serialize(&tx)
            .map_err(|e| ArbError::Transaction(TransactionError::Compile(e.to_string())))?;
        if wire.len() > TX_LEGACY_V0_MAX_SIZE {
            return Err(ArbError::Transaction(TransactionError::TooLarge {
                size: wire.len(),
                max: TX_LEGACY_V0_MAX_SIZE,
            }));
        }
        Ok(wire)
    }

    pub fn signed_wire_base64(&self, keypair: &Keypair) -> ArbResult<String> {
        Ok(base64::engine::general_purpose::STANDARD.encode(self.sign(keypair)?))
    }

    pub fn from_wire(wire: &[u8]) -> ArbResult<VersionedTransaction> {
        if wire.is_empty() || wire.len() > TX_LEGACY_V0_MAX_SIZE {
            return Err(ArbError::Transaction(TransactionError::TooLarge {
                size: wire.len(),
                max: TX_LEGACY_V0_MAX_SIZE,
            }));
        }
        let tx: VersionedTransaction = bincode::deserialize(wire)
            .map_err(|e| ArbError::Transaction(TransactionError::Compile(e.to_string())))?;
        let num_req = usize::from(tx.message.header().num_required_signatures);
        if tx.signatures.len() != num_req {
            return Err(ArbError::Transaction(TransactionError::Compile(format!(
                "v0/legacy signature count {} != header {}",
                tx.signatures.len(),
                num_req
            ))));
        }
        Ok(tx)
    }
}

/// Sealed transaction across supported Solana wire versions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SealedTx {
    V1(SealedV1),
    V0(SealedV0),
}

impl SealedTx {
    pub fn format(&self) -> TransactionFormat {
        match self {
            SealedTx::V1(_) => TransactionFormat::V1,
            SealedTx::V0(s) => s.format,
        }
    }

    pub fn size_bytes(&self) -> usize {
        match self {
            SealedTx::V1(s) => s.size_bytes,
            SealedTx::V0(s) => s.size_bytes,
        }
    }
}

fn with_compute_budget_instructions(
    instructions: &[Instruction],
    budget: &V0Budget,
) -> Vec<Instruction> {
    let mut out = Vec::with_capacity(instructions.len() + 2);
    out.push(ComputeBudgetInstruction::set_compute_unit_limit(
        budget.compute_unit_limit,
    ));
    if budget.compute_unit_price_micro_lamports > 0 {
        out.push(ComputeBudgetInstruction::set_compute_unit_price(
            budget.compute_unit_price_micro_lamports,
        ));
    }
    out.extend_from_slice(instructions);
    out
}

/// Compile a V0 message with Address Lookup Tables and enforce the 1,232-byte cap.
pub fn seal_message_v0(
    payer: &Pubkey,
    instructions: &[Instruction],
    lookup_tables: &[AddressLookupTableAccount],
    budget: &V0Budget,
    blockhash: Hash,
    max_priority_fee_lamports: u64,
) -> ArbResult<SealedV0> {
    budget.validate()?;
    let priority_fee = budget.priority_fee_lamports();
    if priority_fee > max_priority_fee_lamports {
        return Err(ArbError::Risk(arb_errors::RiskRejection::PriorityFeeCap {
            requested: priority_fee,
            cap: max_priority_fee_lamports,
        }));
    }
    let full_ixs = with_compute_budget_instructions(instructions, budget);
    let msg = v0::Message::try_compile(payer, &full_ixs, lookup_tables, blockhash)
        .map_err(|e| ArbError::Transaction(TransactionError::Compile(e.to_string())))?;
    let num_signatures = msg.header.num_required_signatures;
    let versioned = VersionedMessage::V0(msg);
    let tx = VersionedTransaction {
        signatures: vec![Signature::default(); usize::from(num_signatures)],
        message: versioned.clone(),
    };
    let wire = bincode::serialize(&tx)
        .map_err(|e| ArbError::Transaction(TransactionError::Compile(e.to_string())))?;
    if wire.len() > TX_LEGACY_V0_MAX_SIZE {
        return Err(ArbError::Transaction(TransactionError::TooLarge {
            size: wire.len(),
            max: TX_LEGACY_V0_MAX_SIZE,
        }));
    }
    Ok(SealedV0 {
        format: TransactionFormat::V0,
        message: versioned,
        num_signatures,
        size_bytes: wire.len(),
    })
}

/// Compile a Legacy message with compute-budget instructions and enforce the 1,232-byte cap.
pub fn seal_message_legacy(
    payer: &Pubkey,
    instructions: &[Instruction],
    budget: &V0Budget,
    blockhash: Hash,
    max_priority_fee_lamports: u64,
) -> ArbResult<SealedV0> {
    budget.validate()?;
    let priority_fee = budget.priority_fee_lamports();
    if priority_fee > max_priority_fee_lamports {
        return Err(ArbError::Risk(arb_errors::RiskRejection::PriorityFeeCap {
            requested: priority_fee,
            cap: max_priority_fee_lamports,
        }));
    }
    let full_ixs = with_compute_budget_instructions(instructions, budget);
    let msg = LegacyMessage::new_with_blockhash(&full_ixs, Some(payer), &blockhash);
    let num_signatures = msg.header.num_required_signatures;
    let versioned = VersionedMessage::Legacy(msg);
    let tx = VersionedTransaction {
        signatures: vec![Signature::default(); usize::from(num_signatures)],
        message: versioned.clone(),
    };
    let wire = bincode::serialize(&tx)
        .map_err(|e| ArbError::Transaction(TransactionError::Compile(e.to_string())))?;
    if wire.len() > TX_LEGACY_V0_MAX_SIZE {
        return Err(ArbError::Transaction(TransactionError::TooLarge {
            size: wire.len(),
            max: TX_LEGACY_V0_MAX_SIZE,
        }));
    }
    Ok(SealedV0 {
        format: TransactionFormat::Legacy,
        message: versioned,
        num_signatures,
        size_bytes: wire.len(),
    })
}

/// Count unique account pubkeys across `payer`, `instructions`, and program IDs.
pub fn count_unique_accounts(payer: &Pubkey, instructions: &[Instruction]) -> usize {
    let mut keys = HashSet::new();
    keys.insert(*payer);
    for ix in instructions {
        keys.insert(ix.program_id);
        for meta in &ix.accounts {
            keys.insert(meta.pubkey);
        }
    }
    keys.len()
}

/// Select the optimal transaction version (`V1` up to 4096 bytes / 64 inline
/// accounts when supported; fallback to `V0` with ALTs up to 1232 bytes).
#[allow(clippy::too_many_arguments)]
pub fn seal_auto(
    payer: &Pubkey,
    instructions: &[Instruction],
    lookup_tables: &[AddressLookupTableAccount],
    v1_budget: &V1Budget,
    v0_budget: &V0Budget,
    blockhash: Hash,
    constraints: &TxConstraints,
    v1_runtime_supported: bool,
) -> ArbResult<SealedTx> {
    let unique_accounts = count_unique_accounts(payer, instructions);
    if v1_runtime_supported && unique_accounts <= TX_V1_MAX_ADDRESSES {
        match seal_message_v1(payer, instructions, v1_budget, blockhash, constraints) {
            Ok(v1) => return Ok(SealedTx::V1(v1)),
            Err(err) if !lookup_tables.is_empty() => {
                // Fall through to V0+ALT only if lookup tables can compress the message.
                let _ = err;
            }
            Err(err) => return Err(err),
        }
    }

    if !lookup_tables.is_empty() || !v1_runtime_supported {
        return seal_message_v0(
            payer,
            instructions,
            lookup_tables,
            v0_budget,
            blockhash,
            constraints.max_priority_fee_lamports,
        )
        .map(SealedTx::V0);
    }

    Err(ArbError::Transaction(TransactionError::TooManyAccounts {
        max: TX_V1_MAX_ADDRESSES,
    }))
}
