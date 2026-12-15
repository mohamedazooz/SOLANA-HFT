//! Raydium adapters: CPMM (`raydium-cp-swap`) and CLMM (AMM v3, `raydium-clmm`).
//!
//! Design invariants (docs/06, AGENTS.md — identical to `arb-meteora-dlmm`):
//! - Pure adapters: they read only from the supplied [`SnapshotView`] and never
//!   open an RPC/WebSocket connection.
//! - State layouts are decoded by explicit offset readers from
//!   `repr(C, packed)` Anchor `zero_copy` accounts. The layouts were verified
//!   field-by-field against the deployed IDLs
//!   (github.com/raydium-io/raydium-idl, cp-swap v0.2.0, clmm v0.1.0) and
//!   against the program sources at raydium-io/raydium-cp-swap @ `3d691227`
//!   and raydium-io/raydium-clmm @ `6d7a0f82`. The curve, fee, tick, and
//!   bitmap math is a byte-exact port of those sources (rounding directions
//!   included). No floats anywhere; every intermediate is checked.
//! - Missing, stale, or unsupported state is rejected explicitly as typed
//!   [`AdapterRejection`]s: limit-order ticks, pools whose tick walk needs an
//!   absent bitmap extension, disabled pools, and transfer hooks. Dynamic-fee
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

use arb_errors::{ArbError, ArbResult, DecodeError};
use solana_pubkey::Pubkey;
use solana_sdk::account::Account;
use spl_token_2022::extension::{BaseStateWithExtensions, ExtensionType, StateWithExtensions};
use spl_token_2022::state::{Account as TokenAccountState, Mint};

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
    let actual: Vec<u8> = data.iter().take(8).copied().collect();
    if actual.len() < 8 || actual[..8] != expected {
        return Err(ArbError::Decode(DecodeError::Discriminator {
            expected,
            actual,
        }));
    }
    Ok(())
}

/// Decodes a mint snapshot (SPL Token or Token-2022), rejecting transfer
/// hooks. Returns the decoded mint plus the account shape `solana_sdk`
/// quote helpers consume.
pub(crate) fn decode_mint(
    snap: &arb_types::AccountSnapshot,
    expected_owner: &Pubkey,
) -> ArbResult<Account> {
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
    let extension_types = unpacked.get_extension_types().unwrap_or_default();
    if extension_types.contains(&ExtensionType::TransferHook) {
        return Err(ArbError::Protocol(format!(
            "mint {} has a transfer-hook extension; hooks are not supported",
            snap.pubkey
        )));
    }
    Ok(Account {
        lamports: 0,
        data: snap.data.to_vec(),
        owner: *expected_owner,
        executable: false,
        rent_epoch: 0,
    })
}

/// Decodes a token-account snapshot of either token program and returns its
/// `amount`. The base state layout is identical across both programs.
pub(crate) fn token_account_amount(snap: &arb_types::AccountSnapshot) -> ArbResult<(Pubkey, u64)> {
    let unpacked = StateWithExtensions::<TokenAccountState>::unpack(&snap.data).map_err(|e| {
        ArbError::Decode(DecodeError::Malformed {
            field: "token_account",
            reason: format!("{}: {e}", snap.pubkey),
        })
    })?;
    Ok((unpacked.base.mint, unpacked.base.amount))
}

/// Transfer fee the mint charges on a transfer of `amount` at `epoch`,
/// ceiling-rounded, exactly as the on-chain `get_transfer_fee` helper of both
/// Raydium programs. Zero for mints without the `TransferFeeConfig` extension.
pub(crate) fn transfer_fee(mint_data: &[u8], epoch: u64, amount: u64) -> ArbResult<u64> {
    let unpacked = StateWithExtensions::<Mint>::unpack(mint_data).map_err(|e| {
        ArbError::Decode(DecodeError::Malformed {
            field: "mint",
            reason: format!("transfer-fee read: {e}"),
        })
    })?;
    let config = match unpacked
        .get_extension::<spl_token_2022::extension::transfer_fee::TransferFeeConfig>()
    {
        Ok(c) => c,
        Err(_) => return Ok(0),
    };
    Ok(config
        .get_epoch_fee(epoch)
        .calculate_fee(amount)
        .unwrap_or(u64::MAX))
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
