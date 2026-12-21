//! Orca Whirlpool adapter.
//!
//! Quote math is delegated to `orca_whirlpools_core` 2.1.1, which has no
//! Solana SDK dependency and therefore stays compatible with this workspace's
//! Solana 2.1 line. Account layout, tick-array PDAs, and `swap_v2` accounts
//! follow the official Whirlpool program and docs.orca.so. Active-epoch
//! Token-2022 transfer-fee schedules are passed to the Orca core quote engine
//! and reconciled against a gross-output parity quote. Dynamic tick arrays,
//! adaptive-fee oracles absent from the snapshot, and active transfer hooks
//! without their ordered extra-account resolution are rejected.

use arb_errors::{ArbError, ArbResult, DecodeError};
use arb_protocol_interface::{
    DexAdapter, DiscoveredKeys, MintIdentity, PoolMechanism, ProtocolQuote,
};
use arb_types::{now_unix_ns, AccountSnapshot, QuoteProvenance, SnapshotView, SwapForY, TokenPair};
use orca_whirlpools_core::{
    get_tick_array_start_tick_index, is_initialized_with_adaptive_fee, swap_quote_by_input_token,
    try_apply_transfer_fee, TickArrayFacade, TickArrays, TickFacade,
    TransferFee as OrcaTransferFee, WhirlpoolFacade, WhirlpoolRewardInfoFacade, MAX_SQRT_PRICE,
    MIN_SQRT_PRICE,
};
use solana_instruction::{AccountMeta, Instruction};
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use spl_token_2022::extension::{
    transfer_fee::TransferFeeConfig, transfer_hook::TransferHook, BaseStateWithExtensions,
    ExtensionType, StateWithExtensions,
};

/// Deployed Whirlpool program.
pub const WHIRLPOOL_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc");

const WHIRLPOOL_DISC: [u8; 8] = [63, 149, 209, 12, 225, 128, 99, 9];
const FIXED_TICK_ARRAY_DISC: [u8; 8] = [0x45, 0x61, 0xbd, 0xbe, 0x6e, 0x07, 0x42, 0xbb];
const WHIRLPOOL_LEN: usize = 653;
const TICK_ARRAY_LEN: usize = 9988;
const TICK_LEN: usize = 113;
const TICK_ARRAY_SIZE: i32 = 88;
const SWAP_V2_IX: [u8; 8] = [43, 4, 237, 11, 26, 201, 30, 98];
const MEMO_PROGRAM: Pubkey = Pubkey::from_str_const("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");
/// Whirlpool adapter pinned to `orca_whirlpools_core` 2.1.1.
#[derive(Debug, Clone, Copy)]
pub struct OrcaWhirlpoolAdapter {
    program_id: Pubkey,
    max_slot_skew: u64,
}

impl OrcaWhirlpoolAdapter {
    pub fn new(max_slot_skew: u64) -> Self {
        Self {
            program_id: WHIRLPOOL_PROGRAM_ID,
            max_slot_skew,
        }
    }

    pub fn incomplete() -> Self {
        Self::new(0)
    }
}

#[derive(Debug, Clone)]
struct WhirlpoolState {
    facade: WhirlpoolFacade,
    token_mint_a: Pubkey,
    token_mint_b: Pubkey,
    token_vault_a: Pubkey,
    token_vault_b: Pubkey,
}

fn read_u16(data: &[u8], offset: usize) -> ArbResult<u16> {
    let bytes = data
        .get(offset..offset + 2)
        .ok_or_else(|| too_short(offset + 2, data.len()))?;
    Ok(u16::from_le_bytes(
        bytes
            .try_into()
            .map_err(|_| too_short(offset + 2, data.len()))?,
    ))
}

fn read_u128(data: &[u8], offset: usize) -> ArbResult<u128> {
    let bytes = data
        .get(offset..offset + 16)
        .ok_or_else(|| too_short(offset + 16, data.len()))?;
    Ok(u128::from_le_bytes(
        bytes
            .try_into()
            .map_err(|_| too_short(offset + 16, data.len()))?,
    ))
}

fn read_i32(data: &[u8], offset: usize) -> ArbResult<i32> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| too_short(offset + 4, data.len()))?;
    Ok(i32::from_le_bytes(
        bytes
            .try_into()
            .map_err(|_| too_short(offset + 4, data.len()))?,
    ))
}

fn read_i128(data: &[u8], offset: usize) -> ArbResult<i128> {
    let bytes = data
        .get(offset..offset + 16)
        .ok_or_else(|| too_short(offset + 16, data.len()))?;
    Ok(i128::from_le_bytes(
        bytes
            .try_into()
            .map_err(|_| too_short(offset + 16, data.len()))?,
    ))
}

fn read_u64(data: &[u8], offset: usize) -> ArbResult<u64> {
    let bytes = data
        .get(offset..offset + 8)
        .ok_or_else(|| too_short(offset + 8, data.len()))?;
    Ok(u64::from_le_bytes(
        bytes
            .try_into()
            .map_err(|_| too_short(offset + 8, data.len()))?,
    ))
}

fn read_pubkey(data: &[u8], offset: usize) -> ArbResult<Pubkey> {
    let bytes = data
        .get(offset..offset + 32)
        .ok_or_else(|| too_short(offset + 32, data.len()))?;
    let mut key = [0u8; 32];
    key.copy_from_slice(bytes);
    Ok(Pubkey::new_from_array(key))
}

fn too_short(need: usize, got: usize) -> ArbError {
    ArbError::Decode(DecodeError::TooShort { need, got })
}

