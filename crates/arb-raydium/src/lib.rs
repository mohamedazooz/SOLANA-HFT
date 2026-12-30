#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Raydium adapters: CPMM (`raydium-cp-swap`) and CLMM (AMM v3, `raydium-clmm`).
//!
//! Design invariants (docs/06, AGENTS.md — identical to `arb-meteora-dlmm`):
//! - Pure adapters: they read only from the supplied [`SnapshotView`] and never
//!   open an RPC/WebSocket connection.
//! - State layouts are decoded by explicit offset readers from
//!   `repr(C, packed)` Anchor `zero_copy` accounts. The layouts were verified
//!   field-by-field against the deployed IDLs
//!   (github.com/raydium-io/raydium-idl, cp-swap v0.2.0, clmm v0.1.0) and
//!   against the program sources at raydium-io/raydium-cp-swap @
//!   `3d69122790e97cd6aff24e8ba95940793773f58c` and raydium-io/raydium-clmm @
//!   `6d7a0f82d2f293c553c69aaf943377367c6c4cc6`. The curve, fee, tick, and
//!   bitmap math is a byte-exact port of those sources (rounding directions
//!   included). No floats anywhere; every intermediate is checked.
//! - Missing, stale, or unsupported state is rejected explicitly as typed
//!   [`AdapterRejection`]s: limit-order ticks, pools whose tick walk needs an
//!   absent bitmap extension, disabled pools, and active transfer hooks. Dynamic-fee
//!   pools use Raydium's volatility accumulator, time decay, and per-spacing
//!   fee recalculation.
//! - Token-2022 transfer fees are supported via the mint's `TransferFeeConfig`
//!   at the view's epoch, exactly as the on-chain `get_transfer_fee` does.
//! - Swap instructions are built exclusively from state that was quoted; a
//!   digest drift between quote-time and build-time state is a hard error.

mod clmm;
mod clmm_math;
mod cpmm;
pub mod u256;

pub use clmm::RaydiumClmmAdapter;
pub use cpmm::RaydiumCpmmAdapter;

use arb_errors::{ArbError, ArbResult, DecodeError, MathError};
use arb_types::SnapshotView;
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use spl_token_2022::extension::transfer_hook::TransferHook;
use spl_token_2022::extension::{BaseStateWithExtensions, ExtensionType, StateWithExtensions};
use spl_token_2022::state::{Account as TokenAccountState, AccountState, Mint};

/// Raydium CPMM (`cp-swap`) program, mainnet.
pub const CPMM_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C");
/// Raydium CLMM (AMM v3) program, mainnet.
pub const CLMM_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK");

/// `sighash("global", "swap_base_input")` — verified against the deployed
/// raydium-cp-swap IDL v0.2.0.
pub const CPMM_SWAP_BASE_INPUT_IX: [u8; 8] = [143, 190, 90, 218, 196, 30, 51, 222];
/// `sighash("global", "swap_v2")` — verified against the deployed
/// raydium-clmm IDL v0.1.0.
pub const CLMM_SWAP_V2_IX: [u8; 8] = [43, 4, 237, 11, 26, 201, 30, 98];

/// CPMM `PoolState` account length (8-byte discriminator + packed struct),
/// per `PoolState::LEN` in the cp-swap source.
pub const CPMM_POOL_STATE_LEN: usize = 637;
/// CLMM `PoolState` account length, per `PoolState::LEN` in the clmm source.
pub const CLMM_POOL_STATE_LEN: usize = 1544;
/// CLMM `ObservationState` account length, per `ObservationState::LEN`.
pub const CLMM_OBSERVATION_STATE_LEN: usize = 4483;
/// Byte offset of `ObservationState.pool_id` after discriminator, initialized,
/// recent_epoch, and observation_index.
pub const CLMM_OBSERVATION_POOL_ID_OFFSET: usize = 19;
/// CLMM `TickArrayState` account length.
pub const CLMM_TICK_ARRAY_LEN: usize = 10240;
/// CLMM `TickArrayBitmapExtension` account length
/// (`8 + 32 + 64 * 14 * 2`).
pub const CLMM_BITMAP_EXTENSION_LEN: usize = 1832;
/// CLMM `AmmConfig` account length, per `AmmConfig::LEN` in the clmm source
/// (`8 + 1 + 2 + 32 + 4 + 4 + 2 + 4 + 4 + 32 + 8*3 = 117`).
pub const CLMM_AMM_CONFIG_LEN: usize = 117;

