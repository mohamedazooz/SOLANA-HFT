//! Meteora DLMM (`lb_clmm`) adapter.
//!
//! Design invariants (docs/06, AGENTS.md):
//! - Quotes are computed by the official `commons` crate (pinned git rev), so
//!   quote parity with the on-chain program is inherited, not reimplemented.
//! - This adapter is pure: it reads only from the supplied [`SnapshotView`] and
//!   never opens an RPC/WebSocket connection.
//! - Missing, stale, or unsupported state is rejected explicitly.
//! - Token-2022 transfer fees are supported (handled inside `commons` from mint
//!   bytes); transfer hooks are rejected — the adapter never emits a swap2
//!   instruction with hook remaining-accounts it cannot quote for.
//! - Swap instructions are built exclusively from state that was quoted; a
//!   digest drift between quote-time and build-time state is a hard error.

use anchor_lang::{Discriminator, InstructionData, ToAccountMetas};
use arb_errors::{ArbError, ArbResult, ConfigError, DecodeError, RiskRejection};
use arb_protocol_interface::{
    DepthBoundary, DexAdapter, DiscoveredKeys, PoolDepth, PoolMechanism, ProtocolQuote,
};
use arb_types::{
    now_unix_ns, AccountSnapshot, ClockContext, QuoteProvenance, SnapshotView, SwapForY, TokenPair,
};
use commons::dlmm::accounts::{BinArray, BinArrayBitmapExtension, LbPair};
use commons::dlmm::client::accounts::{Swap as SwapAccounts, Swap2 as Swap2Accounts};
use commons::dlmm::client::args::{Swap, Swap2};
use commons::dlmm::types::RemainingAccountsInfo;
use commons::dlmm::ID as DLMM_PROGRAM_ID;
use commons::{
    calculate_transfer_fee_excluded_amount, calculate_transfer_fee_included_amount,
    derive_bin_array_bitmap_extension, derive_bin_array_pda, derive_event_authority_pda,
    get_bin_array_pubkeys_for_swap, get_price_from_id, pod_read_unaligned_skip_disc,
    quote_exact_in, BinArrayExtension, LbPairExtension, MAX_BIN_PER_ARRAY,
};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;
use solana_sdk::account::Account;
use solana_sdk::clock::Clock;
use spl_token_2022::extension::default_account_state::DefaultAccountState;
use spl_token_2022::extension::{BaseStateWithExtensions, ExtensionType, StateWithExtensions};
use spl_token_2022::state::{AccountState, Mint};
use std::collections::HashMap;

/// Anchor discriminator for Meteora DLMM `Oracle` account.
const ORACLE_DISCRIMINATOR: [u8; 8] = [139, 194, 131, 179, 140, 179, 229, 244];

/// SPL Memo program (v2), required as a named account by `swap2`.
const SPL_MEMO_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");

fn check_discriminator(data: &[u8], expected: &[u8]) -> ArbResult<()> {
    if data.len() < 8 {
        return Err(DecodeError::TooShort {
            need: 8,
            got: data.len(),
        }
        .into());
    }
    if expected.len() != 8 {
        return Err(DecodeError::Malformed {
            field: "discriminator",
            reason: format!("expected 8-byte discriminator, got {}", expected.len()),
        }
        .into());
    }
    if &data[..8] != expected {
        let mut expected_arr = [0u8; 8];
        expected_arr.copy_from_slice(expected);
        return Err(DecodeError::Discriminator {
            expected: expected_arr,
            actual: data[..8].to_vec(),
        }
        .into());
    }
    Ok(())
}

fn protocol_err(context: &str, e: anyhow::Error) -> ArbError {
    ArbError::Protocol(format!("{context}: {e}"))
}

/// Adapter for the Meteora DLMM program. [`DexAdapter`] implementation.
#[derive(Debug, Clone)]
pub struct MeteoraDlmmAdapter {
    program_id: Pubkey,
    /// Directional BinArray selection count passed to the official
    /// `get_bin_array_pubkeys_for_swap` helper.
    bin_array_take_count: u8,
    /// Risk cap: never touch more bin arrays than this per swap.
    max_bin_arrays: usize,
    /// Max slot spread accepted inside a snapshot view before quoting.
    max_slot_skew: u64,
}

impl MeteoraDlmmAdapter {
    pub const DEFAULT_PROGRAM_ID: Pubkey = DLMM_PROGRAM_ID;