fn decode_whirlpool(snap: &AccountSnapshot, program_id: &Pubkey) -> ArbResult<WhirlpoolState> {
    if snap.owner != *program_id {
        return Err(ArbError::Decode(DecodeError::Owner {
            expected: program_id.to_string(),
            actual: snap.owner.to_string(),
        }));
    }
    if snap.data.len() < WHIRLPOOL_LEN {
        return Err(too_short(WHIRLPOOL_LEN, snap.data.len()));
    }
    if snap.data.get(..8) != Some(&WHIRLPOOL_DISC) {
        return Err(ArbError::Decode(DecodeError::Discriminator {
            expected: WHIRLPOOL_DISC,
            actual: snap.data.iter().take(8).copied().collect(),
        }));
    }
    let mut reward_infos = [WhirlpoolRewardInfoFacade::default(); 3];
    for (index, reward) in reward_infos.iter_mut().enumerate() {
        let base = 269 + index * 128;
        reward.emissions_per_second_x64 = read_u128(&snap.data, base + 96)?;
        reward.growth_global_x64 = read_u128(&snap.data, base + 112)?;
    }
    Ok(WhirlpoolState {
        facade: WhirlpoolFacade {
            fee_tier_index_seed: [snap.data[43], snap.data[44]],
            tick_spacing: read_u16(&snap.data, 41)?,
            fee_rate: read_u16(&snap.data, 45)?,
            protocol_fee_rate: read_u16(&snap.data, 47)?,
            liquidity: read_u128(&snap.data, 49)?,
            sqrt_price: read_u128(&snap.data, 65)?,
            tick_current_index: read_i32(&snap.data, 81)?,
            fee_growth_global_a: read_u128(&snap.data, 165)?,
            fee_growth_global_b: read_u128(&snap.data, 245)?,
            reward_last_updated_timestamp: read_u64(&snap.data, 261)?,
            reward_infos,
        },
        token_mint_a: read_pubkey(&snap.data, 101)?,
        token_mint_b: read_pubkey(&snap.data, 181)?,
        token_vault_a: read_pubkey(&snap.data, 133)?,
        token_vault_b: read_pubkey(&snap.data, 213)?,
    })
}

/// Decode the active Token-2022 transfer-fee schedule for the exact epoch
/// captured by the quote snapshot. Orca's core quote function applies this
/// schedule on both the input and output sides, including ceil rounding and
/// maximum-fee caps.
fn decode_mint_info(
    snapshot: &AccountSnapshot,
    pool: &Pubkey,
    epoch: u64,
) -> ArbResult<(MintIdentity, Option<OrcaTransferFee>)> {
    if snapshot.owner == spl_token::ID {
        let mint = spl_token::state::Mint::unpack(&snapshot.data).map_err(|error| {
            ArbError::Decode(DecodeError::Malformed {
                field: "whirlpool_mint",
                reason: format!("mint {}: {error}", snapshot.pubkey),
            })
        })?;
        if !mint.is_initialized {
            return Err(ArbError::Protocol(format!(
                "whirlpool {pool}: mint {} is not initialized",
                snapshot.pubkey
            )));
        }
        return Ok((
            MintIdentity {
                token_program: snapshot.owner,
                decimals: mint.decimals,
            },
            None,
        ));
    }

    if snapshot.owner != spl_token_2022::ID {
        return Err(ArbError::Protocol(format!(
            "whirlpool {pool}: mint {} uses unsupported token program {}",
            snapshot.pubkey, snapshot.owner
        )));
    }

    let unpacked = StateWithExtensions::<spl_token_2022::state::Mint>::unpack(&snapshot.data)
        .map_err(|error| {
            ArbError::Decode(DecodeError::Malformed {
                field: "whirlpool_token_2022_mint",
                reason: format!("mint {}: {error}", snapshot.pubkey),
            })
        })?;
    if !unpacked.base.is_initialized {
        return Err(ArbError::Protocol(format!(
            "whirlpool {pool}: Token-2022 mint {} is not initialized",
            snapshot.pubkey
        )));
    }

    let extension_types = unpacked.get_extension_types().map_err(|error| {
        ArbError::Decode(DecodeError::Malformed {
            field: "whirlpool_mint_extensions",
            reason: format!("mint {}: {error}", snapshot.pubkey),
        })
    })?;

    // The supported allow-list mirrors the project's other production DEX
    // adapters. Active hooks need ordered extra accounts in SwapV2 and are
    // deliberately rejected until that account-resolution path is present.
    for extension in extension_types.iter().copied() {
        let allowed = matches!(
            extension,
            ExtensionType::TransferFeeConfig
                | ExtensionType::MetadataPointer
                | ExtensionType::TokenMetadata
                | ExtensionType::InterestBearingConfig
                | ExtensionType::ScaledUiAmount
                | ExtensionType::TransferHook
        );
        if !allowed {
            return Err(ArbError::Protocol(format!(
                "whirlpool {pool}: mint {} has unsupported Token-2022 extension {extension:?}",
                snapshot.pubkey
            )));
        }
    }

    if extension_types.contains(&ExtensionType::TransferHook) {
        let hook = unpacked.get_extension::<TransferHook>().map_err(|error| {
            ArbError::Decode(DecodeError::Malformed {
                field: "whirlpool_transfer_hook",
                reason: format!("mint {}: {error}", snapshot.pubkey),
            })
        })?;
        let hook_is_revoked = Option::<Pubkey>::from(hook.authority).is_none()
            && Option::<Pubkey>::from(hook.program_id).is_none();
        if !hook_is_revoked {
            return Err(ArbError::Protocol(format!(
                "whirlpool {pool}: mint {} has an active Token-2022 transfer hook; SwapV2 hook extra accounts are not configured",
                snapshot.pubkey
            )));
        }
    }

    let transfer_fee = if extension_types.contains(&ExtensionType::TransferFeeConfig) {
        let config = unpacked
            .get_extension::<TransferFeeConfig>()
            .map_err(|error| {
                ArbError::Decode(DecodeError::Malformed {
                    field: "whirlpool_transfer_fee_config",
                    reason: format!("mint {}: {error}", snapshot.pubkey),
                })
            })?;
        let active_fee = config.get_epoch_fee(epoch);
        let fee_bps = u16::from(active_fee.transfer_fee_basis_points);
        let maximum_fee = u64::from(active_fee.maximum_fee);
        (fee_bps > 0 && maximum_fee > 0)
            .then(|| OrcaTransferFee::new_with_max(fee_bps, maximum_fee))
    } else {
        None
    };

    Ok((
        MintIdentity {
            token_program: snapshot.owner,
            decimals: unpacked.base.decimals,
        },
        transfer_fee,
    ))
}