/// Anchor discriminator of the CPMM `PoolState` account
/// (`sighash("account", "PoolState")`) — verified against the deployed
/// raydium-cp-swap IDL v0.2.0.
pub const CPMM_POOL_DISC: [u8; 8] = [247, 237, 227, 245, 215, 195, 222, 70];
/// Anchor discriminator of the CLMM `PoolState` account — verified against
/// the deployed raydium-clmm IDL v0.1.0 (identical to CPMM: both accounts
/// are named `PoolState`, so the preimage is the same).
pub const CLMM_POOL_DISC: [u8; 8] = [247, 237, 227, 245, 215, 195, 222, 70];
/// Anchor discriminator of the CLMM `TickArrayState` account.
pub const CLMM_TICK_ARRAY_DISC: [u8; 8] = [192, 155, 85, 205, 49, 249, 129, 42];
/// Anchor discriminator of the CLMM `TickArrayBitmapExtension` account.
pub const CLMM_BITMAP_EXTENSION_DISC: [u8; 8] = [60, 150, 36, 219, 97, 128, 139, 153];
/// Anchor discriminator of the CLMM `AmmConfig` account (identical to the
/// CPMM `AmmConfig` discriminator).
pub const CLMM_AMM_CONFIG_DISC: [u8; 8] = [218, 244, 33, 104, 203, 203, 43, 111];
/// Seed of the CPMM/CLMM `SupportMintAssociated` registry PDA.
pub const SUPPORT_MINT_SEED: &[u8] = b"support_mint";
/// `SupportMintAssociated::LEN` from the pinned cp-swap source:
/// discriminator + bump + mint + 8×u64 padding.
pub const SUPPORT_MINT_ASSOCIATED_LEN: usize = 8 + 1 + 32 + 64;
/// Anchor discriminator of `SupportMintAssociated`
/// (`sha256("account:SupportMintAssociated")[..8]`).
pub const SUPPORT_MINT_ASSOCIATED_DISC: [u8; 8] = [134, 40, 183, 79, 12, 112, 162, 53];

/// Reads a little-endian `u64` at `offset` from packed account bytes.
pub(crate) fn read_u64(data: &[u8], offset: usize) -> ArbResult<u64> {
    let bytes = data
        .get(offset..offset + 8)
        .ok_or_else(|| too_short(offset + 8, data.len()))?;
    Ok(u64::from_le_bytes(
        bytes
            .try_into()
            .map_err(|_| too_short(offset + 8, data.len()))?,
    ))
}

/// Reads a little-endian `u128` at `offset` from packed account bytes.
pub(crate) fn read_u128(data: &[u8], offset: usize) -> ArbResult<u128> {
    let bytes = data
        .get(offset..offset + 16)
        .ok_or_else(|| too_short(offset + 16, data.len()))?;
    Ok(u128::from_le_bytes(
        bytes
            .try_into()
            .map_err(|_| too_short(offset + 16, data.len()))?,
    ))
}

/// Reads a little-endian `i128` at `offset` from packed account bytes.
pub(crate) fn read_i128(data: &[u8], offset: usize) -> ArbResult<i128> {
    let bytes = data
        .get(offset..offset + 16)
        .ok_or_else(|| too_short(offset + 16, data.len()))?;
    Ok(i128::from_le_bytes(
        bytes
            .try_into()
            .map_err(|_| too_short(offset + 16, data.len()))?,
    ))
}

/// Reads a little-endian `i32` at `offset` from packed account bytes.
pub(crate) fn read_i32(data: &[u8], offset: usize) -> ArbResult<i32> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| too_short(offset + 4, data.len()))?;
    Ok(i32::from_le_bytes(
        bytes
            .try_into()
            .map_err(|_| too_short(offset + 4, data.len()))?,
    ))
}

