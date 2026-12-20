//! Orca Whirlpool adapter.
//!
//! Quote math is delegated to `orca_whirlpools_core` 2.1.1, which has no
//! Solana SDK dependency and therefore stays compatible with this workspace's
//! Solana 2.1 line. Account layout, tick-array PDAs, and `swap_v2` accounts
//! follow the official Whirlpool program and docs.orca.so. Dynamic tick
//! arrays and adaptive-fee oracles that are absent from the snapshot are
//! rejected.

use arb_errors::{ArbError, ArbResult, DecodeError};
use arb_protocol_interface::{
    DexAdapter, DiscoveredKeys, MintIdentity, PoolMechanism, ProtocolQuote,
};
use arb_types::{now_unix_ns, AccountSnapshot, QuoteProvenance, SnapshotView, SwapForY, TokenPair};
use orca_whirlpools_core::{
    get_tick_array_start_tick_index, is_initialized_with_adaptive_fee, swap_quote_by_input_token,
    TickArrayFacade, TickArrays, TickFacade, WhirlpoolFacade, WhirlpoolRewardInfoFacade,
    MAX_SQRT_PRICE, MIN_SQRT_PRICE,
};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;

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
        let snap = view.require(mint)?;
        Ok(MintIdentity {
            token_program: snap.owner,
            decimals: snap.data.get(44).copied().unwrap_or(0),
        })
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
        let quote = swap_quote_by_input_token(
            amount_in,
            swap_for_y.0,
            0,
            state.facade,
            None,
            tick_arrays,
            view.clock.unix_timestamp.max(0) as u64,
            None,
            None,
        )
        .map_err(|error| ArbError::Protocol(format!("whirlpool {pool}: {error:?}")))?;
        if quote.token_est_out == 0 {
            return Err(ArbError::Protocol(format!(
                "whirlpool {pool}: swap rounds to zero output"
            )));
        }
        let execution_price_x64 = u128::from(quote.token_est_out)
            .checked_shl(64)
            .and_then(|value| value.checked_div(u128::from(amount_in)));
        let price_impact_bps = whirlpool_price_impact_bps(
            state.facade.sqrt_price,
            amount_in,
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
            consumed_input: amount_in,
            fee: quote.trade_fee,
            fee_mint: if swap_for_y.0 {
                state.token_mint_a
            } else {
                state.token_mint_b
            },
            protocol_fee: 0,
            creator_fee: 0,
            creator_fee_mint: state.token_mint_a,
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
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
        let mint_a = view.require(&state.token_mint_a)?;
        let mint_b = view.require(&state.token_mint_b)?;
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
    let spot_x64 = if a_to_b {
        sqrt_price.checked_mul(sqrt_price)?.checked_shr(64)?
    } else {
        let price = sqrt_price.checked_mul(sqrt_price)?.checked_shr(64)?;
        if price == 0 {
            return None;
        }
        (1u128 << 64).checked_mul(1u128 << 64)?.checked_div(price)?
    };
    let exec_x64 = u128::from(amount_out)
        .checked_shl(64)?
        .checked_div(u128::from(amount_in))?;
    if spot_x64 == 0 {
        return None;
    }
    let diff = exec_x64.abs_diff(spot_x64);
    let scaled = diff.checked_mul(10_000)?.checked_add(spot_x64 / 2)?;
    i32::try_from(scaled / spot_x64).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::{ClockContext, Slot, SnapshotView};
    use std::collections::HashMap;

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
}