/// Compute the transfer fees that the token program withholds from the
/// wallet's gross input and the gross pool output. The quote core uses the
/// same fee schedule to calculate the net output the wallet actually gets.
fn transfer_fee_amounts(
    gross_input: u64,
    gross_output: u64,
    net_output: u64,
    input_fee: Option<OrcaTransferFee>,
    output_fee: Option<OrcaTransferFee>,
) -> ArbResult<(u64, u64)> {
    let input_after_fee = try_apply_transfer_fee(gross_input, input_fee.unwrap_or_default())
        .map_err(|error| {
            ArbError::Protocol(format!(
                "whirlpool input transfer-fee calculation failed: {error:?}"
            ))
        })?;
    let input_transfer_fee = gross_input
        .checked_sub(input_after_fee)
        .ok_or_else(|| ArbError::Protocol("whirlpool input transfer fee underflow".into()))?;

    let output_after_fee = try_apply_transfer_fee(gross_output, output_fee.unwrap_or_default())
        .map_err(|error| {
            ArbError::Protocol(format!(
                "whirlpool output transfer-fee calculation failed: {error:?}"
            ))
        })?;
    if output_after_fee != net_output {
        return Err(ArbError::Protocol(format!(
            "whirlpool output transfer-fee parity mismatch: gross {gross_output}, expected net {net_output}, calculated net {output_after_fee}"
        )));
    }
    let output_transfer_fee = gross_output
        .checked_sub(net_output)
        .ok_or_else(|| ArbError::Protocol("whirlpool output transfer fee underflow".into()))?;

    Ok((input_transfer_fee, output_transfer_fee))
}

/// A quote may only be turned into an instruction when it is bound to the
/// exact pool/mints/vaults/tick arrays currently supplied to the builder.
/// This closes the stale-state gap between quote evaluation and swap_v2
/// composition.
fn validate_quote_snapshot(
    pool: &Pubkey,
    view: &SnapshotView,
    quote: &ProtocolQuote,
    expected_accounts: &[Pubkey],
    expected_tick_arrays: &[Pubkey],
) -> ArbResult<()> {
    if quote.consumed_input == 0 {
        return Err(ArbError::Protocol("quote consumed_input is zero".into()));
    }
    if quote.provenance.slot != view.clock.slot {
        return Err(ArbError::Protocol(format!(
            "whirlpool {pool}: quote slot {} differs from current snapshot slot {}; re-quote required",
            quote.provenance.slot.0, view.clock.slot.0
        )));
    }
    if quote.traversed_aux_accounts != expected_tick_arrays {
        return Err(ArbError::Protocol(format!(
            "whirlpool {pool}: quote tick-array set differs from the current instruction account set; re-quote required"
        )));
    }

    let mut expected = expected_accounts.to_vec();
    expected.sort_unstable();
    expected.dedup();

    let mut quoted = quote.required_accounts.clone();
    quoted.sort_unstable();
    if quoted != expected || !quoted.contains(pool) {
        return Err(ArbError::Protocol(format!(
            "whirlpool {pool}: quote required-account identity does not match this instruction; re-quote required"
        )));
    }

    let mut current_digests: Vec<(Pubkey, u64)> = expected
        .iter()
        .map(|key| {
            view.require(key)
                .map(|snapshot| (snapshot.pubkey, snapshot.data_digest()))
                .map_err(ArbError::from)
        })
        .collect::<ArbResult<Vec<_>>>()?;
    current_digests.sort_unstable();
    if current_digests != quote.provenance.account_digests {
        return Err(ArbError::Protocol(format!(
            "whirlpool {pool}: quote provenance drifted from current snapshot state; re-quote required"
        )));
    }
    Ok(())
}

fn decode_tick_array(
    snap: &AccountSnapshot,
    program_id: &Pubkey,
    whirlpool: &Pubkey,
) -> ArbResult<TickArrayFacade> {
    if snap.owner != *program_id {
        return Err(ArbError::Decode(DecodeError::Owner {
            expected: program_id.to_string(),
            actual: snap.owner.to_string(),
        }));
    }
    if snap.data.get(..8) != Some(&FIXED_TICK_ARRAY_DISC) {
        return Err(ArbError::Protocol(format!(
            "whirlpool tick array {} is not a fixed TickArray",
            snap.pubkey
        )));
    }
    if snap.data.len() < TICK_ARRAY_LEN {
        return Err(too_short(TICK_ARRAY_LEN, snap.data.len()));
    }
    let stored_pool = read_pubkey(&snap.data, 8 + 4 + TICK_LEN * 88)?;
    if stored_pool != *whirlpool {
        return Err(ArbError::Protocol(format!(
            "tick array {} belongs to {stored_pool}, not {whirlpool}",
            snap.pubkey
        )));
    }
    let mut ticks = [TickFacade::default(); 88];
    for (index, tick) in ticks.iter_mut().enumerate() {
        let base = 12 + index * TICK_LEN;
        tick.initialized = snap.data[base] != 0;
        tick.liquidity_net = read_i128(&snap.data, base + 1)?;
        tick.liquidity_gross = read_u128(&snap.data, base + 17)?;
        tick.fee_growth_outside_a = read_u128(&snap.data, base + 33)?;
        tick.fee_growth_outside_b = read_u128(&snap.data, base + 49)?;
        tick.reward_growths_outside = [
            read_u128(&snap.data, base + 65)?,
            read_u128(&snap.data, base + 81)?,
            read_u128(&snap.data, base + 97)?,
        ];
    }
    Ok(TickArrayFacade {
        start_tick_index: read_i32(&snap.data, 8)?,
        ticks,
    })
}

fn tick_array_pda(program_id: &Pubkey, whirlpool: &Pubkey, start_tick_index: i32) -> Pubkey {
    Pubkey::find_program_address(
        &[
            b"tick_array",
            whirlpool.as_ref(),
            start_tick_index.to_string().as_bytes(),
        ],
        program_id,
    )
    .0
}

fn oracle_pda(program_id: &Pubkey, whirlpool: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"oracle", whirlpool.as_ref()], program_id).0
}

fn directional_tick_starts(tick: i32, spacing: u16, a_to_b: bool) -> [i32; 3] {
    let start = get_tick_array_start_tick_index(tick, spacing);
    let span = TICK_ARRAY_SIZE * i32::from(spacing);
    if a_to_b {
        [start, start - span, start - 2 * span]
    } else {
        [start, start + span, start + 2 * span]
    }
}

impl DexAdapter for OrcaWhirlpoolAdapter {
    fn program_id(&self) -> Pubkey {
        self.program_id
    }

    fn mechanism(&self, _pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
        PoolMechanism::ConcentratedTick
    }