/// Reads a `Pubkey` at `offset` from packed account bytes.
pub(crate) fn read_pubkey(data: &[u8], offset: usize) -> ArbResult<Pubkey> {
    let bytes = data
        .get(offset..offset + 32)
        .ok_or_else(|| too_short(offset + 32, data.len()))?;
    Ok(Pubkey::new_from_array(
        bytes
            .try_into()
            .map_err(|_| too_short(offset + 32, data.len()))?,
    ))
}

fn too_short(need: usize, got: usize) -> ArbError {
    ArbError::Decode(DecodeError::TooShort { need, got })
}

/// Ensures `data` starts with the 8-byte anchor discriminator `expected`.
pub(crate) fn require_discriminator(data: &[u8], expected: [u8; 8]) -> ArbResult<()> {
    if data.get(..8) == Some(&expected) {
        return Ok(());
    }
    Err(ArbError::Decode(DecodeError::Discriminator {
        expected,
        actual: data.iter().take(8).copied().collect(),
    }))
}

fn transfer_hook_is_fully_revoked(hook: &TransferHook) -> bool {
    Option::<Pubkey>::from(hook.authority).is_none()
        && Option::<Pubkey>::from(hook.program_id).is_none()
}

fn raydium_mint_extension_allowed(extension: ExtensionType) -> bool {
    matches!(
        extension,
        ExtensionType::TransferFeeConfig
            | ExtensionType::MetadataPointer
            | ExtensionType::TokenMetadata
            | ExtensionType::InterestBearingConfig
            | ExtensionType::ScaledUiAmount
            | ExtensionType::CpiGuard
            | ExtensionType::Pausable
            | ExtensionType::DefaultAccountState
    )
}

/// PDA of the per-mint `SupportMintAssociated` registry account.
pub(crate) fn support_mint_pda(program_id: &Pubkey, mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[SUPPORT_MINT_SEED, mint.as_ref()], program_id).0
}

/// True when the snapshot holds a program-owned registry account for `mint`.
pub(crate) fn support_mint_registered(
    view: &SnapshotView,
    program_id: &Pubkey,
    mint: &Pubkey,
) -> bool {
    let key = support_mint_pda(program_id, mint);
    let Some(snap) = view.get(&key) else {
        return false;
    };
    if snap.owner != *program_id || snap.data.len() < SUPPORT_MINT_ASSOCIATED_LEN {
        return false;
    }
    if snap.data.get(..8) != Some(&SUPPORT_MINT_ASSOCIATED_DISC) {
        return false;
    }
    read_pubkey(&snap.data, 9).ok() == Some(*mint)
}

/// Decodes a mint snapshot (SPL Token or Token-2022). Token-2022 mints must
/// carry only the Raydium allow-list, unless `registry_ok` records a matching
/// `SupportMintAssociated` account. Active transfer hooks stay rejected
/// because this adapter does not supply hook extra accounts.
pub(crate) fn decode_mint<'a>(
    snap: &'a arb_types::AccountSnapshot,
    expected_owner: &Pubkey,
) -> ArbResult<(&'a [u8], Mint)> {
    decode_mint_with_registry(snap, expected_owner, false)
}

pub(crate) fn decode_mint_for_pool<'a>(
    snap: &'a arb_types::AccountSnapshot,
    expected_owner: &Pubkey,
    program_id: &Pubkey,
    view: &SnapshotView,
) -> ArbResult<(&'a [u8], Mint)> {
    if support_mint_registered(view, program_id, &snap.pubkey) {
        decode_mint_with_registry(snap, expected_owner, true)
    } else {
        decode_mint(snap, expected_owner)
    }
}

