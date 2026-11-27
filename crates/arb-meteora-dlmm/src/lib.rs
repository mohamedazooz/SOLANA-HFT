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

use arb_errors::{ArbError, ArbResult, ConfigError, DecodeError, RiskRejection};
use arb_protocol_interface::{DiscoveredKeys, DexAdapter, ProtocolQuote};
use arb_types::{
    now_unix_ns, AccountSnapshot, ClockContext, QuoteProvenance, SnapshotView, SwapForY, TokenPair,
};
use commons::dlmm::accounts::{BinArray, BinArrayBitmapExtension, LbPair};
use commons::dlmm::client::accounts::{Swap as SwapAccounts, Swap2 as Swap2Accounts};
use commons::dlmm::client::args::{Swap, Swap2};
use commons::dlmm::types::RemainingAccountsInfo;
use commons::dlmm::ID as DLMM_PROGRAM_ID;
use commons::{
    derive_bin_array_bitmap_extension, derive_event_authority_pda,
    get_bin_array_pubkeys_for_swap, pod_read_unaligned_skip_disc, quote_exact_in, LbPairExtension,
};
use anchor_lang::{InstructionData, ToAccountMetas};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;
use solana_sdk::account::Account;
use solana_sdk::clock::Clock;
use spl_token_2022::extension::{BaseStateWithExtensions, ExtensionType, StateWithExtensions};
use spl_token_2022::state::Mint;
use std::collections::HashMap;

/// SPL Memo program (v2), required as a named account by `swap2`.
const SPL_MEMO_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");

fn protocol_err(context: &str, e: anyhow::Error) -> ArbError {
    ArbError::Protocol(format!("{context}: {e}"))
}

/// Adapter for the Meteora DLMM program. [`DexAdapter`] implementation.
#[derive(Debug, Clone)]
pub struct MeteoraDlmmAdapter {
    program_id: Pubkey,
    /// How many bin arrays the official quote/ix builder walks ahead of the
    /// active one (`get_bin_array_pubkeys_for_swap` take count). The official
    /// CLI default is 3.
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

    /// Default mainnet adapter with the official CLI bounds.
    pub fn mainnet(max_slot_skew: u64) -> ArbResult<Self> {
        Self::new(Self::DEFAULT_PROGRAM_ID, 3, 4, max_slot_skew)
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
        pod_read_unaligned_skip_disc::<BinArrayBitmapExtension>(&snap.data)
            .map_err(|e| protocol_err("bitmap extension decode", e))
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

    fn required_bin_array_keys(
        &self,
        pool: &Pubkey,
        lb_pair: &LbPair,
        bitmap_ext: Option<&BinArrayBitmapExtension>,
        swap_for_y: SwapForY,
    ) -> ArbResult<Vec<Pubkey>> {
        let keys = get_bin_array_pubkeys_for_swap(
            *pool,
            lb_pair,
            bitmap_ext,
            swap_for_y.0,
            self.bin_array_take_count,
        )
        .map_err(|e| protocol_err("bin array derivation", e))?;

        if keys.len() > self.max_bin_arrays {
            return Err(ArbError::Risk(RiskRejection::BinArrayBound {
                need: keys.len(),
                max: self.max_bin_arrays,
            }));
        }
        if keys.is_empty() {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: no bin array with liquidity within take range {}",
                self.bin_array_take_count
            ))));
        }
        Ok(keys)
    }

    /// Convert a mint snapshot into the `solana_sdk::account::Account` shape
    /// the official quote function consumes. Rejects transfer hooks.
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
        let extension_types = unpacked.get_extension_types().unwrap_or_default();
        if extension_types.contains(&ExtensionType::TransferHook) {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "mint {} has a transfer-hook extension; hooks are not supported",
                snap.pubkey
            ))));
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
        let lb_pair = self.decode_lb_pair(view.require(pool)?)?;
        let token_programs = lb_pair
            .get_token_programs()
            .map_err(|e| protocol_err("token program flags", e))?;

        let (bitmap_ext_key, _) = derive_bin_array_bitmap_extension(*pool);
        let bitmap_ext = match view.get(&bitmap_ext_key) {
            Some(snap) => Some(self.decode_bitmap_extension(snap)?),
            None => None,
        };

        let bin_array_keys =
            self.required_bin_array_keys(pool, &lb_pair, bitmap_ext.as_ref(), swap_for_y)?;

        let mut bin_arrays = HashMap::with_capacity(bin_array_keys.len());
        for key in &bin_array_keys {
            let snap = view.require(key)?;
            let decoded = self.decode_bin_array(snap)?;
            bin_arrays.insert(*key, decoded);
        }

        let mint_x = self.mint_account_from_snapshot(
            view.require(&lb_pair.token_x_mint)?,
            &token_programs[0],
        )?;
        let mint_y = self.mint_account_from_snapshot(
            view.require(&lb_pair.token_y_mint)?,
            &token_programs[1],
        )?;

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

impl DexAdapter for MeteoraDlmmAdapter {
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

        let bin_array_keys = self.required_bin_array_keys(
            pool,
            &lb_pair,
            bitmap_ext.as_ref(),
            swap_for_y,
        )?;

        let mut required = vec![
            *pool,
            lb_pair.token_x_mint,
            lb_pair.token_y_mint,
            lb_pair.reserve_x,
            lb_pair.reserve_y,
            lb_pair.oracle,
        ];
        let mut optional = Vec::new();
        if bitmap_ext.is_some() {
            required.push(bitmap_ext_key);
        } else {
            optional.push(bitmap_ext_key);
        }
        required.extend_from_slice(&bin_array_keys);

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

        let state = self.load_quote_state(pool, view, swap_for_y)?;
        let bitmap_ext = self.optional_bitmap_extension(&state, view)?;
        let required_accounts = Self::required_account_list(pool, &state, &state.bin_array_keys);

        let quote = quote_exact_in(
            *pool,
            &state.lb_pair,
            amount_in,
            swap_for_y.0,
            state.bin_arrays,
            bitmap_ext.as_ref(),
            &self.clock_from_view(view),
            &state.mint_x,
            &state.mint_y,
        )
        .map_err(|e| protocol_err("dlmm quote_exact_in", e))?;

        let snapshot_refs: Vec<&AccountSnapshot> = required_accounts
            .iter()
            .map(|key| view.require(key))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(ProtocolQuote {
            amount_out: quote.amount_out,
            consumed_input: amount_in,
            fee: quote.fee,
            protocol_fee: quote.protocol_fee,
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

        let state = self.load_quote_state(pool, view, quote.swap_for_y)?;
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
            DLMM_PROGRAM_ID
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
                host_fee_in: Some(DLMM_PROGRAM_ID),
                user: *user,
                token_x_program: state.token_programs[0],
                token_y_program: state.token_programs[1],
                memo_program: SPL_MEMO_PROGRAM_ID,
                event_authority,
                program: DLMM_PROGRAM_ID,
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
                host_fee_in: Some(DLMM_PROGRAM_ID),
                user: *user,
                token_x_program: state.token_programs[0],
                token_y_program: state.token_programs[1],
                event_authority,
                program: DLMM_PROGRAM_ID,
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