    fn pool_mints(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<TokenPair> {
        let state = decode_whirlpool(view.require(pool)?, &self.program_id)?;
        Ok(TokenPair {
            x: state.token_mint_a,
            y: state.token_mint_b,
        })
    }

    fn mint_identity(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        mint: &Pubkey,
    ) -> ArbResult<MintIdentity> {
        let pair = self.pool_mints(pool, view)?;
        if *mint != pair.x && *mint != pair.y {
            return Err(ArbError::Routing(format!(
                "whirlpool {pool}: mint {mint} is not token A or token B"
            )));
        }
        decode_mint_info(view.require(mint)?, pool, view.clock.epoch).map(|(identity, _)| identity)
    }

    fn discover_account_keys(
        &self,
        pool: &Pubkey,
        bootstrap: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> ArbResult<DiscoveredKeys> {
        let state = decode_whirlpool(bootstrap.require(pool)?, &self.program_id)?;
        let starts = directional_tick_starts(
            state.facade.tick_current_index,
            state.facade.tick_spacing,
            swap_for_y.0,
        );
        let mut required = vec![
            *pool,
            state.token_mint_a,
            state.token_mint_b,
            state.token_vault_a,
            state.token_vault_b,
        ];
        let mut optional = vec![oracle_pda(&self.program_id, pool)];
        for start in starts {
            let key = tick_array_pda(&self.program_id, pool, start);
            if bootstrap.get(&key).is_some() {
                required.push(key);
            } else {
                optional.push(key);
            }
        }
        Ok(DiscoveredKeys { required, optional })
    }

    fn quote_exact_in(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        amount_in: u64,
        swap_for_y: SwapForY,
    ) -> ArbResult<ProtocolQuote> {
        if amount_in == 0 {
            return Err(ArbError::Protocol("amount_in is zero".into()));
        }
        view.coherent(self.max_slot_skew)?;
        let state = decode_whirlpool(view.require(pool)?, &self.program_id)?;
        if is_initialized_with_adaptive_fee(state.facade) {
            return Err(ArbError::Protocol(format!(
                "whirlpool {pool}: adaptive-fee pools need a live oracle and are rejected"
            )));
        }
        let (_, transfer_fee_a) =
            decode_mint_info(view.require(&state.token_mint_a)?, pool, view.clock.epoch)?;
        let (_, transfer_fee_b) =
            decode_mint_info(view.require(&state.token_mint_b)?, pool, view.clock.epoch)?;
        let starts = directional_tick_starts(
            state.facade.tick_current_index,
            state.facade.tick_spacing,
            swap_for_y.0,
        );
        let mut arrays = Vec::with_capacity(3);
        let mut traversed = Vec::with_capacity(3);
        for start in starts {
            let key = tick_array_pda(&self.program_id, pool, start);
            let facade = decode_tick_array(view.require(&key)?, &self.program_id, pool)?;
            arrays.push(facade);
            traversed.push(key);
        }
        let tick_arrays = TickArrays::Three(arrays[0], arrays[1], arrays[2]);
        let unix_timestamp = view.clock.unix_timestamp.max(0) as u64;
        let quote = swap_quote_by_input_token(
            amount_in,
            swap_for_y.0,
            0,
            state.facade,
            None,
            tick_arrays.clone(),
            unix_timestamp,
            transfer_fee_a,
            transfer_fee_b,
        )
        .map_err(|error| ArbError::Protocol(format!("whirlpool {pool}: {error:?}")))?;
        if quote.token_in == 0 || quote.token_est_out == 0 {
            return Err(ArbError::Protocol(format!(
                "whirlpool {pool}: exact-in swap consumes zero input or rounds to zero net output"
            )));
        }

        // The core SDK's exact-in quote gives the actual wallet net output.
        // To account for the withheld output fee without relying on an
        // ambiguous inverse (ceil rounding can map multiple gross values to
        // the same net), quote the same pool/input again with only the input
        // fee applied. That second result is the exact gross pool output.
        let output_transfer_fee_schedule = if swap_for_y.0 {
            transfer_fee_b
        } else {
            transfer_fee_a
        };
        let gross_output = if output_transfer_fee_schedule.is_some() {
            let (input_fee_a, input_fee_b) = if swap_for_y.0 {
                (transfer_fee_a, None)
            } else {
                (None, transfer_fee_b)
            };
            let gross_quote = swap_quote_by_input_token(
                amount_in,
                swap_for_y.0,
                0,
                state.facade,
                None,
                tick_arrays,
                unix_timestamp,
                input_fee_a,
                input_fee_b,
            )
            .map_err(|error| {
                ArbError::Protocol(format!(
                    "whirlpool {pool}: gross-output parity quote failed: {error:?}"
                ))
            })?;
            if gross_quote.token_in != quote.token_in {
                return Err(ArbError::Protocol(format!(
                    "whirlpool {pool}: gross-output quote consumed {} but net-output quote consumed {}; snapshot or input-fee parity failed",
                    gross_quote.token_in, quote.token_in
                )));
            }
            gross_quote.token_est_out
        } else {
            quote.token_est_out
        };

        let (input_transfer_fee, output_transfer_fee) = if swap_for_y.0 {
            transfer_fee_amounts(
                quote.token_in,
                gross_output,
                quote.token_est_out,
                transfer_fee_a,
                transfer_fee_b,
            )?
        } else {
            transfer_fee_amounts(
                quote.token_in,
                gross_output,
                quote.token_est_out,
                transfer_fee_b,
                transfer_fee_a,
            )?
        };
        let execution_price_x64 = u128::from(quote.token_est_out)
            .checked_shl(64)
            .and_then(|value| value.checked_div(u128::from(quote.token_in)));
        let price_impact_bps = whirlpool_price_impact_bps(
            state.facade.sqrt_price,
            quote.token_in,
            quote.token_est_out,
            swap_for_y.0,
        );
        if execution_price_x64.is_none() || price_impact_bps.is_none() {
            return Err(ArbError::Protocol(format!(
                "whirlpool {pool}: quote could not measure execution price or impact"
            )));
        }
        let mut required_accounts = vec![
            *pool,
            state.token_mint_a,
            state.token_mint_b,
            state.token_vault_a,
            state.token_vault_b,
        ];
        required_accounts.extend(traversed.iter().copied());
        let snapshot_refs: Vec<&AccountSnapshot> = required_accounts
            .iter()
            .map(|key| view.require(key))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ProtocolQuote {
            amount_out: quote.token_est_out,
            consumed_input: quote.token_in,
            fee: quote.trade_fee,
            fee_mint: if swap_for_y.0 {
                state.token_mint_a
            } else {
                state.token_mint_b
            },
            protocol_fee: 0,
            creator_fee: 0,
            creator_fee_mint: if swap_for_y.0 {
                state.token_mint_a
            } else {
                state.token_mint_b
            },
            creator_fee_on_output: false,
            input_transfer_fee,
            output_transfer_fee,
            execution_price_x64,
            price_impact_bps,
            next_initialized_tick: None,
            swap_for_y,
            end_bin: None,
            traversed_aux_accounts: traversed,
            required_accounts,
            provenance: QuoteProvenance::from_snapshots(&view.clock, now_unix_ns(), snapshot_refs),
        })
    }

    fn build_swap_instruction(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        quote: &ProtocolQuote,
        min_amount_out: u64,
        user: &Pubkey,
        user_token_in: &Pubkey,
        user_token_out: &Pubkey,
    ) -> ArbResult<Instruction> {
        view.coherent(self.max_slot_skew)?;
        let state = decode_whirlpool(view.require(pool)?, &self.program_id)?;
        let a_to_b = quote.swap_for_y.0;
        let (owner_a, owner_b) = if a_to_b {
            (*user_token_in, *user_token_out)
        } else {
            (*user_token_out, *user_token_in)
        };
        let starts = directional_tick_starts(
            state.facade.tick_current_index,
            state.facade.tick_spacing,
            a_to_b,
        );
        let tick_arrays: Vec<Pubkey> = starts
            .iter()
            .map(|start| tick_array_pda(&self.program_id, pool, *start))
            .collect();
        let mut expected_accounts = vec![
            *pool,
            state.token_mint_a,
            state.token_mint_b,
            state.token_vault_a,
            state.token_vault_b,
        ];
        expected_accounts.extend(tick_arrays.iter().copied());
        validate_quote_snapshot(pool, view, quote, &expected_accounts, &tick_arrays)?;

        let mint_a = view.require(&state.token_mint_a)?;
        let mint_b = view.require(&state.token_mint_b)?;
        decode_mint_info(mint_a, pool, view.clock.epoch)?;
        decode_mint_info(mint_b, pool, view.clock.epoch)?;
        let sqrt_price_limit = if a_to_b {
            MIN_SQRT_PRICE
        } else {
            MAX_SQRT_PRICE
        };
        let mut data = SWAP_V2_IX.to_vec();
        data.extend_from_slice(&quote.consumed_input.to_le_bytes());
        data.extend_from_slice(&min_amount_out.to_le_bytes());
        data.extend_from_slice(&sqrt_price_limit.to_le_bytes());
        data.push(1); // amount_specified_is_input
        data.push(u8::from(a_to_b));
        data.push(0); // remaining_accounts_info = None
        Ok(Instruction {
            program_id: self.program_id,
            accounts: vec![
                AccountMeta::new_readonly(mint_a.owner, false),
                AccountMeta::new_readonly(mint_b.owner, false),
                AccountMeta::new_readonly(MEMO_PROGRAM, false),
                AccountMeta::new_readonly(*user, true),
                AccountMeta::new(*pool, false),
                AccountMeta::new_readonly(state.token_mint_a, false),
                AccountMeta::new_readonly(state.token_mint_b, false),
                AccountMeta::new(owner_a, false),
                AccountMeta::new(state.token_vault_a, false),
                AccountMeta::new(owner_b, false),
                AccountMeta::new(state.token_vault_b, false),
                AccountMeta::new(tick_arrays[0], false),
                AccountMeta::new(tick_arrays[1], false),
                AccountMeta::new(tick_arrays[2], false),
                AccountMeta::new(oracle_pda(&self.program_id, pool), false),
            ],
            data,
        })
    }
}

fn whirlpool_price_impact_bps(
    sqrt_price: u128,
    amount_in: u64,
    amount_out: u64,
    a_to_b: bool,
) -> Option<i32> {
    if sqrt_price == 0 || amount_in == 0 || amount_out == 0 {
        return None;
    }
    let q64_one = 1u128 << 64;
    // sqrt_price is Q64.64. Squaring it in u128 overflows for ordinary
    // prices above 1.0; use the shared 256-bit mul/div implementation and
    // round the risk metric up so the guard cannot understate price impact.
    let price_x64 = arb_math::mul_div_floor(sqrt_price, sqrt_price, q64_one).ok()?;
    if price_x64 == 0 {
        return None;
    }
    let spot_x64 = if a_to_b {
        price_x64
    } else {
        arb_math::mul_div_floor(q64_one, q64_one, price_x64).ok()?
    };
    let exec_x64 = u128::from(amount_out)
        .checked_shl(64)?
        .checked_div(u128::from(amount_in))?;
    if spot_x64 == 0 {
        return None;
    }
    let diff = exec_x64.abs_diff(spot_x64);
    let impact_bps = arb_math::mul_div_ceil(diff, 10_000, spot_x64).ok()?;
    i32::try_from(impact_bps).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::{ClockContext, Slot, SnapshotView};
    use spl_token_2022::extension::{
        transfer_fee::{TransferFee, TransferFeeConfig},
        transfer_hook::TransferHook,
        BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut,
    };
    use spl_token_2022::state::Mint as Token2022Mint;
    use std::collections::HashMap;

    #[test]
    fn price_impact_uses_wide_math_for_spot_prices_above_one() {
        let sqrt_price = 2u128 << 64;
        assert_eq!(
            whirlpool_price_impact_bps(sqrt_price, 10_000, 40_000, true),
            Some(0)
        );
        assert_eq!(
            whirlpool_price_impact_bps(sqrt_price, 40_000, 10_000, false),
            Some(0)
        );
    }

    #[test]
    fn incomplete_adapter_refuses_to_quote_and_reports_no_breakpoints() {
        let adapter = OrcaWhirlpoolAdapter::incomplete();
        assert_eq!(adapter.program_id(), WHIRLPOOL_PROGRAM_ID);
        let view = SnapshotView::new(
            ClockContext {
                slot: Slot(1),
                epoch: 0,
                unix_timestamp: 0,
            },
            HashMap::new(),
        );
        let err = adapter
            .quote_exact_in(&Pubkey::new_unique(), &view, 1, SwapForY::X_TO_Y)
            .expect_err("missing state must refuse");
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn tick_array_pda_matches_official_zero_start_vector() {
        let whirlpool = Pubkey::from_str_const("2kJmUjxWBwL2NGPBV2PiA5hWtmLCqcKY6reQgkrPtaeS");
        let expected = Pubkey::from_str_const("8PhPzk7n4wU98Z6XCbVtPai2LtXSxYnfjkmgWuoAU8Zy");
        assert_eq!(
            tick_array_pda(&WHIRLPOOL_PROGRAM_ID, &whirlpool, 0),
            expected
        );
    }

    #[test]
    fn swap_v2_discriminator_matches_official_client() {
        assert_eq!(SWAP_V2_IX, [43, 4, 237, 11, 26, 201, 30, 98]);
    }

    fn test_snapshot(pubkey: Pubkey, owner: Pubkey, data: Vec<u8>) -> AccountSnapshot {
        AccountSnapshot {
            pubkey,
            owner,
            data: std::sync::Arc::from(data),
            slot: Slot(7),
            write_version: arb_types::WriteVersion(1),
            provider: arb_types::ProviderId::new("orca-adapter-test"),
            received_at_ns: arb_types::UnixTimestampNs(2),
        }
    }

    fn token_2022_mint_bytes(
        older_epoch: u64,
        older_bps: u16,
        older_max_fee: u64,
        newer_epoch: u64,
        newer_bps: u16,
        newer_max_fee: u64,
    ) -> Vec<u8> {
        let mut buffer = vec![
            0u8;
            ExtensionType::try_calculate_account_len::<Token2022Mint>(&[
                ExtensionType::TransferFeeConfig,
            ])
            .expect("Token-2022 mint account length")
        ];
        let mut state = StateWithExtensionsMut::<Token2022Mint>::unpack_uninitialized(&mut buffer)
            .expect("uninitialized Token-2022 mint");
        state.base.supply = 1_000_000_000;
        state.base.decimals = 6;
        state.base.is_initialized = true;
        let config = state
            .init_extension::<TransferFeeConfig>(true)
            .expect("initialize transfer-fee extension");
        config.older_transfer_fee = TransferFee {
            epoch: older_epoch.into(),
            maximum_fee: older_max_fee.into(),
            transfer_fee_basis_points: older_bps.into(),
        };
        config.newer_transfer_fee = TransferFee {
            epoch: newer_epoch.into(),
            maximum_fee: newer_max_fee.into(),
            transfer_fee_basis_points: newer_bps.into(),
        };
        state.pack_base();
        spl_token_2022::extension::set_account_type::<Token2022Mint>(&mut buffer)
            .expect("set Token-2022 mint account type");
        buffer.to_vec()
    }

    fn token_2022_mint_bytes_with_active_hook() -> Vec<u8> {
        let mut buffer = vec![
            0u8;
            ExtensionType::try_calculate_account_len::<Token2022Mint>(&[
                ExtensionType::TransferFeeConfig,
                ExtensionType::TransferHook,
            ])
            .expect("Token-2022 mint account length")
        ];
        let mut state = StateWithExtensionsMut::<Token2022Mint>::unpack_uninitialized(&mut buffer)
            .expect("uninitialized Token-2022 mint");
        state.base.decimals = 6;
        state.base.is_initialized = true;
        let fee = state
            .init_extension::<TransferFeeConfig>(true)
            .expect("initialize transfer-fee extension");
        fee.older_transfer_fee = TransferFee::default();
        fee.newer_transfer_fee = TransferFee::default();
        let hook = state
            .init_extension::<TransferHook>(true)
            .expect("initialize transfer-hook extension");
        hook.program_id.0 = Pubkey::new_unique();
        state.pack_base();
        spl_token_2022::extension::set_account_type::<Token2022Mint>(&mut buffer)
            .expect("set Token-2022 mint account type");
        buffer.to_vec()
    }

    fn whirlpool_snapshot(
        pool: Pubkey,
        mint_a: Pubkey,
        mint_b: Pubkey,
        vault_a: Pubkey,
        vault_b: Pubkey,
    ) -> AccountSnapshot {
        let mut data = vec![0u8; WHIRLPOOL_LEN];
        data[..8].copy_from_slice(&WHIRLPOOL_DISC);
        data[41..43].copy_from_slice(&2u16.to_le_bytes());
        data[43..45].copy_from_slice(&2u16.to_le_bytes());
        data[45..47].copy_from_slice(&3_000u16.to_le_bytes());
        data[49..65].copy_from_slice(&100_000_000u128.to_le_bytes());
        data[65..81].copy_from_slice(&(1u128 << 64).to_le_bytes());
        data[81..85].copy_from_slice(&0i32.to_le_bytes());
        data[101..133].copy_from_slice(mint_a.as_ref());
        data[133..165].copy_from_slice(vault_a.as_ref());
        data[181..213].copy_from_slice(mint_b.as_ref());
        data[213..245].copy_from_slice(vault_b.as_ref());
        test_snapshot(pool, WHIRLPOOL_PROGRAM_ID, data)
    }

    fn whirlpool_tick_array_snapshot(
        pool: Pubkey,
        start_tick_index: i32,
    ) -> (Pubkey, AccountSnapshot) {
        let key = tick_array_pda(&WHIRLPOOL_PROGRAM_ID, &pool, start_tick_index);
        let mut data = vec![0u8; TICK_ARRAY_LEN];
        data[..8].copy_from_slice(&FIXED_TICK_ARRAY_DISC);
        data[8..12].copy_from_slice(&start_tick_index.to_le_bytes());

        let liquidity_net = if start_tick_index < 0 {
            1_000i128
        } else {
            -1_000i128
        };
        for index in 0..88 {
            let base = 12 + index * TICK_LEN;
            data[base] = 1;
            data[base + 1..base + 17].copy_from_slice(&liquidity_net.to_le_bytes());
        }
        let stored_pool_offset = 8 + 4 + TICK_LEN * 88;
        data[stored_pool_offset..stored_pool_offset + 32].copy_from_slice(pool.as_ref());
        (key, test_snapshot(key, WHIRLPOOL_PROGRAM_ID, data))
    }

    #[test]
    fn quote_and_swap_v2_apply_epoch_token2022_fees_in_both_directions() {
        let pool = Pubkey::new_unique();
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let vault_a = Pubkey::new_unique();
        let vault_b = Pubkey::new_unique();
        let clock = ClockContext {
            slot: Slot(7),
            epoch: 10,
            unix_timestamp: 10,
        };

        let mut entries = HashMap::new();
        let pool_snapshot = whirlpool_snapshot(pool, mint_a, mint_b, vault_a, vault_b);
        entries.insert(pool, pool_snapshot);
        entries.insert(
            mint_a,
            test_snapshot(
                mint_a,
                spl_token_2022::ID,
                token_2022_mint_bytes(0, 100, 500, 7, 250, 1_000),
            ),
        );
        entries.insert(
            mint_b,
            test_snapshot(
                mint_b,
                spl_token_2022::ID,
                token_2022_mint_bytes(0, 100, 500, 7, 250, 1_000),
            ),
        );
        entries.insert(
            vault_a,
            test_snapshot(vault_a, spl_token_2022::ID, vec![0u8; 165]),
        );
        entries.insert(
            vault_b,
            test_snapshot(vault_b, spl_token_2022::ID, vec![0u8; 165]),
        );
        for start_tick_index in [0, -176, -352, 176, 352] {
            let (key, snapshot) = whirlpool_tick_array_snapshot(pool, start_tick_index);
            entries.insert(key, snapshot);
        }

        let view = SnapshotView::new(clock, entries);
        let adapter = OrcaWhirlpoolAdapter::new(0);
        let user = Pubkey::new_unique();

        for a_to_b in [true, false] {
            let direction = SwapForY(a_to_b);
            let quote = adapter
                .quote_exact_in(&pool, &view, 10_000, direction)
                .expect("Whirlpool Token-2022 exact-in quote");
            assert_eq!(quote.consumed_input, 10_000);
            assert_eq!(quote.input_transfer_fee, 250);
            assert!(quote.output_transfer_fee > 0);
            assert!(quote.amount_out > 0);

            let gross_output = quote
                .output_before_output_transfer_fee()
                .expect("gross output reconstruction");
            assert!(gross_output > quote.amount_out);

            let user_token_in = Pubkey::new_unique();
            let user_token_out = Pubkey::new_unique();
            let instruction = adapter
                .build_swap_instruction(
                    &pool,
                    &view,
                    &quote,
                    quote.amount_out,
                    &user,
                    &user_token_in,
                    &user_token_out,
                )
                .expect("SwapV2 instruction from the same fee-aware quote");

            assert_eq!(&instruction.data[..8], &SWAP_V2_IX);
            assert_eq!(
                &instruction.data[8..16],
                &quote.consumed_input.to_le_bytes()
            );
            assert_eq!(&instruction.data[16..24], &quote.amount_out.to_le_bytes());
            assert!(
                instruction
                    .accounts
                    .iter()
                    .any(|account| account.pubkey == spl_token_2022::ID),
                "SwapV2 must include the Token-2022 program"
            );
        }
    }

    #[test]
    fn classic_spl_token_mints_remain_supported_without_transfer_fees() {
        let key = Pubkey::new_unique();
        let mut data = vec![0u8; spl_token::state::Mint::LEN];
        data[44] = 6;
        data[45] = 1;
        let snapshot = test_snapshot(key, spl_token::ID, data);
        let (identity, fee) =
            decode_mint_info(&snapshot, &Pubkey::new_unique(), 10).expect("classic SPL mint");
        assert_eq!(identity.token_program, spl_token::ID);
        assert_eq!(identity.decimals, 6);
        assert_eq!(fee, None);
    }

    #[test]
    fn token_2022_transfer_fee_uses_the_active_epoch_schedule_and_cap() {
        let mint = Pubkey::new_unique();
        let pool = Pubkey::new_unique();
        let snapshot = test_snapshot(
            mint,
            spl_token_2022::ID,
            token_2022_mint_bytes(0, 100, 500, 7, 250, 1_000),
        );

        let (older_identity, older_fee) =
            decode_mint_info(&snapshot, &pool, 6).expect("older fee schedule");
        assert_eq!(older_identity.token_program, spl_token_2022::ID);
        assert_eq!(older_identity.decimals, 6);
        assert_eq!(older_fee, Some(OrcaTransferFee::new_with_max(100, 500)));

        let (_, newer_fee) = decode_mint_info(&snapshot, &pool, 7).expect("newer fee schedule");
        assert_eq!(newer_fee, Some(OrcaTransferFee::new_with_max(250, 1_000)));
    }

    #[test]
    fn transfer_fee_amounts_match_orca_core_ceil_and_max_fee_semantics() {
        let fee = Some(OrcaTransferFee::new_with_max(100, 500));
        assert_eq!(
            transfer_fee_amounts(10_000, 10_000, 9_900, fee, fee).unwrap(),
            (100, 100)
        );

        let capped = Some(OrcaTransferFee::new_with_max(1_000, 50));
        assert_eq!(
            transfer_fee_amounts(10_000, 10_000, 9_950, capped, capped).unwrap(),
            (50, 50)
        );

        assert_eq!(
            transfer_fee_amounts(10_000, 10_000, 10_000, None, None).unwrap(),
            (0, 0)
        );
        assert_eq!(
            transfer_fee_amounts(1, 1, 1, Some(OrcaTransferFee::new_with_max(1, 10)), None,)
                .unwrap(),
            (1, 0),
            "a one-basis-point fee on one raw unit must round up"
        );
        assert_eq!(
            transfer_fee_amounts(1, 1, 0, None, Some(OrcaTransferFee::new_with_max(1, 10)),)
                .unwrap(),
            (0, 1),
            "output-side transfer fee must also use ceiling semantics"
        );
        assert!(transfer_fee_amounts(10_000, 10_000, 9_949, capped, capped).is_err());
    }

    fn synthetic_tick_arrays(a_to_b: bool) -> TickArrays {
        let starts = if a_to_b {
            [0, -176, -352]
        } else {
            [0, 176, 352]
        };
        let array = |start_tick_index| {
            let positive_liquidity_net = start_tick_index < 0;
            let tick = TickFacade {
                initialized: true,
                liquidity_net: if positive_liquidity_net {
                    1_000
                } else {
                    -1_000
                },
                ..TickFacade::default()
            };
            TickArrayFacade {
                start_tick_index,
                ticks: [tick; TICK_ARRAY_SIZE as usize],
            }
        };
        TickArrays::Three(array(starts[0]), array(starts[1]), array(starts[2]))
    }

    fn synthetic_whirlpool() -> WhirlpoolFacade {
        WhirlpoolFacade {
            fee_tier_index_seed: [2, 0],
            tick_current_index: 0,
            tick_spacing: 2,
            fee_rate: 3_000,
            liquidity: 100_000_000,
            sqrt_price: 1u128 << 64,
            ..WhirlpoolFacade::default()
        }
    }

    #[test]
    fn orca_core_quote_applies_transfer_fees_on_input_and_output_in_both_directions() {
        let transfer_fee = Some(OrcaTransferFee::new_with_max(100, 500));
        for a_to_b in [true, false] {
            let no_transfer_fee = swap_quote_by_input_token(
                10_000,
                a_to_b,
                0,
                synthetic_whirlpool(),
                None,
                synthetic_tick_arrays(a_to_b),
                10,
                None,
                None,
            )
            .expect("base Orca quote");

            let input_transfer_fee_quote = swap_quote_by_input_token(
                10_000,
                a_to_b,
                0,
                synthetic_whirlpool(),
                None,
                synthetic_tick_arrays(a_to_b),
                10,
                transfer_fee,
                transfer_fee,
            )
            .expect("Orca quote with transfer fee schedule");
            assert_eq!(input_transfer_fee_quote.token_in, 10_000);
            assert!(
                input_transfer_fee_quote.token_est_out < no_transfer_fee.token_est_out,
                "input and output transfer fees must lower the wallet's net output"
            );

            let (input_fee_a, input_fee_b) = if a_to_b {
                (transfer_fee, None)
            } else {
                (None, transfer_fee)
            };
            let gross_quote = swap_quote_by_input_token(
                10_000,
                a_to_b,
                0,
                synthetic_whirlpool(),
                None,
                synthetic_tick_arrays(a_to_b),
                10,
                input_fee_a,
                input_fee_b,
            )
            .expect("Orca gross-output parity quote");
            assert_eq!(gross_quote.token_in, input_transfer_fee_quote.token_in);

            let (input_fee_raw, output_fee_raw) = transfer_fee_amounts(
                input_transfer_fee_quote.token_in,
                gross_quote.token_est_out,
                input_transfer_fee_quote.token_est_out,
                transfer_fee,
                transfer_fee,
            )
            .expect("transfer fee reconciliation");
            assert_eq!(input_fee_raw, 100);
            assert!(output_fee_raw > 0);
        }
    }

    #[test]
    fn active_transfer_hook_is_rejected_but_transfer_fee_only_is_supported() {
        let mint = Pubkey::new_unique();
        let snapshot = test_snapshot(
            mint,
            spl_token_2022::ID,
            token_2022_mint_bytes_with_active_hook(),
        );
        let error = decode_mint_info(&snapshot, &Pubkey::new_unique(), 0)
            .expect_err("active transfer hook needs extra account resolution");
        assert!(
            error
                .to_string()
                .contains("active Token-2022 transfer hook"),
            "{error}"
        );
    }

    #[test]
    fn unsupported_token_program_still_fails_closed() {
        let snapshot = test_snapshot(Pubkey::new_unique(), Pubkey::new_unique(), vec![0u8; 82]);
        let error = decode_mint_info(&snapshot, &Pubkey::new_unique(), 0)
            .expect_err("unknown token program must not be treated as fee-free");
        assert!(
            error.to_string().contains("unsupported token program"),
            "{error}"
        );
    }

    #[test]
    fn quote_snapshot_requires_exact_pool_accounts_and_matching_digests() {
        let pool = Pubkey::new_unique();
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let vault_a = Pubkey::new_unique();
        let vault_b = Pubkey::new_unique();
        let tick_arrays = vec![
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        ];
        let mut expected_accounts = vec![pool, mint_a, mint_b, vault_a, vault_b];
        expected_accounts.extend(tick_arrays.iter().copied());

        let snapshots: Vec<_> = expected_accounts
            .iter()
            .enumerate()
            .map(|(index, key)| test_snapshot(*key, Pubkey::new_unique(), vec![index as u8; 4]))
            .collect();
        let clock = ClockContext {
            slot: Slot(7),
            epoch: 1,
            unix_timestamp: 10,
        };
        let provenance = QuoteProvenance::from_snapshots(
            &clock,
            arb_types::UnixTimestampNs(3),
            snapshots.iter(),
        );
        let entries = snapshots
            .iter()
            .cloned()
            .map(|snapshot| (snapshot.pubkey, snapshot))
            .collect();
        let view = SnapshotView::new(clock, entries);
        let quote = ProtocolQuote {
            amount_out: 90,
            consumed_input: 100,
            fee: 0,
            fee_mint: mint_a,
            protocol_fee: 0,
            creator_fee: 0,
            creator_fee_mint: mint_a,
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            execution_price_x64: None,
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            swap_for_y: SwapForY::X_TO_Y,
            end_bin: None,
            traversed_aux_accounts: tick_arrays.clone(),
            required_accounts: expected_accounts.clone(),
            provenance,
        };

        validate_quote_snapshot(&pool, &view, &quote, &expected_accounts, &tick_arrays)
            .expect("quote built from the exact current snapshot");

        let next_epoch_clock = ClockContext {
            slot: Slot(8),
            epoch: 2,
            unix_timestamp: clock.unix_timestamp,
        };
        let next_epoch_entries = view
            .keys()
            .filter_map(|key| view.get(key).cloned().map(|snapshot| (*key, snapshot)))
            .collect();
        let next_epoch_view = SnapshotView::new(next_epoch_clock, next_epoch_entries);
        let error = validate_quote_snapshot(
            &pool,
            &next_epoch_view,
            &quote,
            &expected_accounts,
            &tick_arrays,
        )
        .expect_err("a quote from the previous epoch/slot must be refreshed");
        assert!(
            error
                .to_string()
                .contains("differs from current snapshot slot"),
            "{error}"
        );

        let mut stale_entries: HashMap<_, _> = view
            .keys()
            .filter_map(|key| view.get(key).cloned().map(|snapshot| (*key, snapshot)))
            .collect();
        stale_entries.insert(
            pool,
            test_snapshot(pool, Pubkey::new_unique(), vec![0xff; 4]),
        );
        let stale_view = SnapshotView::new(clock, stale_entries);
        let error =
            validate_quote_snapshot(&pool, &stale_view, &quote, &expected_accounts, &tick_arrays)
                .expect_err("changed pool bytes require a fresh quote");
        assert!(error.to_string().contains("provenance drifted"), "{error}");

        let other_pool = Pubkey::new_unique();
        let error =
            validate_quote_snapshot(&other_pool, &view, &quote, &expected_accounts, &tick_arrays)
                .expect_err("a quote cannot be reused for another pool");
        assert!(error.to_string().contains("identity"), "{error}");
    }
}