fn decode_mint_with_registry<'a>(
    snap: &'a arb_types::AccountSnapshot,
    expected_owner: &Pubkey,
    registry_ok: bool,
) -> ArbResult<(&'a [u8], Mint)> {
    if snap.owner != *expected_owner {
        return Err(ArbError::Decode(DecodeError::Owner {
            expected: expected_owner.to_string(),
            actual: snap.owner.to_string(),
        }));
    }
    let unpacked = StateWithExtensions::<Mint>::unpack(&snap.data).map_err(|e| {
        ArbError::Decode(DecodeError::Malformed {
            field: "mint",
            reason: format!("{}: {e}", snap.pubkey),
        })
    })?;
    if *expected_owner == spl_token_2022::ID {
        let extension_types = unpacked.get_extension_types().map_err(|error| {
            ArbError::Decode(DecodeError::Malformed {
                field: "mint_extensions",
                reason: format!("{}: {error}", snap.pubkey),
            })
        })?;
        if extension_types.contains(&ExtensionType::TransferHook) {
            let hook = unpacked.get_extension::<TransferHook>().map_err(|error| {
                ArbError::Decode(DecodeError::Malformed {
                    field: "mint_transfer_hook",
                    reason: format!("{}: {error}", snap.pubkey),
                })
            })?;
            if !transfer_hook_is_fully_revoked(hook) {
                return Err(ArbError::Protocol(format!(
                    "mint {} has an active transfer-hook extension; hook extra accounts are not supported",
                    snap.pubkey
                )));
            }
        }
        // State-carrying extensions are admitted only in their live state,
        // in every registry mode: a paused mint rejects all transfers, and
        // a non-initialized default account state would strand the swap
        // composer's freshly created ATAs.
        if extension_types.contains(&ExtensionType::Pausable) {
            let config = unpacked
                .get_extension::<spl_token_2022::extension::pausable::PausableConfig>()
                .map_err(|error| {
                    ArbError::Decode(DecodeError::Malformed {
                        field: "mint_pausable_config",
                        reason: format!("{}: {error}", snap.pubkey),
                    })
                })?;
            if config.paused.0 != 0 {
                return Err(ArbError::Protocol(format!(
                    "mint {} is paused (Pausable extension); transfers would fail",
                    snap.pubkey
                )));
            }
        }
        if extension_types.contains(&ExtensionType::DefaultAccountState) {
            let state = unpacked
                .get_extension::<spl_token_2022::extension::default_account_state::DefaultAccountState>()
                .map_err(|error| {
                    ArbError::Decode(DecodeError::Malformed {
                        field: "mint_default_account_state",
                        reason: format!("{}: {error}", snap.pubkey),
                    })
                })?;
            if state.state != AccountState::Initialized as u8 {
                return Err(ArbError::Protocol(format!(
                    "mint {} creates non-initialized Token-2022 accounts; the swap composer cannot thaw the user's token account",
                    snap.pubkey
                )));
            }
        }
        if extension_types.contains(&ExtensionType::ConfidentialTransferMint)
            || extension_types.contains(&ExtensionType::ConfidentialTransferFeeConfig)
        {
            return Err(ArbError::Protocol(format!(
                "mint {} has ConfidentialTransfer extension; rejected by default",
                snap.pubkey
            )));
        }
        if extension_types.contains(&ExtensionType::PermanentDelegate) {
            let delegate_ext = unpacked
                .get_extension::<spl_token_2022::extension::permanent_delegate::PermanentDelegate>()
                .map_err(|error| {
                    ArbError::Decode(DecodeError::Malformed {
                        field: "mint_permanent_delegate",
                        reason: format!("{}: {error}", snap.pubkey),
                    })
                })?;
            let delegate: Option<Pubkey> = delegate_ext.delegate.into();
            if !registry_ok || delegate.is_some() {
                return Err(ArbError::Protocol(format!(
                    "mint {} has PermanentDelegate extension; rejected by default",
                    snap.pubkey
                )));
            }
        }
        if !registry_ok {
            if let Some(blocked) = extension_types
                .iter()
                .copied()
                .find(|extension| !raydium_mint_extension_allowed(*extension))
            {
                return Err(ArbError::Protocol(format!(
                    "mint {} has unsupported Token-2022 extension {blocked:?}; Raydium allow-list is TransferFeeConfig, MetadataPointer, TokenMetadata, InterestBearingConfig, ScaledUiAmount, CpiGuard, plus Pausable/DefaultAccountState in their live (unpaused/initialized) states",
                    snap.pubkey
                )));
            }
        }
    }
    Ok((&snap.data, unpacked.base))
}