    pub fn new(
        program_id: Pubkey,
        bin_array_take_count: u8,
        max_bin_arrays: usize,
        max_slot_skew: u64,
    ) -> ArbResult<Self> {
        if bin_array_take_count == 0 {
            return Err(ArbError::Config(ConfigError::InvalidValue {
                field: "bin_array_take_count",
                reason: "must be at least 1".into(),
            }));
        }
        if max_bin_arrays < bin_array_take_count as usize {
            return Err(ArbError::Config(ConfigError::InvalidValue {
                field: "max_bin_arrays",
                reason: format!(
                    "max_bin_arrays ({max_bin_arrays}) must be >= bin_array_take_count ({bin_array_take_count})"
                ),
            }));
        }
        Ok(Self {
            program_id,
            bin_array_take_count,
            max_bin_arrays,
            max_slot_skew,
        })
    }

    /// Default mainnet adapter with a bounded four-array working set.
    pub fn mainnet(max_slot_skew: u64) -> ArbResult<Self> {
        Self::mainnet_with_bin_array_cap(max_slot_skew, 4)
    }

    /// Mainnet adapter whose directional BinArray fetch count and hard cap are
    /// supplied by the runtime risk configuration. The configured cap is
    /// passed to the official SDK helper; it is not inferred from a UI price.
    pub fn mainnet_with_bin_array_cap(
        max_slot_skew: u64,
        max_bin_arrays: usize,
    ) -> ArbResult<Self> {
        let take_count = u8::try_from(max_bin_arrays).map_err(|_| {
            ArbError::Config(ConfigError::InvalidValue {
                field: "risk.max_bin_arrays_per_swap",
                reason: "must fit u8".into(),
            })
        })?;
        Self::new(
            Self::DEFAULT_PROGRAM_ID,
            take_count,
            max_bin_arrays,
            max_slot_skew,
        )
    }

