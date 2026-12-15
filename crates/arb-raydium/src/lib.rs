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
use solana_pubkey::Pubkey;
use spl_token_2022::extension::transfer_hook::TransferHook;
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

fn transfer_hook_is_fully_revoked(hook: &TransferHook) -> bool {
    Option::<Pubkey>::from(hook.authority).is_none()
        && Option::<Pubkey>::from(hook.program_id).is_none()
}

/// Decodes a mint snapshot (SPL Token or Token-2022), rejecting active transfer
/// hooks. Returns the borrowed mint bytes plus the decoded base `Mint`.
pub(crate) fn decode_mint<'a>(
    snap: &'a arb_types::AccountSnapshot,
    expected_owner: &Pubkey,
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
    }
    Ok((&snap.data, unpacked.base))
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
    // `calculate_fee` returns `None` only when the fee computation itself
    // overflows (amount * bps exceeds u64). Reject explicitly with a typed
    // math error instead of substituting u64::MAX and relying on a
    // downstream saturating subtraction to fail closed implicitly.
    config
        .get_epoch_fee(epoch)
        .calculate_fee(amount)
        .ok_or(ArbError::Math(MathError::MulOverflow))
}

/// Smallest pool-sent amount whose post-transfer-fee receipt is at least `min_net`.
///
/// Raydium compares `minAmountOut` with the gross amount the pool sends, not
/// with what the wallet receives. Callers pass the net receipt floor from
/// `ProtocolQuote::amount_out`. A zero transfer fee returns `min_net`
/// unchanged. The inverse is `spl-token-2022`'s `calculate_pre_fee_amount`,
/// which picks the smaller gross when rounding makes two inputs share a net.
pub(crate) fn min_gross_out_covering_net(
    mint_data: &[u8],
    epoch: u64,
    min_net: u64,
) -> ArbResult<u64> {
    let unpacked = StateWithExtensions::<Mint>::unpack(mint_data).map_err(|e| {
        ArbError::Decode(DecodeError::Malformed {
            field: "mint",
            reason: format!("transfer-fee inverse: {e}"),
        })
    })?;
    let config = match unpacked
        .get_extension::<spl_token_2022::extension::transfer_fee::TransferFeeConfig>()
    {
        Ok(config) => config,
        Err(_) => return Ok(min_net),
    };
    let epoch_fee = config.get_epoch_fee(epoch);
    let gross = epoch_fee.calculate_pre_fee_amount(min_net).ok_or_else(|| {
        ArbError::Protocol("output transfer fee cannot leave the requested net receipt".into())
    })?;
    let receipt = epoch_fee.calculate_post_fee_amount(gross).ok_or_else(|| {
        ArbError::Protocol("output transfer fee gross does not fit after the fee".into())
    })?;
    if receipt < min_net {
        return Err(ArbError::Protocol(
            "output transfer fee gross does not cover the net receipt floor".into(),
        ));
    }
    if gross > 0 {
        if let Some(previous) = epoch_fee.calculate_post_fee_amount(gross - 1) {
            if previous >= min_net {
                return Err(ArbError::Protocol(
                    "output transfer fee inverse is not the smallest covering gross".into(),
                ));
            }
        }
    }
    Ok(gross)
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

    fn transfer_fee_mint(bps: u16, maximum_fee: u64) -> Vec<u8> {
        let mut data = vec![0u8; 82];
        data[44] = 6;
        data[45] = 1;
        data.resize(165, 0);
        data.push(1);
        let ext_type = u16::from(spl_token_2022::extension::ExtensionType::TransferFeeConfig);
        data.extend_from_slice(&ext_type.to_le_bytes());
        data.extend_from_slice(&108u16.to_le_bytes());
        let mut cfg = vec![0u8; 90];
        cfg.extend_from_slice(&0u64.to_le_bytes());
        cfg.extend_from_slice(&maximum_fee.to_le_bytes());
        cfg.extend_from_slice(&bps.to_le_bytes());
        data.extend_from_slice(&cfg);
        data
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

    #[test]
    fn min_gross_equals_net_when_the_output_mint_has_no_transfer_fee() {
        let mint = {
            let mut data = vec![0u8; 82];
            data[44] = 9;
            data[45] = 1;
            data
        };
        assert_eq!(min_gross_out_covering_net(&mint, 0, 9_900).unwrap(), 9_900);
    }

    #[test]
    fn min_gross_is_the_smallest_amount_whose_receipt_covers_the_net_floor() {
        let mint = transfer_fee_mint(100, u64::MAX);
        let gross = min_gross_out_covering_net(&mint, 0, 9_900).unwrap();
        let fee_now = transfer_fee(&mint, 0, gross).unwrap();
        let fee_prev = transfer_fee(&mint, 0, gross - 1).unwrap();
        assert_eq!(gross, 10_000);
        assert_eq!(gross - fee_now, 9_900);
        assert!((gross - 1) - fee_prev < 9_900);
    }

    #[test]
    fn min_gross_respects_the_transfer_fee_cap() {
        let mint = transfer_fee_mint(100, 1);
        assert_eq!(min_gross_out_covering_net(&mint, 0, 100).unwrap(), 101);
    }

    #[test]
    fn min_gross_rejects_a_fee_that_can_never_leave_the_requested_receipt() {
        let mint = transfer_fee_mint(10_000, u64::MAX);
        assert!(min_gross_out_covering_net(&mint, 0, 1).is_err());
    }
}

#[cfg(test)]
mod transfer_hook_revocation_tests {
    use super::{transfer_hook_is_fully_revoked, TransferHook};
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
}