/// Decodes a token-account snapshot and returns its mint, token authority,
/// balance and initialization state. SPL Token and Token-2022 share this base
/// layout; ownership and PDA constraints are validated by each DEX adapter.
pub(crate) fn token_account_details(
    snap: &arb_types::AccountSnapshot,
) -> ArbResult<(Pubkey, Pubkey, u64, AccountState)> {
    let base = if snap.data.len() == TokenAccountState::LEN {
        TokenAccountState::unpack(&snap.data).map_err(|e| {
            ArbError::Decode(DecodeError::Malformed {
                field: "token_account",
                reason: format!("{}: {e}", snap.pubkey),
            })
        })?
    } else {
        StateWithExtensions::<TokenAccountState>::unpack(&snap.data)
            .map_err(|e| {
                ArbError::Decode(DecodeError::Malformed {
                    field: "token_account",
                    reason: format!("{}: {e}", snap.pubkey),
                })
            })?
            .base
    };
    Ok((base.mint, base.owner, base.amount, base.state))
}

/// Active Token-2022 transfer-fee schedule for an epoch:
/// (schedule activation epoch, basis points, maximum raw fee).
/// Exposes the parameters for the full ceil-rounded/capped fee function.
pub(crate) fn transfer_fee_schedule(
    mint_data: &[u8],
    epoch: u64,
) -> ArbResult<Option<(u64, u16, u64)>> {
    let unpacked = StateWithExtensions::<Mint>::unpack(mint_data).map_err(|e| {
        ArbError::Decode(DecodeError::Malformed {
            field: "mint",
            reason: format!("transfer-fee schedule read: {e}"),
        })
    })?;
    let extension_types = unpacked.get_extension_types().map_err(|e| {
        ArbError::Decode(DecodeError::Malformed {
            field: "mint_extensions",
            reason: format!("transfer-fee schedule TLV: {e}"),
        })
    })?;
    if !extension_types.contains(&ExtensionType::TransferFeeConfig) {
        return Ok(None);
    }
    let config = unpacked
        .get_extension::<spl_token_2022::extension::transfer_fee::TransferFeeConfig>()
        .map_err(|e| {
            ArbError::Decode(DecodeError::Malformed {
                field: "transfer_fee_config",
                reason: format!("active schedule decode: {e}"),
            })
        })?;
    let fee = config.get_epoch_fee(epoch);
    Ok(Some((
        u64::from(fee.epoch),
        u16::from(fee.transfer_fee_basis_points),
        u64::from(fee.maximum_fee),
    )))
}
/// Transfer fee the mint charges on a transfer of `amount` at `epoch`,
/// ceiling-rounded, exactly as the on-chain `get_transfer_fee` helper of both
/// Raydium programs. Zero only when `TransferFeeConfig` is absent. Unpack,
/// TLV, or present-but-undecodable extension state rejects instead of
/// substituting a zero fee.
pub(crate) fn transfer_fee(mint_data: &[u8], epoch: u64, amount: u64) -> ArbResult<u64> {
    let unpacked = StateWithExtensions::<Mint>::unpack(mint_data).map_err(|e| {
        ArbError::Decode(DecodeError::Malformed {
            field: "mint",
            reason: format!("transfer-fee read: {e}"),
        })
    })?;
    let extension_types = unpacked.get_extension_types().map_err(|e| {
        ArbError::Decode(DecodeError::Malformed {
            field: "mint_extensions",
            reason: format!("transfer-fee TLV: {e}"),
        })
    })?;
    if !extension_types.contains(&ExtensionType::TransferFeeConfig) {
        return Ok(0);
    }
    let config = unpacked
        .get_extension::<spl_token_2022::extension::transfer_fee::TransferFeeConfig>()
        .map_err(|e| {
            ArbError::Decode(DecodeError::Malformed {
                field: "transfer_fee_config",
                reason: format!("active schedule decode: {e}"),
            })
        })?;
    // `calculate_fee` returns `None` only when the fee computation itself
    // overflows (amount * bps exceeds u64). Reject explicitly with a typed
    // math error instead of substituting u64::MAX and relying on a
    // downstream saturating subtraction to fail closed implicitly.
    config
        .get_epoch_fee(epoch)
        .calculate_fee(amount)
        .ok_or(ArbError::Math(MathError::MulOverflow))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readers_reject_short_data() {
        let data = [0u8; 4];
        assert!(read_u64(&data, 0).is_err());
        assert!(read_u128(&data, 0).is_err());
        assert!(read_pubkey(&data, 0).is_err());
    }

    #[test]
    fn program_ids_match_deployed_idl_addresses() {
        assert_eq!(
            CPMM_PROGRAM_ID.to_string(),
            "CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C"
        );
        assert_eq!(
            CLMM_PROGRAM_ID.to_string(),
            "CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK"
        );
    }
}