    /// Decode and validate a raw `LbPair` account snapshot.
    pub fn decode_lb_pair(&self, snap: &AccountSnapshot) -> ArbResult<LbPair> {
        if snap.owner != self.program_id {
            return Err(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: snap.owner.to_string(),
            }
            .into());
        }
        check_discriminator(&snap.data, LbPair::DISCRIMINATOR)?;
        pod_read_unaligned_skip_disc::<LbPair>(&snap.data)
            .map_err(|e| protocol_err("lb_pair decode", e))
    }

    /// Decode and validate a raw `BinArray` account snapshot.
    pub fn decode_bin_array(&self, snap: &AccountSnapshot) -> ArbResult<BinArray> {
        if snap.owner != self.program_id {
            return Err(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: snap.owner.to_string(),
            }
            .into());
        }
        check_discriminator(&snap.data, BinArray::DISCRIMINATOR)?;
        pod_read_unaligned_skip_disc::<BinArray>(&snap.data)
            .map_err(|e| protocol_err("bin_array decode", e))
    }

    /// Decode and validate a raw `BinArrayBitmapExtension` snapshot.
    pub fn decode_bitmap_extension(
        &self,
        snap: &AccountSnapshot,
    ) -> ArbResult<BinArrayBitmapExtension> {
        if snap.owner != self.program_id {
            return Err(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: snap.owner.to_string(),
            }
            .into());
        }
        check_discriminator(&snap.data, BinArrayBitmapExtension::DISCRIMINATOR)?;
        pod_read_unaligned_skip_disc::<BinArrayBitmapExtension>(&snap.data)
            .map_err(|e| protocol_err("bitmap extension decode", e))
    }

    fn validate_reserve_account(
        &self,
        snap: &AccountSnapshot,
        expected_token_program: &Pubkey,
        expected_mint: &Pubkey,
        label: &'static str,
    ) -> ArbResult<()> {
        if snap.owner != *expected_token_program {
            return Err(DecodeError::Owner {
                expected: expected_token_program.to_string(),
                actual: snap.owner.to_string(),
            }
            .into());
        }
        if snap.data.len() < 165 {
            return Err(DecodeError::TooShort {
                need: 165,
                got: snap.data.len(),
            }
            .into());
        }
        let mint_bytes: [u8; 32] = snap.data[0..32].try_into().map_err(|_| {
            ArbError::Decode(DecodeError::Malformed {
                field: label,
                reason: "missing mint bytes".into(),
            })
        })?;
        let mint = Pubkey::new_from_array(mint_bytes);
        if mint != *expected_mint {
            return Err(ArbError::Protocol(format!(
                "{label} {} mint mismatch: expected {}, got {mint}",
                snap.pubkey, expected_mint
            )));
        }
        if snap.data[108] == AccountState::Frozen as u8 {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "{label} {} token account is frozen",
                snap.pubkey
            ))));
        }
        Ok(())
    }

    fn validate_oracle_account(&self, snap: &AccountSnapshot) -> ArbResult<()> {
        if snap.owner != self.program_id {
            return Err(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: snap.owner.to_string(),
            }
            .into());
        }
        check_discriminator(&snap.data, &ORACLE_DISCRIMINATOR)
    }

    /// Every account that must be present in the view to quote and build a
    /// swap on `pool`: lb_pair, mints, reserves, oracle, bitmap extension
    /// (only when present on chain) and the bin arrays the walk needs.
    pub fn quote_account_keys(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> ArbResult<Vec<Pubkey>> {
        let state = self.load_quote_state(pool, view, swap_for_y)?;
        Ok(Self::required_account_list(
            pool,
            &state,
            &state.bin_array_keys,
        ))
    }

    fn required_bin_array_keys_with_take(
        &self,
        pool: &Pubkey,
        lb_pair: &LbPair,
        bitmap_ext: Option<&BinArrayBitmapExtension>,
        swap_for_y: SwapForY,
        take_count: u8,
    ) -> ArbResult<Vec<Pubkey>> {
        let active_array_idx = BinArray::bin_id_to_bin_array_index(lb_pair.active_id)
            .map_err(|e| protocol_err("active bin array index", e))?;
        let active_needs_ext = !(-512..=511).contains(&active_array_idx);

        let keys = match get_bin_array_pubkeys_for_swap(
            *pool,
            lb_pair,
            bitmap_ext,
            swap_for_y.0,
            take_count,
        ) {
            Ok(keys) => keys,
            Err(e) => {
                let msg = e.to_string();
                if bitmap_ext.is_none()
                    && (msg.contains("BitmapExtensionAccountIsNotProvided") || active_needs_ext)
                {
                    let (ext_key, _) = derive_bin_array_bitmap_extension(*pool);
                    return Err(ArbError::Risk(RiskRejection::MissingAccount(
                        ext_key.to_string(),
                    )));
                }
                return Err(protocol_err("bin array derivation", e));
            }
        };

        if keys.len() > self.max_bin_arrays {
            return Err(ArbError::Risk(RiskRejection::BinArrayBound {
                need: keys.len(),
                max: self.max_bin_arrays,
            }));
        }
        if keys.is_empty() {
            if bitmap_ext.is_none() && active_needs_ext {
                let (ext_key, _) = derive_bin_array_bitmap_extension(*pool);
                return Err(ArbError::Risk(RiskRejection::MissingAccount(
                    ext_key.to_string(),
                )));
            }
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: no bin array with liquidity within take range {take_count}"
            ))));
        }
        Ok(keys)
    }

    fn required_bin_array_keys(
        &self,
        pool: &Pubkey,
        lb_pair: &LbPair,
        bitmap_ext: Option<&BinArrayBitmapExtension>,
        swap_for_y: SwapForY,
    ) -> ArbResult<Vec<Pubkey>> {
        self.required_bin_array_keys_with_take(
            pool,
            lb_pair,
            bitmap_ext,
            swap_for_y,
            self.bin_array_take_count,
        )
    }

    /// Convert a mint snapshot into the `solana_sdk::account::Account` shape
    /// the official quote function consumes. Rejects unsupported Token-2022
    /// extensions and malformed TLV headers.
    fn mint_account_from_snapshot(
        &self,
        snap: &AccountSnapshot,
        expected_owner: &Pubkey,
    ) -> ArbResult<Account> {
        if snap.owner != *expected_owner {
            return Err(DecodeError::Owner {
                expected: expected_owner.to_string(),
                actual: snap.owner.to_string(),
            }
            .into());
        }
        let unpacked = StateWithExtensions::<Mint>::unpack(&snap.data).map_err(|e| {
            ArbError::Decode(DecodeError::Malformed {
                field: "mint",
                reason: format!("{}: {e}", snap.pubkey),
            })
        })?;
        let extension_types = unpacked.get_extension_types().map_err(|e| {
            ArbError::Decode(DecodeError::Malformed {
                field: "mint_extensions",
                reason: format!("{}: {e}", snap.pubkey),
            })
        })?;
        for ext in extension_types {
            match ext {
                ExtensionType::Uninitialized
                | ExtensionType::TransferFeeConfig
                | ExtensionType::MintCloseAuthority
                | ExtensionType::MetadataPointer
                | ExtensionType::TokenMetadata
                | ExtensionType::GroupPointer
                | ExtensionType::TokenGroup
                | ExtensionType::GroupMemberPointer
                | ExtensionType::TokenGroupMember
                | ExtensionType::InterestBearingConfig => {}
                ExtensionType::DefaultAccountState => {
                    if let Ok(state) = unpacked.get_extension::<DefaultAccountState>() {
                        if state.state == AccountState::Frozen as u8 {
                            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                                "mint {} has frozen DefaultAccountState extension",
                                snap.pubkey
                            ))));
                        }
                    }
                }
                ExtensionType::TransferHook => {
                    return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                        "mint {} has a transfer-hook extension; hooks are not supported",
                        snap.pubkey
                    ))));
                }
                other => {
                    return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                        "mint {} has unsupported Token-2022 extension {other:?}",
                        snap.pubkey
                    ))));
                }
            }
        }
        Ok(Account {
            lamports: 0,
            data: snap.data.to_vec(),
            owner: *expected_owner,
            executable: false,
            rent_epoch: 0,
        })
    }

    fn clock_from_view(&self, view: &SnapshotView) -> Clock {
        let ctx: &ClockContext = &view.clock;
        Clock {
            slot: ctx.slot.0,
            epoch_start_timestamp: 0,
            epoch: ctx.epoch,
            leader_schedule_epoch: 0,
            unix_timestamp: ctx.unix_timestamp,
        }
    }

    /// Load lb_pair + optional bitmap extension + required bin arrays + mints
    /// from the view, rejecting explicitly on anything missing or malformed.
    fn load_quote_state(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> ArbResult<QuoteState> {
        self.load_quote_state_with_take(pool, view, swap_for_y, self.bin_array_take_count)
    }

    fn load_quote_state_with_take(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
        take_count: u8,
    ) -> ArbResult<QuoteState> {
        let lb_pair = self.decode_lb_pair(view.require(pool)?)?;
        let token_programs = lb_pair
            .get_token_programs()
            .map_err(|e| protocol_err("token program flags", e))?;

        let (bitmap_ext_key, _) = derive_bin_array_bitmap_extension(*pool);
        let bitmap_ext = match view.get(&bitmap_ext_key) {
            Some(snap) => {
                if snap.pubkey != bitmap_ext_key {
                    return Err(ArbError::Protocol(format!(
                        "bitmap extension snapshot key mismatch: expected {bitmap_ext_key}, got {}",
                        snap.pubkey
                    )));
                }
                let decoded = self.decode_bitmap_extension(snap)?;
                if decoded.lb_pair != *pool {
                    return Err(ArbError::Protocol(format!(
                        "bitmap extension {} belongs to {}, expected pool {}",
                        snap.pubkey, decoded.lb_pair, pool
                    )));
                }
                Some(decoded)
            }
            None => None,
        };

        let bin_array_keys = self.required_bin_array_keys_with_take(
            pool,
            &lb_pair,
            bitmap_ext.as_ref(),
            swap_for_y,
            take_count,
        )?;

        let mut bin_arrays = HashMap::with_capacity(bin_array_keys.len());
        for key in &bin_array_keys {
            let snap = view.require(key)?;
            if snap.pubkey != *key {
                return Err(ArbError::Protocol(format!(
                    "BinArray snapshot key mismatch: requested {key}, snapshot contains {}",
                    snap.pubkey
                )));
            }
            let decoded = self.decode_bin_array(snap)?;
            if decoded.lb_pair != *pool {
                return Err(ArbError::Protocol(format!(
                    "BinArray {key} belongs to {}, expected pool {pool}",
                    decoded.lb_pair
                )));
            }
            let (expected_key, _) = derive_bin_array_pda(*pool, decoded.index);
            if expected_key != *key {
                return Err(ArbError::Protocol(format!(
                    "BinArray PDA/index mismatch: key {key}, decoded index {}, expected {expected_key}",
                    decoded.index
                )));
            }
            if bin_arrays
                .values()
                .any(|existing: &BinArray| existing.index == decoded.index)
            {
                return Err(ArbError::Protocol(format!(
                    "duplicate BinArray index {} for pool {pool}",
                    decoded.index
                )));
            }
            bin_arrays.insert(*key, decoded);
        }

        let mint_x = self
            .mint_account_from_snapshot(view.require(&lb_pair.token_x_mint)?, &token_programs[0])?;
        let mint_y = self
            .mint_account_from_snapshot(view.require(&lb_pair.token_y_mint)?, &token_programs[1])?;
        self.validate_reserve_account(
            view.require(&lb_pair.reserve_x)?,
            &token_programs[0],
            &lb_pair.token_x_mint,
            "reserve_x",
        )?;
        self.validate_reserve_account(
            view.require(&lb_pair.reserve_y)?,
            &token_programs[1],
            &lb_pair.token_y_mint,
            "reserve_y",
        )?;
        self.validate_oracle_account(view.require(&lb_pair.oracle)?)?;

        Ok(QuoteState {
            lb_pair,
            token_programs,
            bitmap_ext_key,
            bitmap_ext_present: bitmap_ext.is_some(),
            bin_array_keys,
            bin_arrays,
            mint_x,
            mint_y,
        })
    }

    fn required_account_list(
        pool: &Pubkey,
        state: &QuoteState,
        bin_array_keys: &[Pubkey],
    ) -> Vec<Pubkey> {
        let mut accounts = vec![
            *pool,
            state.lb_pair.token_x_mint,
            state.lb_pair.token_y_mint,
            state.lb_pair.reserve_x,
            state.lb_pair.reserve_y,
            state.lb_pair.oracle,
        ];
        if state.bitmap_ext_present {
            accounts.push(state.bitmap_ext_key);
        }
        accounts.extend_from_slice(bin_array_keys);
        accounts
    }

    fn optional_bitmap_extension(
        &self,
        state: &QuoteState,
        view: &SnapshotView,
    ) -> ArbResult<Option<BinArrayBitmapExtension>> {
        if !state.bitmap_ext_present {
            return Ok(None);
        }
        self.decode_bitmap_extension(view.require(&state.bitmap_ext_key)?)
            .map(Some)
    }

    /// Depth profile from the bin ladder: walks bins from the active price
    /// point in swap direction across the loaded bin arrays, and sums the
    /// input each bin consumes to fully hand out its output-side liquidity
    /// (`bin.price` is X-raw per Y-raw in Q64.64, exactly as the official
    /// quote's `Bin::get_amount_in` consumes it, so the sum has quote
    /// parity up to per-bin ceiling rounding).
    ///
    /// The marginal rate is the exact output-per-input rate of the first
    /// non-empty bin; it ignores swap and transfer fees, so it upper-bounds
    /// the realized rate and is only used as a sizing hint, never a quote.
    fn bin_ladder_depth(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<PoolDepth> {
        let state = self.load_quote_state(pool, view, swap_for_y).ok()?;
        let boundaries = self.bin_ladder_boundaries_from_state(&state, swap_for_y)?;
        let first = boundaries.first()?;
        let last = boundaries.last()?;
        Some(PoolDepth {
            absorbable_input: last.cumulative_input,
            marginal_rate: first.marginal_rate,
            first_step_depth: u64::try_from(first.segment_input).ok()?,
            step_bps: state.lb_pair.bin_step,
        })
    }

    /// Return cumulative input thresholds after each non-empty bin. These are
    /// candidate-generation hints only; the official SDK quote validates every
    /// candidate and remains authoritative for fees and integer rounding.
    fn bin_ladder_boundaries(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<Vec<DepthBoundary>> {
        let state = self.load_quote_state(pool, view, swap_for_y).ok()?;
        self.bin_ladder_boundaries_from_state(&state, swap_for_y)
    }

    /// Shared traversal for depth summaries and BAMOS boundary candidates.
    /// It walks only the BinArrays already hydrated in this snapshot, jumping
    /// across uninitialized gaps to match `commons::quote_exact_in`.
    fn bin_ladder_boundaries_from_state(
        &self,
        state: &QuoteState,
        swap_for_y: SwapForY,
    ) -> Option<Vec<DepthBoundary>> {
        let active_id = state.lb_pair.active_id;
        let bin_step = state.lb_pair.bin_step;
        let active_array_idx = i64::from(BinArray::bin_id_to_bin_array_index(active_id).ok()?);
        if state.bin_arrays.is_empty() {
            return None;
        }

        let mut ordered: Vec<&BinArray> = state
            .bin_arrays
            .values()
            .filter(|arr| {
                if swap_for_y.0 {
                    arr.index <= active_array_idx
                } else {
                    arr.index >= active_array_idx
                }
            })
            .collect();
        if swap_for_y.0 {
            ordered.sort_unstable_by_key(|a| std::cmp::Reverse(a.index));
        } else {
            ordered.sort_unstable_by_key(|a| a.index);
        }

        let bins_per_array = i32::try_from(MAX_BIN_PER_ARRAY).ok()?;
        let mut cumulative_input = 0u128;
        let mut boundaries = Vec::new();
        for bin_array in ordered {
            let arr_idx_i32 = i32::try_from(bin_array.index).ok()?;
            let lower_bin = arr_idx_i32.checked_mul(bins_per_array)?;
            let upper_bin = lower_bin.checked_add(bins_per_array - 1)?;
            let (mut bin_id, end_bin, step) = if swap_for_y.0 {
                let start = if bin_array.index == active_array_idx {
                    active_id.min(upper_bin)
                } else {
                    upper_bin
                };
                (start, lower_bin, -1i32)
            } else {
                let start = if bin_array.index == active_array_idx {
                    active_id.max(lower_bin)
                } else {
                    lower_bin
                };
                (start, upper_bin, 1i32)
            };

            loop {
                let bin = bin_array.get_bin(bin_id).ok()?;
                let price = if bin.price == 0 {
                    get_price_from_id(bin_id, bin_step).ok()?
                } else {
                    bin.price
                };
                let out_amount = if swap_for_y.0 {
                    bin.amount_y
                } else {
                    bin.amount_x
                };
                if out_amount > 0 && price > 0 {
                    let (marginal_rate, input_for_bin) =
                        bin_rate_and_input(swap_for_y.0, out_amount, price)?;
                    cumulative_input = cumulative_input.checked_add(input_for_bin)?;
                    boundaries.push(DepthBoundary {
                        cumulative_input,
                        segment_input: input_for_bin,
                        segment_output: u128::from(out_amount),
                        marginal_rate,
                    });
                }
                if bin_id == end_bin {
                    break;
                }
                bin_id = bin_id.checked_add(step)?;
            }
        }
        (!boundaries.is_empty()).then_some(boundaries)
    }
}

struct QuoteState {
    lb_pair: LbPair,
    token_programs: [Pubkey; 2],
    bitmap_ext_key: Pubkey,
    bitmap_ext_present: bool,
    bin_array_keys: Vec<Pubkey>,
    bin_arrays: HashMap<Pubkey, BinArray>,
    mint_x: Account,
    mint_y: Account,
}

/// The pinned commons quote exposes gross trading fee plus its protocol
/// subset. Keep only the non-protocol share in ProtocolQuote::fee.
fn non_protocol_fee(total_fee: u64, protocol_fee: u64) -> ArbResult<u64> {
    total_fee.checked_sub(protocol_fee).ok_or_else(|| {
        ArbError::Protocol(format!(
            "dlmm: protocol fee {protocol_fee} exceeds gross trading fee {total_fee}"
        ))
    })
}

/// Marginal rate (raw output per raw input, exact `num / den`) and the raw
/// input that fully consumes `out_amount` at one bin priced `price`
/// (Q64.64 Y-raw per X-raw, matching `Bin::get_amount_in/out` semantics,
/// with ceiling rounding so the sum is an upper bound of absorbable input).
/// Swap and transfer fees are excluded (upper bound of the realized rate).
fn bin_rate_and_input(
    swap_for_y: bool,
    out_amount: u64,
    price: u128,
) -> Option<((u128, u128), u128)> {
    let q64_one: u128 = 1u128 << 64;
    let out = u128::from(out_amount);
    if swap_for_y {
        // X in -> Y out: out_y = in_x * price / 2^64, so the rate is
        // price / 2^64 Y-raw per X-raw and in_x = out_y * 2^64 / price.
        let in_consumed = arb_math::mul_div_ceil(out, q64_one, price).ok()?;
        Some(((price, q64_one), in_consumed))
    } else {
        // Y in -> X out: out_x = in_y * 2^64 / price, so the rate is
        // 2^64 / price X-raw per Y-raw and in_y = out_x * price / 2^64.
        let in_consumed = arb_math::mul_div_ceil(out, price, q64_one).ok()?;
        Some(((q64_one, price), in_consumed))
    }
}

impl DexAdapter for MeteoraDlmmAdapter {
    fn mechanism(&self, _pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
        PoolMechanism::SingleBinLadder
    }

    fn program_id(&self) -> Pubkey {
        self.program_id
    }

    fn pool_mints(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<TokenPair> {
        let lb_pair = self.decode_lb_pair(view.require(pool)?)?;
        Ok(TokenPair {
            x: lb_pair.token_x_mint,
            y: lb_pair.token_y_mint,
        })
    }

    fn depth_profile(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<PoolDepth> {
        self.bin_ladder_depth(pool, view, swap_for_y)
    }

    fn depth_boundaries(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<Vec<DepthBoundary>> {
        self.bin_ladder_boundaries(pool, view, swap_for_y)
    }

    fn discover_account_keys(
        &self,
        pool: &Pubkey,
        bootstrap: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> ArbResult<DiscoveredKeys> {
        let lb_pair = self.decode_lb_pair(bootstrap.require(pool)?)?;
        let (bitmap_ext_key, _) = derive_bin_array_bitmap_extension(*pool);
        let bitmap_ext = bootstrap
            .get(&bitmap_ext_key)
            .map(|s| self.decode_bitmap_extension(s))
            .transpose()?;
        if bootstrap
            .get(&bitmap_ext_key)
            .is_some_and(|snapshot| snapshot.pubkey != bitmap_ext_key)
        {
            return Err(ArbError::Protocol(format!(
                "bitmap extension snapshot key mismatch for {bitmap_ext_key}"
            )));
        }
        if bitmap_ext
            .as_ref()
            .is_some_and(|extension| extension.lb_pair != *pool)
        {
            return Err(ArbError::Protocol(format!(
                "bitmap extension {bitmap_ext_key} belongs to a different pool"
            )));
        }

        let mut required = vec![
            *pool,
            lb_pair.token_x_mint,
            lb_pair.token_y_mint,
            lb_pair.reserve_x,
            lb_pair.reserve_y,
            lb_pair.oracle,
        ];
        let mut optional = Vec::new();
        match self.required_bin_array_keys(pool, &lb_pair, bitmap_ext.as_ref(), swap_for_y) {
            Ok(bin_array_keys) => {
                if bitmap_ext.is_some() {
                    required.push(bitmap_ext_key);
                } else {
                    optional.push(bitmap_ext_key);
                }
                required.extend_from_slice(&bin_array_keys);
            }
            Err(ArbError::Risk(RiskRejection::MissingAccount(missing)))
                if missing == bitmap_ext_key.to_string() =>
            {
                required.push(bitmap_ext_key);
            }
            Err(other) => return Err(other),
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

        let max_take = u8::try_from(self.max_bin_arrays).unwrap_or(u8::MAX);
        let mut take_count = self.bin_array_take_count;
        let (state, bitmap_ext, required_accounts, spot_price_x64, quote) = loop {
            let state = self.load_quote_state_with_take(pool, view, swap_for_y, take_count)?;
            let bitmap_ext = self.optional_bitmap_extension(&state, view)?;
            let required_accounts =
                Self::required_account_list(pool, &state, &state.bin_array_keys);
            let clock = self.clock_from_view(view);

            let spot_price_x64 = {
                let active_id = state.lb_pair.active_id;
                let bin_step = state.lb_pair.bin_step;
                let raw_price = state
                    .bin_arrays
                    .values()
                    .find_map(|arr| arr.get_bin(active_id).ok())
                    .map(|b| b.price)
                    .filter(|&p| p > 0)
                    .or_else(|| get_price_from_id(active_id, bin_step).ok());
                raw_price.and_then(|p| {
                    if swap_for_y.0 {
                        Some(p)
                    } else {
                        arb_math::mul_div_floor(1u128 << 64, 1u128 << 64, p).ok()
                    }
                })
            };

            let loaded_count = state.bin_array_keys.len();
            let bin_arrays = state.bin_arrays.clone();
            match quote_exact_in(
                *pool,
                &state.lb_pair,
                amount_in,
                swap_for_y.0,
                bin_arrays,
                bitmap_ext.as_ref(),
                &clock,
                &state.mint_x,
                &state.mint_y,
            ) {
                Ok(q) => break (state, bitmap_ext, required_accounts, spot_price_x64, q),
                Err(e) => {
                    let msg = e.to_string();
                    if bitmap_ext.is_none() && msg.contains("BitmapExtensionAccountIsNotProvided") {
                        return Err(ArbError::Risk(RiskRejection::MissingAccount(
                            state.bitmap_ext_key.to_string(),
                        )));
                    }
                    if take_count < max_take
                        && loaded_count == usize::from(take_count)
                        && (msg.contains("Active bin array not found")
                            || msg.contains("not enough liquidity")
                            || msg.contains("Pool out of liquidity"))
                    {
                        take_count = take_count.saturating_mul(2).min(max_take);
                        continue;
                    }
                    return Err(protocol_err("dlmm quote_exact_in", e));
                }
            }
        };
        let _ = bitmap_ext;

        let execution_price_x64 = arb_math::mul_div_floor(
            u128::from(quote.amount_out),
            1u128 << 64,
            u128::from(amount_in),
        )
        .ok();
        let price_impact_bps = match (execution_price_x64, spot_price_x64) {
            (Some(exec), Some(spot)) if spot > 0 => {
                let diff = exec.abs_diff(spot);
                let num = diff
                    .checked_mul(10_000)
                    .and_then(|v| v.checked_add(spot / 2));
                match num {
                    Some(n) => i32::try_from(n / spot).ok(),
                    None => arb_math::mul_div_floor(diff, 10_000, spot)
                        .ok()
                        .and_then(|v| i32::try_from(v).ok()),
                }
            }
            _ => None,
        };

        let (input_mint, output_mint, input_mint_account, output_mint_account) = if swap_for_y.0 {
            (
                state.lb_pair.token_x_mint,
                state.lb_pair.token_y_mint,
                &state.mint_x,
                &state.mint_y,
            )
        } else {
            (
                state.lb_pair.token_y_mint,
                state.lb_pair.token_x_mint,
                &state.mint_y,
                &state.mint_x,
            )
        };
        let input_transfer_fee =
            calculate_transfer_fee_excluded_amount(input_mint_account, amount_in, view.clock.epoch)
                .map_err(|e| protocol_err("dlmm input transfer fee", e))?
                .transfer_fee;
        let output_transfer_fee = calculate_transfer_fee_included_amount(
            output_mint_account,
            quote.amount_out,
            view.clock.epoch,
        )
        .map_err(|e| protocol_err("dlmm output transfer fee", e))?
        .transfer_fee;
        let fee_mint = if state.lb_pair.fee_on_input(swap_for_y.0) {
            input_mint
        } else {
            output_mint
        };
        // commons::quote_exact_in returns the gross trading fee and its
        // protocol subset. The shared quote contract stores only the
        // non-protocol portion here.
        let non_protocol_fee = non_protocol_fee(quote.fee, quote.protocol_fee)?;

        let snapshot_refs: Vec<&AccountSnapshot> = required_accounts
            .iter()
            .map(|key| view.require(key))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(ProtocolQuote {
            amount_out: quote.amount_out,
            consumed_input: amount_in,
            fee: non_protocol_fee,
            fee_mint,
            protocol_fee: quote.protocol_fee,
            creator_fee: 0,
            creator_fee_mint: fee_mint,
            creator_fee_on_output: false,
            input_transfer_fee,
            output_transfer_fee,
            execution_price_x64,
            price_impact_bps,
            next_initialized_tick: None,
            swap_for_y,
            end_bin: None,
            traversed_aux_accounts: state.bin_array_keys.clone(),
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
        let amount_in = quote.consumed_input;
        if amount_in == 0 {
            return Err(ArbError::Protocol("quote consumed_input is zero".into()));
        }
        view.coherent(self.max_slot_skew)?;

        // Parity guard: the state this instruction is built from must be
        // bit-identical to the state the quote was computed from.
        let mut current_digests: Vec<(Pubkey, u64)> = quote
            .required_accounts
            .iter()
            .map(|key| {
                view.require(key)
                    .map(|s| (s.pubkey, s.data_digest()))
                    .map_err(ArbError::from)
            })
            .collect::<ArbResult<Vec<_>>>()?;
        current_digests.sort_unstable();
        if current_digests != quote.provenance.account_digests {
            return Err(ArbError::Protocol(
                "quote provenance drifted from current snapshot state; re-quote required".into(),
            ));
        }

        let take_count = u8::try_from(
            quote
                .traversed_aux_accounts
                .len()
                .max(usize::from(self.bin_array_take_count)),
        )
        .unwrap_or(u8::MAX);
        let state = self.load_quote_state_with_take(pool, view, quote.swap_for_y, take_count)?;
        let bin_arrays: Vec<Pubkey> = quote.traversed_aux_accounts.clone();
        if bin_arrays.len() > self.max_bin_arrays {
            return Err(ArbError::Risk(RiskRejection::BinArrayBound {
                need: bin_arrays.len(),
                max: self.max_bin_arrays,
            }));
        }

        let (event_authority, _bump) = derive_event_authority_pda();
        let uses_token_2022 = state.token_programs.iter().any(|p| *p != spl_token::ID);

        let bitmap_extension_account = if state.bitmap_ext_present {
            state.bitmap_ext_key
        } else {
            self.program_id
        };

        let mut accounts = if uses_token_2022 {
            Swap2Accounts {
                lb_pair: *pool,
                bin_array_bitmap_extension: Some(bitmap_extension_account),
                reserve_x: state.lb_pair.reserve_x,
                reserve_y: state.lb_pair.reserve_y,
                user_token_in: *user_token_in,
                user_token_out: *user_token_out,
                token_x_mint: state.lb_pair.token_x_mint,
                token_y_mint: state.lb_pair.token_y_mint,
                oracle: state.lb_pair.oracle,
                host_fee_in: Some(self.program_id),
                user: *user,
                token_x_program: state.token_programs[0],
                token_y_program: state.token_programs[1],
                memo_program: SPL_MEMO_PROGRAM_ID,
                event_authority,
                program: self.program_id,
            }
            .to_account_metas(None)
        } else {
            SwapAccounts {
                lb_pair: *pool,
                bin_array_bitmap_extension: Some(bitmap_extension_account),
                reserve_x: state.lb_pair.reserve_x,
                reserve_y: state.lb_pair.reserve_y,
                user_token_in: *user_token_in,
                user_token_out: *user_token_out,
                token_x_mint: state.lb_pair.token_x_mint,
                token_y_mint: state.lb_pair.token_y_mint,
                oracle: state.lb_pair.oracle,
                host_fee_in: Some(self.program_id),
                user: *user,
                token_x_program: state.token_programs[0],
                token_y_program: state.token_programs[1],
                event_authority,
                program: self.program_id,
            }
            .to_account_metas(None)
        };

        let data = if uses_token_2022 {
            Swap2 {
                amount_in,
                min_amount_out,
                remaining_accounts_info: RemainingAccountsInfo { slices: vec![] },
            }
            .data()
        } else {
            Swap {
                amount_in,
                min_amount_out,
            }
            .data()
        };

        for key in &bin_arrays {
            accounts.push(AccountMeta::new(*key, false));
        }

        Ok(Instruction {
            program_id: self.program_id,
            accounts,
            data,
        })
    }
}

#[cfg(test)]
mod fee_accounting_tests {
    use super::non_protocol_fee;

    #[test]
    fn protocol_fee_is_a_subset_of_gross_dlmm_fee() {
        assert_eq!(non_protocol_fee(100, 25).expect("valid split"), 75);
        assert_eq!(non_protocol_fee(25, 25).expect("all protocol"), 0);
        assert!(non_protocol_fee(25, 26).is_err());
    }
}