#[cfg(test)]
mod transfer_hook_revocation_tests {
    use super::{transfer_fee, transfer_hook_is_fully_revoked, ExtensionType, Mint, TransferHook};
    use solana_pubkey::Pubkey;

    #[test]
    fn only_fully_revoked_transfer_hooks_are_inert() {
        assert!(transfer_hook_is_fully_revoked(&TransferHook::default()));

        let active_program = TransferHook {
            program_id: Some(Pubkey::new_from_array([7; 32]))
                .try_into()
                .expect("valid nonzero hook program"),
            ..TransferHook::default()
        };
        assert!(!transfer_hook_is_fully_revoked(&active_program));

        let active_authority = TransferHook {
            authority: Some(Pubkey::new_from_array([9; 32]))
                .try_into()
                .expect("valid nonzero hook authority"),
            ..TransferHook::default()
        };
        assert!(!transfer_hook_is_fully_revoked(&active_authority));
    }

    #[test]
    fn decode_mint_rejects_unsafe_extensions_and_accepts_live_pausable() {
        // NonTransferable, ConfidentialTransferMint, and PermanentDelegate are
        // rejected by default (aligned with static_gate). Pausable(unpaused)
        // is passive for raw-amount quoting and is accepted (paused is
        // covered by its own rejection path in decode).
        use crate::decode_mint;
        use arb_types::{AccountSnapshot, ProviderId, Slot, UnixTimestampNs, WriteVersion};
        use spl_token_2022::extension::{
            confidential_transfer::ConfidentialTransferMint, non_transferable::NonTransferable,
            pausable::PausableConfig, permanent_delegate::PermanentDelegate,
            BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut,
        };
        use spl_token_2022::state::Mint;
        use std::sync::Arc;

        let mint = Pubkey::new_unique();
        for ext in [
            ExtensionType::NonTransferable,
            ExtensionType::ConfidentialTransferMint,
            ExtensionType::PermanentDelegate,
            ExtensionType::Pausable,
        ] {
            let len = ExtensionType::try_calculate_account_len::<Mint>(&[ext]).expect("len");
            let mut data = vec![0u8; len];
            {
                let mut state = StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut data)
                    .expect("uninit");
                state.base.is_initialized = true;
                state.base.decimals = 6;
                state.pack_base();
                state.init_account_type().expect("type");
                match ext {
                    ExtensionType::NonTransferable => {
                        state.init_extension::<NonTransferable>(true).expect("ext");
                    }
                    ExtensionType::ConfidentialTransferMint => {
                        state
                            .init_extension::<ConfidentialTransferMint>(true)
                            .expect("ext");
                    }
                    ExtensionType::PermanentDelegate => {
                        let pd = state
                            .init_extension::<PermanentDelegate>(true)
                            .expect("ext");
                        pd.delegate = Some(Pubkey::new_unique()).try_into().expect("delegate");
                    }
                    ExtensionType::Pausable => {
                        state.init_extension::<PausableConfig>(true).expect("ext");
                    }
                    _ => unreachable!(),
                }
            }
            let snap = AccountSnapshot {
                pubkey: mint,
                owner: spl_token_2022::ID,
                data: Arc::from(data),
                slot: Slot(1),
                write_version: WriteVersion(1),
                provider: ProviderId::new("test"),
                received_at_ns: UnixTimestampNs(0),
            };
            if matches!(
                ext,
                ExtensionType::NonTransferable
                    | ExtensionType::ConfidentialTransferMint
                    | ExtensionType::PermanentDelegate
            ) {
                assert!(
                    decode_mint(&snap, &spl_token_2022::ID).is_err(),
                    "expected {ext:?} to be rejected"
                );
            } else {
                assert!(
                    decode_mint(&snap, &spl_token_2022::ID).is_ok(),
                    "expected passive {ext:?} (live state) to be accepted"
                );
            }
        }
    }

    fn spl_mint_bytes() -> Vec<u8> {
        let mut data = vec![0u8; 82];
        data[44] = 6;
        data[45] = 1;
        data
    }

    fn token_2022_mint_with_transfer_fee(bps: u16) -> Vec<u8> {
        use spl_token_2022::extension::transfer_fee::{TransferFee, TransferFeeConfig};
        use spl_token_2022::extension::{BaseStateWithExtensionsMut, StateWithExtensionsMut};

        let len =
            ExtensionType::try_calculate_account_len::<Mint>(&[ExtensionType::TransferFeeConfig])
                .expect("mint len");
        let mut data = vec![0u8; len];
        {
            let mut state =
                StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut data).expect("uninit");
            state.base.is_initialized = true;
            state.base.decimals = 6;
            state.pack_base();
            state.init_account_type().expect("type");
            let config = state
                .init_extension::<TransferFeeConfig>(true)
                .expect("transfer fee");
            let fee = TransferFee {
                epoch: 0u64.into(),
                maximum_fee: u64::MAX.into(),
                transfer_fee_basis_points: bps.into(),
            };
            config.older_transfer_fee = fee;
            config.newer_transfer_fee = fee;
        }
        data
    }

    fn token_2022_mint_with_truncated_transfer_fee() -> Vec<u8> {
        let mut data = spl_mint_bytes();
        data.resize(165, 0);
        data.push(1); // AccountType::Mint
        let ext_type = u16::from(ExtensionType::TransferFeeConfig);
        data.extend_from_slice(&ext_type.to_le_bytes());
        data.extend_from_slice(&4u16.to_le_bytes());
        data.extend_from_slice(&[0u8; 4]);
        data
    }

    #[test]
    fn transfer_fee_is_zero_only_when_transfer_fee_config_is_absent() {
        assert_eq!(transfer_fee(&spl_mint_bytes(), 0, 10_000).unwrap(), 0);

        let with_fee = token_2022_mint_with_transfer_fee(100);
        assert_eq!(transfer_fee(&with_fee, 0, 10_000).unwrap(), 100);
    }

    #[test]
    fn transfer_fee_rejects_present_but_undecodable_transfer_fee_config() {
        let truncated = token_2022_mint_with_truncated_transfer_fee();
        let err = transfer_fee(&truncated, 0, 10_000).expect_err("corrupt fee config must reject");
        let msg = err.to_string().to_lowercase();
        assert!(
            msg.contains("transfer") || msg.contains("tlv") || msg.contains("mint"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn decode_mint_accepts_initialized_default_account_state_with_and_without_registry() {
        // DefaultAccountState=Initialized is live-state-safe (new ATAs are
        // created initialized), so it is accepted even without the
        // SupportMintAssociated registry; the registry path stays ok.
        use crate::decode_mint;
        use arb_types::{AccountSnapshot, ProviderId, Slot, UnixTimestampNs, WriteVersion};
        use spl_token_2022::extension::{
            default_account_state::DefaultAccountState, BaseStateWithExtensionsMut, ExtensionType,
            StateWithExtensionsMut,
        };
        use spl_token_2022::state::{AccountState, Mint};
        use std::sync::Arc;

        let mint = Pubkey::new_unique();
        let len =
            ExtensionType::try_calculate_account_len::<Mint>(&[ExtensionType::DefaultAccountState])
                .expect("len");
        let mut data = vec![0u8; len];
        {
            let mut state =
                StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut data).expect("uninit");
            state.base.is_initialized = true;
            state.base.decimals = 6;
            state.pack_base();
            state.init_account_type().expect("type");
            state
                .init_extension::<DefaultAccountState>(true)
                .expect("ext")
                .state = AccountState::Initialized.into();
        }
        let snap = AccountSnapshot {
            pubkey: mint,
            owner: spl_token_2022::ID,
            data: Arc::from(data),
            slot: Slot(1),
            write_version: WriteVersion(1),
            provider: ProviderId::new("test"),
            received_at_ns: UnixTimestampNs(0),
        };
        assert!(decode_mint(&snap, &spl_token_2022::ID).is_ok());

        let registry_key = crate::support_mint_pda(&crate::CPMM_PROGRAM_ID, &mint);
        let mut registry = vec![0u8; crate::SUPPORT_MINT_ASSOCIATED_LEN];
        registry[..8].copy_from_slice(&crate::SUPPORT_MINT_ASSOCIATED_DISC);
        registry[9..41].copy_from_slice(mint.as_ref());
        let view = arb_types::SnapshotView::new(
            arb_types::ClockContext {
                slot: Slot(1),
                epoch: 0,
                unix_timestamp: 0,
            },
            [(
                registry_key,
                AccountSnapshot {
                    pubkey: registry_key,
                    owner: crate::CPMM_PROGRAM_ID,
                    data: Arc::from(registry),
                    slot: Slot(1),
                    write_version: WriteVersion(1),
                    provider: ProviderId::new("test"),
                    received_at_ns: UnixTimestampNs(0),
                },
            )]
            .into_iter()
            .collect(),
        );
        assert!(crate::decode_mint_for_pool(
            &snap,
            &spl_token_2022::ID,
            &crate::CPMM_PROGRAM_ID,
            &view
        )
        .is_ok());
    }

    #[test]
    fn decode_mint_accepts_scaled_ui_amount_allowed_by_raydium() {
        use crate::decode_mint;
        use arb_types::{AccountSnapshot, ProviderId, Slot, UnixTimestampNs, WriteVersion};
        use spl_token_2022::extension::{
            scaled_ui_amount::ScaledUiAmountConfig, BaseStateWithExtensionsMut, ExtensionType,
            StateWithExtensionsMut,
        };
        use spl_token_2022::state::Mint;
        use std::sync::Arc;

        let mint = Pubkey::new_unique();
        let len =
            ExtensionType::try_calculate_account_len::<Mint>(&[ExtensionType::ScaledUiAmount])
                .expect("len");
        let mut data = vec![0u8; len];
        {
            let mut state =
                StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut data).expect("uninit");
            state.base.is_initialized = true;
            state.base.decimals = 6;
            state.pack_base();
            state.init_account_type().expect("type");
            state
                .init_extension::<ScaledUiAmountConfig>(true)
                .expect("ext");
        }
        let snap = AccountSnapshot {
            pubkey: mint,
            owner: spl_token_2022::ID,
            data: Arc::from(data),
            slot: Slot(1),
            write_version: WriteVersion(1),
            provider: ProviderId::new("test"),
            received_at_ns: UnixTimestampNs(0),
        };
        assert!(decode_mint(&snap, &spl_token_2022::ID).is_ok());
    }

    #[test]
    fn transfer_fee_is_zero_only_when_the_extension_is_absent() {
        use crate::transfer_fee;
        use solana_program_pack::Pack;
        use spl_token_2022::state::Mint;

        let mut data = vec![0u8; Mint::LEN];
        let mint = Mint {
            is_initialized: true,
            decimals: 6,
            ..Mint::default()
        };
        Mint::pack(mint, &mut data).expect("pack mint");
        assert_eq!(transfer_fee(&data, 0, 1_000).expect("classic mint"), 0);
        assert!(transfer_fee(&[1, 2, 3], 0, 1_000).is_err());

        // Present-but-undecodable TransferFeeConfig TLV must fail closed, not return Ok(0).
        let mut truncated = data.clone();
        truncated.resize(165, 0);
        truncated.push(1); // AccountType::Mint
        let ext_type = u16::from(spl_token_2022::extension::ExtensionType::TransferFeeConfig);
        truncated.extend_from_slice(&ext_type.to_le_bytes());
        truncated.extend_from_slice(&4u16.to_le_bytes());
        truncated.extend_from_slice(&[0u8; 4]);
        assert!(transfer_fee(&truncated, 0, 1_000).is_err());
    }

    #[test]
    fn require_discriminator_checks_prefix_without_alloc_on_match() {
        use crate::require_discriminator;
        let expected = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let mut data = expected.to_vec();
        data.extend_from_slice(&[9, 10]);
        assert!(require_discriminator(&data, expected).is_ok());
        assert!(require_discriminator(&data[..7], expected).is_err());
        let mut wrong = data;
        wrong[0] = 99;
        assert!(require_discriminator(&wrong, expected).is_err());
    }
}
