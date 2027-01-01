//! Raydium CLMM (AMM v3) adapter.
//!
//! Quote math is the exact port of `raydium-clmm/programs/amm/src`
//! (rev `6d7a0f82d2f293c553c69aaf943377367c6c4cc6`) in [`crate::clmm_math`]: tick bitmap + extension
//! navigation, `swap_internal` base-input walk, `compute_swap_step` rounding
//! directions, and `spilt_fees` fee splitting. Semantics enforced here mirror
//! the on-chain `swap_v2` instruction handler:
//! - `amount_calculate_specified = amount - transfer_fee(input_mint, amount)`
//!   for base-input swaps; the walk consumes the transfer-fee-net amount.
//! - the swapper receives `gross_out - transfer_fee(output_mint, gross_out)`.
//!   Raydium's `swap_v2` compares the minimum-output threshold against the
//!   post-transfer user token-account balance delta, so the threshold stays
//!   net of Token-2022 output transfer fees.
//! - dynamic-fee pools are quoted with Raydium's per-tick-spacing volatility
//!   accumulator, strict filter/decay windows, quadratic surcharge and 10% cap;
//!   disabled pools, unreached `open_time`, limit-order ticks, and walks needing
//!   an absent bitmap extension are rejected explicitly, never approximated.
//! - Swap instructions are built exclusively from state that was quoted; a
//!   digest drift between quote-time and build-time state is a hard error.

use arb_errors::{ArbError, ArbResult, ConfigError, DecodeError};
use arb_protocol_interface::{
    spl_mint_decimals, AdapterRejection, AnalyticCurveProfile, AnalyticCurveSegment, BoundaryFill,
    DepthBoundary, DexAdapter, DiscoveredKeys, MintIdentity, PoolDepth, PoolMechanism,
    ProtocolQuote,
};
use arb_types::{now_unix_ns, AccountSnapshot, QuoteProvenance, SnapshotView, SwapForY, TokenPair};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;

use crate::clmm_math::{
    clmm_swap_exact_base_input_with_limits, derive_bitmap_extension_pda, derive_tick_array_pda,
    first_initialized_tick_array_start_with_ext, get_delta_amounts_for_swap,
    get_sqrt_price_at_tick, next_initialized_tick_array_start_with_ext_cap, BoundaryRecord,
    ClmmAmmConfig, ClmmBitmapExtension, ClmmPoolState, ClmmSwapContext, ClmmTickArrayState,
    EXTENSION_NAV_CAP, MAX_SQRT_PRICE_X64, MAX_WALK_STEPS, MIN_SQRT_PRICE_X64, MIN_TICK,
};
use crate::u256::{wide_div_rem, wide_mul, U256};
use crate::{
    decode_mint_for_pool, support_mint_pda, token_account_details, transfer_fee,
    CLMM_OBSERVATION_POOL_ID_OFFSET, CLMM_OBSERVATION_STATE_LEN, CLMM_PROGRAM_ID, CLMM_SWAP_V2_IX,
};

const POOL_VAULT_SEED: &[u8] = b"pool_vault";
const OBSERVATION_SEED: &[u8] = b"observation";

/// SPL Memo program (v2), a named fixed account of `swap_v2`.
const SPL_MEMO_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");

/// Adapter for the Raydium CLMM program. [`DexAdapter`] implementation.
#[derive(Debug, Clone)]
pub struct RaydiumClmmAdapter {
    program_id: Pubkey,
    max_slot_skew: u64,
    /// Risk cap: never walk more tick arrays than this per swap.
    max_tick_arrays: usize,
    max_walk_steps: usize,
    extension_nav_cap: usize,
}

impl RaydiumClmmAdapter {
    /// Mainnet Raydium CLMM program id used by default.
    pub const DEFAULT_PROGRAM_ID: Pubkey = CLMM_PROGRAM_ID;

    /// Raydium CLMM devnet program id.
    pub const DEVNET_PROGRAM_ID: Pubkey =
        Pubkey::from_str_const("DRayAUgENGQBKVaX8owNhgzkEDyoHTGVEGHVJT1E9pfH");

    /// Creates an adapter for `program_id`, rejecting a zero tick-array cap.
    pub fn new(program_id: Pubkey, max_tick_arrays: usize, max_slot_skew: u64) -> ArbResult<Self> {
        if max_tick_arrays == 0 {
            return Err(ArbError::Config(ConfigError::InvalidValue {
                field: "max_tick_arrays",
                reason: "must be at least 1".into(),
            }));
        }
        Ok(Self {
            program_id,
            max_slot_skew,
            max_tick_arrays,
            max_walk_steps: MAX_WALK_STEPS,
            extension_nav_cap: EXTENSION_NAV_CAP,
        })
    }

    /// Overrides the tick-walk step and extension-navigation caps, rejecting
    /// a zero value for either limit.
    pub fn with_walk_limits(
        mut self,
        max_walk_steps: usize,
        extension_nav_cap: usize,
    ) -> ArbResult<Self> {
        if max_walk_steps == 0 || extension_nav_cap == 0 {
            return Err(ArbError::Config(ConfigError::InvalidValue {
                field: "raydium_clmm_walk_limits",
                reason: "max_walk_steps and extension_nav_cap must be >= 1".into(),
            }));
        }
        self.max_walk_steps = max_walk_steps;
        self.extension_nav_cap = extension_nav_cap;
        Ok(self)
    }

    /// Default mainnet adapter. Eight tick arrays cover 8 * 60 ticks of
    /// walkable range, matching the prefetch working set of the scanner.
    pub fn mainnet(max_slot_skew: u64) -> ArbResult<Self> {
        Self::new(Self::DEFAULT_PROGRAM_ID, 8, max_slot_skew)
    }

    /// Devnet adapter. Same tick-array working set as mainnet.
    pub fn devnet(max_slot_skew: u64) -> ArbResult<Self> {
        Self::new(Self::DEVNET_PROGRAM_ID, 8, max_slot_skew)
    }

    /// Decode and validate a raw `PoolState` snapshot.
    pub fn decode_pool(&self, snap: &AccountSnapshot) -> ArbResult<ClmmPoolState> {
        if snap.owner != self.program_id {
            return Err(ArbError::Decode(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: snap.owner.to_string(),
            }));
        }
        let state = ClmmPoolState::decode(&snap.data)?;
        // Raydium CLMM PoolState is a PDA over the config and ordered mint pair.
        // Validate the address against decoded on-chain state; never trust a
        // caller-supplied pool key merely because the account owner is correct.
        let seed_index = state.seed_index.to_le_bytes();
        let mut seeds: Vec<&[u8]> = vec![
            b"pool",
            state.amm_config.as_ref(),
            state.token_mint_0.as_ref(),
            state.token_mint_1.as_ref(),
        ];
        // Legacy pools use the original four seeds. Raydium's
        // create_customizable_pool_v2 adds a u16 little-endian seed only
        // when PoolState.seed_index != 0 (see upstream PoolState::seeds()).
        if state.seed_index != 0 {
            seeds.push(&seed_index);
        }
        let expected = Pubkey::find_program_address(&seeds, &self.program_id).0;
        if snap.pubkey != expected {
            return Err(ArbError::Decode(DecodeError::Malformed {
                field: "pool_state.pda",
                reason: format!(
                    "pool account {} is not the derived PoolState PDA {expected}",
                    snap.pubkey
                ),
            }));
        }
        Ok(state)
    }

    /// Decode and validate a raw `AmmConfig` snapshot.
    pub fn decode_amm_config(&self, snap: &AccountSnapshot) -> ArbResult<ClmmAmmConfig> {
        if snap.owner != self.program_id {
            return Err(ArbError::Decode(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: snap.owner.to_string(),
            }));
        }
        ClmmAmmConfig::decode(&snap.data)
    }

    /// Decode and validate a raw `TickArrayState` snapshot.
    pub fn decode_tick_array(&self, snap: &AccountSnapshot) -> ArbResult<ClmmTickArrayState> {
        if snap.owner != self.program_id {
            return Err(ArbError::Decode(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: snap.owner.to_string(),
            }));
        }
        let ta = ClmmTickArrayState::decode(&snap.data)?;
        // PDA relationship: the account key must be the tick-array PDA
        // derived from the decoded pool/start, on every load path (quote
        // and depth walks alike).
        let expected = derive_tick_array_pda(&ta.pool_id, ta.start_tick_index, &self.program_id);
        if snap.pubkey != expected {
            return Err(ArbError::Decode(DecodeError::Malformed {
                field: "tick_array",
                reason: format!(
                    "tick array {} is not the derived PDA {expected} for pool {} start {}",
                    snap.pubkey, ta.pool_id, ta.start_tick_index
                ),
            }));
        }
        Ok(ta)
    }

    /// Decode and validate a raw `TickArrayBitmapExtension` snapshot.
    pub fn decode_bitmap_extension(
        &self,
        pool: &Pubkey,
        snap: &AccountSnapshot,
    ) -> ArbResult<ClmmBitmapExtension> {
        if snap.owner != self.program_id {
            return Err(ArbError::Decode(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: snap.owner.to_string(),
            }));
        }
        let ext = ClmmBitmapExtension::decode(&snap.data)?;
        if ext.pool_id != *pool {
            return Err(ArbError::Decode(DecodeError::Malformed {
                field: "bitmap_extension",
                reason: format!("extension {} belongs to another pool", snap.pubkey),
            }));
        }
        // PDA relationship: the account key must be this pool's bitmap
        // extension PDA.
        let (expected, _) = derive_bitmap_extension_pda(pool, &self.program_id);
        if snap.pubkey != expected {
            return Err(ArbError::Decode(DecodeError::Malformed {
                field: "bitmap_extension",
                reason: format!(
                    "extension {} is not the derived PDA {expected} for pool {pool}",
                    snap.pubkey
                ),
            }));
        }
        Ok(ext)
    }

    fn pool(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<ClmmPoolState> {
        self.decode_pool(view.require(pool)?)
    }

    fn config(&self, state: &ClmmPoolState, view: &SnapshotView) -> ArbResult<ClmmAmmConfig> {
        self.decode_amm_config(view.require(&state.amm_config)?)
    }

    /// Bind the stored observation account to this pool. A PDA mismatch is
    /// accepted only when the live account is a program-owned ObservationState
    /// whose `pool_id` equals the pool key.
    fn validate_observation_binding(
        &self,
        pool: &Pubkey,
        state: &ClmmPoolState,
        observation: &AccountSnapshot,
    ) -> ArbResult<()> {
        if observation.data.len() < CLMM_OBSERVATION_STATE_LEN {
            return Err(ArbError::Decode(DecodeError::TooShort {
                need: CLMM_OBSERVATION_STATE_LEN,
                got: observation.data.len(),
            }));
        }
        let pool_id_bytes: [u8; 32] = observation.data
            [CLMM_OBSERVATION_POOL_ID_OFFSET..CLMM_OBSERVATION_POOL_ID_OFFSET + 32]
            .try_into()
            .map_err(|_| {
                ArbError::Decode(DecodeError::Malformed {
                    field: "observation.pool_id",
                    reason: "observation pool_id bytes are truncated".into(),
                })
            })?;
        let pool_id = Pubkey::new_from_array(pool_id_bytes);
        if pool_id != *pool {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: CLMM observation {} belongs to pool {pool_id}",
                state.observation_key
            ))
            .into());
        }
        let _canonical_observation =
            Pubkey::find_program_address(&[OBSERVATION_SEED, pool.as_ref()], &self.program_id).0;
        Ok(())
    }

    /// Mint snapshot bytes + owning token program. CLMM pools carry no
    /// per-side token program in their state; the swap instruction always
    /// passes both SPL token programs, so the mint's on-chain owner decides.
    fn mint_bytes<'a>(
        &self,
        mint: &Pubkey,
        view: &'a SnapshotView,
    ) -> ArbResult<(&'a [u8], Pubkey)> {
        let snap = view.require(mint)?;
        if snap.owner != spl_token::ID && snap.owner != spl_token_2022::ID {
            return Err(ArbError::Decode(DecodeError::Owner {
                expected: "spl_token | spl_token_2022".into(),
                actual: snap.owner.to_string(),
            }));
        }
        let (account_data, _mint) =
            decode_mint_for_pool(snap, &snap.owner, &self.program_id, view)?;
        Ok((account_data, snap.owner))
    }

    /// Bitmap extension PDA + decoded content when the account exists in the
    /// view. Absent extension is `Ok(None)`: the walk only fails later if the
    /// pool geometry actually needs it.
    fn bitmap_extension(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
    ) -> ArbResult<Option<(Pubkey, ClmmBitmapExtension)>> {
        let (ext_key, _bump) = derive_bitmap_extension_pda(pool, &self.program_id);
        match view.get(&ext_key) {
            Some(snap) => Ok(Some((ext_key, self.decode_bitmap_extension(pool, snap)?))),
            None => Ok(None),
        }
    }

    /// Load pool + config + mints + vaults from the view, rejecting
    /// explicitly on anything missing, disabled, or unsupported.
    fn load_quote_state<'a>(
        &self,
        pool: &Pubkey,
        view: &'a SnapshotView,
    ) -> ArbResult<QuoteState<'a>> {
        let state = self.pool(pool, view)?;
        // Reject before any quote. `true` only forces the match; an unknown
        // byte fails for every direction.
        state.is_fee_on_input(true)?;
        if !state.swap_enabled() {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: swap disabled by status bitmask"
            ))
            .into());
        }
        // On-chain `require_gt!(block_timestamp, pool_state.open_time)`.
        if view.clock.unix_timestamp <= i64::try_from(state.open_time).unwrap_or(i64::MAX) {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: open_time {} not reached",
                state.open_time
            ))
            .into());
        }
        let config = self.config(&state, view)?;
        let (mint_0_bytes, mint_0_program) = self.mint_bytes(&state.token_mint_0, view)?;
        let (mint_1_bytes, mint_1_program) = self.mint_bytes(&state.token_mint_1, view)?;
        let expected_vault_0 = Pubkey::find_program_address(
            &[POOL_VAULT_SEED, pool.as_ref(), state.token_mint_0.as_ref()],
            &self.program_id,
        )
        .0;
        let expected_vault_1 = Pubkey::find_program_address(
            &[POOL_VAULT_SEED, pool.as_ref(), state.token_mint_1.as_ref()],
            &self.program_id,
        )
        .0;
        if state.token_vault_0 != expected_vault_0 || state.token_vault_1 != expected_vault_1 {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: CLMM vault PDA mismatch (expected {expected_vault_0}/{expected_vault_1}, got {}/{})",
                state.token_vault_0, state.token_vault_1
            ))
            .into());
        }

        let vault_0 = view.require(&state.token_vault_0)?;
        let vault_1 = view.require(&state.token_vault_1)?;
        let (vault_0_key, vault_0_authority, _, vault_0_state) = token_account_details(vault_0)?;
        let (vault_1_key, vault_1_authority, _, vault_1_state) = token_account_details(vault_1)?;
        if vault_0_key != state.token_mint_0 || vault_1_key != state.token_mint_1 {
            return Err(
                AdapterRejection::PoolState(format!("pool {pool}: vault mint mismatch")).into(),
            );
        }
        if vault_0.owner != mint_0_program || vault_1.owner != mint_1_program {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: vault token program mismatch"
            ))
            .into());
        }
        // Raydium CLMM vaults are owned by this pool-state account, not by
        // the program-wide CPMM authority PDA.
        if vault_0_authority != *pool || vault_1_authority != *pool {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: CLMM vault authority must equal the pool-state key"
            ))
            .into());
        }
        if vault_0_state != spl_token_2022::state::AccountState::Initialized
            || vault_1_state != spl_token_2022::state::AccountState::Initialized
        {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: CLMM vault is uninitialized or frozen"
            ))
            .into());
        }
        // The observation account must be owned by this program and bound to
        // this pool. The canonical PDA is `["observation", pool]`, but live
        // pools can store a program-owned ObservationState whose `pool_id`
        // matches even when that PDA account was never created.
        let observation = view.require(&state.observation_key)?;
        if observation.owner != self.program_id {
            return Err(ArbError::Decode(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: observation.owner.to_string(),
            }));
        }
        self.validate_observation_binding(pool, &state, observation)?;

        Ok(QuoteState {
            pool: state,
            config,
            mint_0_bytes,
            mint_1_bytes,
        })
    }

    /// Initialized tick-array start indices in swap direction, from the
    /// first initialized array up to `max` (mirrors
    /// `get_first_initialized_tick_array` + repeated
    /// `next_initialized_tick_array_start_index`).
    fn tick_array_starts_in_direction(
        &self,
        _pool: &Pubkey,
        state: &ClmmPoolState,
        ext: Option<&ClmmBitmapExtension>,
        zero_for_one: bool,
        max: usize,
    ) -> ArbResult<TickArrayWalk> {
        let spacing = state.tick_spacing;
        let (initialized, first) = match first_initialized_tick_array_start_with_ext(state, ext) {
            Ok(pair) => pair,
            Err(error)
                if ext.is_none() && error.to_string().contains("tick-array bitmap extension") =>
            {
                return Ok(TickArrayWalk {
                    starts: Vec::new(),
                    requires_bitmap_extension: true,
                });
            }
            Err(error) => return Err(error),
        };
        // Align with analytic_curve_profile: when a zero-for-one walk sits
        // exactly on `get_sqrt_price_at_tick(tick_current)`, the on-chain
        // walker has already crossed that tick and begins at the preceding
        // tick. If that tick belongs to the previous tick array, the walk
        // must start there, not in the array containing `tick_current`.
        let effective_tick = match effective_current_tick(state, zero_for_one) {
            Some(tick) => tick,
            None => {
                return Ok(TickArrayWalk {
                    starts: Vec::new(),
                    requires_bitmap_extension: false,
                });
            }
        };
        let current_start = ClmmTickArrayState::get_array_start_index(effective_tick, spacing);
        let first = if initialized && first == current_start {
            first
        } else {
            // Uninitialized current array (or the aligned preceding array
            // differs from the initialized one containing tick_current):
            // probe for the next initialized array in the walk direction.
            // When initialized but misaligned we probe from `first` (the
            // initialized array at/above the effective tick) so the
            // preceding array itself is not skipped.
            let probe_from = if initialized { first } else { current_start };
            match next_initialized_tick_array_start_with_ext_cap(
                state.tick_array_bitmap,
                spacing,
                ext,
                probe_from,
                zero_for_one,
                self.extension_nav_cap,
            ) {
                Ok(Some(next)) => next,
                Ok(None) => {
                    return Ok(TickArrayWalk {
                        starts: Vec::new(),
                        requires_bitmap_extension: false,
                    });
                }
                Err(error)
                    if ext.is_none()
                        && error.to_string().contains("tick-array bitmap extension") =>
                {
                    return Ok(TickArrayWalk {
                        starts: Vec::new(),
                        requires_bitmap_extension: true,
                    });
                }
                Err(error) => return Err(error),
            }
        };
        let mut starts = vec![first];
        let mut requires_bitmap_extension = false;
        while starts.len() < max {
            let last = match starts.last() {
                Some(last) => *last,
                None => break,
            };
            match next_initialized_tick_array_start_with_ext_cap(
                state.tick_array_bitmap,
                spacing,
                ext,
                last,
                zero_for_one,
                self.extension_nav_cap,
            ) {
                Ok(Some(next)) => starts.push(next),
                Ok(None) => break,
                Err(error)
                    if ext.is_none()
                        && error.to_string().contains("tick-array bitmap extension") =>
                {
                    // Keep all default-bitmap arrays already found. Discovery
                    // will fetch the extension and run this walk again.
                    requires_bitmap_extension = true;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(TickArrayWalk {
            starts,
            requires_bitmap_extension,
        })
    }
    fn tick_array_pdas(&self, pool: &Pubkey, starts: &[i32]) -> Vec<Pubkey> {
        starts
            .iter()
            .map(|&s| derive_tick_array_pda(pool, s, &self.program_id))
            .collect()
    }
}

/// Directional tick-array enumeration and its hydration state. A partial
/// list is useful for discovery, but it is not proof that the direction is
/// exhausted when the bitmap extension has not yet been fetched.
struct TickArrayWalk {
    starts: Vec<i32>,
    requires_bitmap_extension: bool,
}
struct QuoteState<'a> {
    pool: ClmmPoolState,
    config: ClmmAmmConfig,
    mint_0_bytes: &'a [u8],
    mint_1_bytes: &'a [u8],
}

/// Base pool account set whose digests form the quote provenance.
fn digest_keys(pool: &Pubkey, state: &ClmmPoolState) -> Vec<Pubkey> {
    vec![
        *pool,
        state.amm_config,
        state.observation_key,
        state.token_mint_0,
        state.token_mint_1,
        state.token_vault_0,
        state.token_vault_1,
    ]
}

impl RaydiumClmmAdapter {
    fn record_tick_capacities(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        state: &ClmmPoolState,
        extension: Option<&ClmmBitmapExtension>,
        zero_for_one: bool,
        out: &mut [u128],
    ) -> BoundaryFill {
        out.fill(0);
        let Ok(config) = self
            .load_quote_state(pool, view)
            .map(|loaded| loaded.config)
        else {
            return BoundaryFill::unsupported_only();
        };
        let mut loader = |start: i32| -> ArbResult<ClmmTickArrayState> {
            let key = derive_tick_array_pda(pool, start, &self.program_id);
            self.decode_tick_array(view.require(&key)?)
        };
        let mut ctx = ClmmSwapContext {
            pool: state,
            pool_key: pool,
            config,
            extension,
            load_tick_array: &mut loader,
            max_tick_arrays: self.max_tick_arrays,
            unix_timestamp: view.clock.unix_timestamp,
            depth_mode: true,
            boundaries: Some(BoundaryRecord::into_slice(out)),
        };
        let sqrt_price_limit = if zero_for_one {
            MIN_SQRT_PRICE_X64 + 1
        } else {
            MAX_SQRT_PRICE_X64 - 1
        };
        let probe = u64::MAX / 4;
        let walk_res = clmm_swap_exact_base_input_with_limits(
            &mut ctx,
            probe,
            sqrt_price_limit,
            zero_for_one,
            self.max_walk_steps,
            self.extension_nav_cap,
        );
        let record = ctx
            .boundaries
            .unwrap_or_else(|| BoundaryRecord::into_slice(&mut []));
        if walk_res.is_err() && record.len == 0 && !record.truncated {
            return BoundaryFill::unsupported_only();
        }
        BoundaryFill {
            written: record.len,
            truncated: record.truncated,
            unsupported: walk_res.is_err(),
        }
    }
}

impl DexAdapter for RaydiumClmmAdapter {
    fn analytic_curve_profile_rejection_reason(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<String> {
        let loaded = match self.load_quote_state(pool, view) {
            Ok(loaded) => loaded,
            Err(error) => {
                return Some(format!(
                    "CLMM quote-state hydration/validation failed: {error}"
                ));
            }
        };
        let state = &loaded.pool;
        if state.liquidity == 0 {
            return Some("CLMM has zero active liquidity at the snapshot tick".into());
        }
        if state.dynamic_fee_enabled {
            return Some(
                "Raydium CLMM dynamic fee is enabled; the current analytical curve does not model its amount/state dependence"
                    .into(),
            );
        }
        if loaded.config.trade_fee_rate >= 1_000_000 {
            return Some("CLMM configured trade fee consumes all input".into());
        }
        let epoch = view.clock.epoch;
        let (input_mint, output_mint) = if swap_for_y.0 {
            (&loaded.mint_0_bytes, &loaded.mint_1_bytes)
        } else {
            (&loaded.mint_1_bytes, &loaded.mint_0_bytes)
        };
        let (input_mint_key, output_mint_key) = if swap_for_y.0 {
            (state.token_mint_0, state.token_mint_1)
        } else {
            (state.token_mint_1, state.token_mint_0)
        };
        let input_schedule = match crate::transfer_fee_schedule(input_mint, epoch) {
            Ok(schedule) => schedule,
            Err(error) => {
                return Some(format!(
                    "CLMM input Token-2022 fee schedule could not be decoded: {error}"
                ));
            }
        };
        if let Some((schedule_epoch, basis_points, maximum_fee)) = input_schedule {
            if basis_points > 0 && maximum_fee > 0 {
                return Some(format!(
                    "CLMM input mint {input_mint_key} has an active Token-2022 transfer-fee schedule (clock_epoch={epoch}, schedule_epoch={schedule_epoch}, basis_points={basis_points}, maximum_fee_raw={maximum_fee}); exact quote applies its amount-dependent ceil/cap fee, but analytical sizing rejects this unsegmented schedule"
                ));
            }
        }
        let output_schedule = match crate::transfer_fee_schedule(output_mint, epoch) {
            Ok(schedule) => schedule,
            Err(error) => {
                return Some(format!(
                    "CLMM output Token-2022 fee schedule could not be decoded: {error}"
                ));
            }
        };
        if let Some((schedule_epoch, basis_points, maximum_fee)) = output_schedule {
            if basis_points > 0 && maximum_fee > 0 {
                return Some(format!(
                    "CLMM output mint {output_mint_key} has an active Token-2022 transfer-fee schedule (clock_epoch={epoch}, schedule_epoch={schedule_epoch}, basis_points={basis_points}, maximum_fee_raw={maximum_fee}); exact quote applies its amount-dependent ceil/cap fee, but analytical sizing rejects this unsegmented schedule"
                ));
            }
        }
        let extension = match self.bitmap_extension(pool, view) {
            Ok(extension) => extension,
            Err(error) => {
                return Some(format!("CLMM bitmap extension is invalid: {error}"));
            }
        };
        let walk = match self.tick_array_starts_in_direction(
            pool,
            state,
            extension.as_ref().map(|(_, value)| value),
            swap_for_y.0,
            self.max_tick_arrays,
        ) {
            Ok(walk) => walk,
            Err(error) => {
                return Some(format!(
                    "CLMM directional tick-array bitmap walk failed: {error}"
                ));
            }
        };
        if walk.requires_bitmap_extension {
            return Some(
                "CLMM direction reaches the bitmap-extension range, but that extension account is absent from the coherent snapshot; no-liquidity has not been established"
                    .into(),
            );
        }
        let starts = walk.starts;
        if starts.is_empty() {
            return Some(
                "CLMM bitmap state contains no initialized tick array in the requested direction"
                    .into(),
            );
        }
        let arrays = match starts
            .iter()
            .map(|start| {
                let key = derive_tick_array_pda(pool, *start, &self.program_id);
                self.decode_tick_array(view.require(&key)?)
            })
            .collect::<ArbResult<Vec<_>>>()
        {
            Ok(arrays) => arrays,
            Err(error) => {
                return Some(format!(
                    "CLMM required TickArray hydration/decoding failed: {error}"
                ));
            }
        };
        if arrays
            .iter()
            .flat_map(|array| array.ticks.iter())
            .any(|tick| {
                tick.liquidity_gross > 0 && (tick.has_limit_orders() || !tick.has_liquidity())
            })
        {
            return Some(
                "CLMM contains initialized tick liquidity/order state unsupported by the analytical curve"
                    .into(),
            );
        }
        Some(
            "CLMM has no representable directional initialized-tick segment (walk is empty or curve arithmetic failed)"
                .into(),
        )
    }

    fn analytic_curve_profile(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<AnalyticCurveProfile> {
        let loaded = self.load_quote_state(pool, view).ok()?;
        let state = &loaded.pool;
        let zero_for_one = swap_for_y.0;
        if state.liquidity == 0 || state.dynamic_fee_enabled {
            return None;
        }
        let fee_rate = loaded.config.trade_fee_rate;
        if fee_rate >= 1_000_000 {
            return None;
        }
        let fee_keep = 1_000_000u128.checked_sub(u128::from(fee_rate))?;
        if fee_keep == 0 {
            return None;
        }

        // Amount-dependent Token-2022 transfer fees cannot be collapsed into
        // one rational segment. Reject until the exact epoch fee curve is
        // exposed as additional analytic segments.
        let epoch = view.clock.epoch;
        let (input_mint_bytes, output_mint_bytes) = if zero_for_one {
            (&loaded.mint_0_bytes, &loaded.mint_1_bytes)
        } else {
            (&loaded.mint_1_bytes, &loaded.mint_0_bytes)
        };
        if crate::transfer_fee_schedule(input_mint_bytes, epoch)
            .ok()?
            .is_some_and(|(_, bps, max_fee)| bps > 0 && max_fee > 0)
            || crate::transfer_fee_schedule(output_mint_bytes, epoch)
                .ok()?
                .is_some_and(|(_, bps, max_fee)| bps > 0 && max_fee > 0)
        {
            return None;
        }

        let extension = self.bitmap_extension(pool, view).ok()?;
        let walk = self
            .tick_array_starts_in_direction(
                pool,
                state,
                extension.as_ref().map(|(_, value)| value),
                zero_for_one,
                self.max_tick_arrays,
            )
            .ok()?;
        if walk.requires_bitmap_extension {
            return None;
        }
        let starts = walk.starts;
        if starts.is_empty() {
            return None;
        }
        let arrays = starts
            .iter()
            .map(|start| {
                let key = derive_tick_array_pda(pool, *start, &self.program_id);
                self.decode_tick_array(view.require(&key)?)
            })
            .collect::<ArbResult<Vec<_>>>()
            .ok()?;

        let fee_on_input = state.is_fee_on_input(zero_for_one).ok()?;
        let q64 = 1u128.checked_shl(64)?;
        let mut current_sqrt = state.sqrt_price_x64;
        let mut current_liquidity = state.liquidity;
        // On an exact tick boundary the on-chain walker has already crossed
        // that tick for zero_for_one and begins at the preceding tick.
        let mut current_tick = effective_current_tick(state, zero_for_one)?;
        let mut input_start = 0u128;
        let mut output_start = 0u128;
        let mut segments = Vec::new();
        let mut walked_ticks = 0usize;

        for array in &arrays {
            let is_current_array =
                ClmmTickArrayState::get_array_start_index(current_tick, state.tick_spacing)
                    == array.start_tick_index;
            let mut next_tick = if is_current_array {
                array.next_initialized_tick(current_tick, state.tick_spacing, zero_for_one)
            } else {
                array.first_initialized_tick(zero_for_one)
            };

            while let Some(tick_state) = next_tick {
                walked_ticks = walked_ticks.checked_add(1)?;
                if walked_ticks > self.max_walk_steps {
                    break;
                }
                // The transaction quote walker rejects limit-order ticks when
                // crossed. They are not representable by the MM curve model.
                // Also guard direction explicitly: at an array boundary the
                // first initialized tick in the current array can sit behind
                // the current sqrt price for a zero-for-one walk.
                if (zero_for_one && tick_state.tick >= current_tick)
                    || (!zero_for_one && tick_state.tick <= current_tick)
                {
                    break;
                }
                if tick_state.has_limit_orders() || !tick_state.has_liquidity() {
                    return None;
                }
                let target_sqrt = get_sqrt_price_at_tick(tick_state.tick).ok()?;
                let (input_net, output_gross) = if current_liquidity == 0 {
                    (0, 0)
                } else {
                    get_delta_amounts_for_swap(
                        current_sqrt,
                        target_sqrt,
                        current_liquidity,
                        zero_for_one,
                    )
                    .ok()?
                };

                if input_net > 0 && output_gross > 0 {
                    let input_capacity = if fee_on_input {
                        crate::u256::mul_div_ceil_256(
                            U256::from_u128(u128::from(input_net)),
                            1_000_000,
                            U256::from_u128(fee_keep),
                        )?
                    } else {
                        u128::from(input_net)
                    };
                    let output_net = if fee_on_input {
                        u128::from(output_gross)
                    } else {
                        let fee = crate::u256::mul_div_ceil_256(
                            U256::from_u128(u128::from(output_gross)),
                            u128::from(fee_rate),
                            U256::from_u128(1_000_000),
                        )?;
                        u128::from(output_gross).checked_sub(fee)?
                    };
                    if input_capacity == 0 || output_net == 0 {
                        return None;
                    }

                    let sqrt = U256::from_u128(current_sqrt);
                    let square = sqrt.checked_mul_u128(current_sqrt)?;
                    let price_q64 = if zero_for_one {
                        square.checked_shr(64)?
                    } else {
                        U256::from_u128(1).checked_shl(192)?.checked_div(square)?
                    };
                    if price_q64.hi != 0 || price_q64.lo == 0 {
                        return None;
                    }
                    let (marginal_rate_num, marginal_rate_den) =
                        marginal_rate_from_price_q64(price_q64.lo, fee_keep)?;

                    // Keep the virtual reserve exact as a rational. R = L/sqrt(P)
                    // for token0 input and L*sqrt(P) for token1 input.
                    let (virtual_num, virtual_den) = if zero_for_one {
                        reduce_product_ratio(current_liquidity, q64, current_sqrt)?
                    } else {
                        reduce_product_ratio(current_liquidity, current_sqrt, q64)?
                    };
                    let (virtual_input_reserve_num, virtual_input_reserve_den) = if fee_on_input {
                        reduce_product_ratio(
                            virtual_num,
                            1_000_000,
                            virtual_den.checked_mul(fee_keep)?,
                        )?
                    } else {
                        (virtual_num, virtual_den)
                    };

                    segments.push(AnalyticCurveSegment {
                        fee_rate: Some((u128::from(fee_rate), 1_000_000)),
                        volatility_fee_state: None,
                        input_start,
                        output_start,
                        input_capacity,
                        marginal_rate_num,
                        marginal_rate_den,
                        virtual_input_reserve_num,
                        virtual_input_reserve_den,
                    });
                    input_start = input_start.checked_add(input_capacity)?;
                    output_start = output_start.checked_add(output_net)?;
                }

                // Match swap.rs: liquidity_net is negated on zero_for_one.
                let liquidity_delta = if zero_for_one {
                    tick_state.liquidity_net.checked_neg()?
                } else {
                    tick_state.liquidity_net
                };
                current_liquidity = if liquidity_delta < 0 {
                    current_liquidity.checked_sub(liquidity_delta.unsigned_abs())?
                } else {
                    current_liquidity.checked_add(liquidity_delta.unsigned_abs())?
                };
                current_sqrt = target_sqrt;
                current_tick = if zero_for_one {
                    tick_state.tick.checked_sub(1)?
                } else {
                    tick_state.tick
                };
                next_tick =
                    array.next_initialized_tick(current_tick, state.tick_spacing, zero_for_one);
            }

            if walked_ticks > self.max_walk_steps {
                break;
            }
        }

        (!segments.is_empty()).then_some(AnalyticCurveProfile {
            segments,
            monotone_concave: true,
            // Account arrays can be capped by max_tick_arrays or omitted from
            // the coherent view. The optimizer only accepts this partial curve
            // if marginal profit has already turned non-positive at its edge.
            complete: false,
        })
    }

    fn mechanism(&self, _pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
        PoolMechanism::ConcentratedTick
    }

    fn program_id(&self) -> Pubkey {
        self.program_id
    }

    fn pool_mints(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<TokenPair> {
        let state = self.pool(pool, view)?;
        Ok(TokenPair {
            x: state.token_mint_0,
            y: state.token_mint_1,
        })
    }

    fn mint_identity(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        mint: &Pubkey,
    ) -> ArbResult<MintIdentity> {
        let state = self.pool(pool, view)?;
        if state.token_mint_0 != *mint && state.token_mint_1 != *mint {
            return Err(ArbError::Routing(format!(
                "pool {pool}: mint {mint} is not token_mint_0 or token_mint_1"
            )));
        }
        let (bytes, program) = self.mint_bytes(mint, view)?;
        Ok(MintIdentity {
            token_program: program,
            decimals: spl_mint_decimals(bytes)?,
        })
    }

    fn discover_account_keys(
        &self,
        pool: &Pubkey,
        bootstrap: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> ArbResult<DiscoveredKeys> {
        let state = self.pool(pool, bootstrap)?;
        let (ext_key, _bump) = derive_bitmap_extension_pda(pool, &self.program_id);
        let ext = bootstrap
            .get(&ext_key)
            .map(|s| self.decode_bitmap_extension(pool, s))
            .transpose()?;
        let mut required = digest_keys(pool, &state);
        // Discovery starts from a bootstrap view that may contain only the
        // pool. If the directional bitmap walk reaches the extension range,
        // return its PDA as optional so the caller can fetch it and repeat
        // discovery against the enriched snapshot. Do not fabricate an empty
        // extension or mark it as present: the quote walk still rejects a
        // genuinely missing extension when Raydium requires it.
        let walk = self.tick_array_starts_in_direction(
            pool,
            &state,
            ext.as_ref(),
            swap_for_y.0,
            self.max_tick_arrays,
        )?;
        let array_keys = self.tick_array_pdas(pool, &walk.starts);
        // Cross-check each derived tick-array key against the bootstrap
        // view: a key is required iff its account is already fetched,
        // otherwise it is optional (the caller fetches and repeats).
        let mut optional = Vec::new();
        for key in &array_keys {
            if bootstrap.get(key).is_some() {
                required.push(*key);
            } else {
                optional.push(*key);
            }
        }
        if ext.is_some() {
            required.push(ext_key);
        } else {
            optional.push(ext_key);
        }
        optional.push(support_mint_pda(&self.program_id, &state.token_mint_0));
        optional.push(support_mint_pda(&self.program_id, &state.token_mint_1));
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

        let loaded = self.load_quote_state(pool, view)?;
        let zero_for_one = swap_for_y.0;
        let epoch = view.clock.epoch;
        let (in_mint_bytes, out_mint_bytes) = if zero_for_one {
            (&loaded.mint_0_bytes, &loaded.mint_1_bytes)
        } else {
            (&loaded.mint_1_bytes, &loaded.mint_0_bytes)
        };

        // On-chain `exact_internal_v2`: the walk runs on the amount net of
        // the input-side transfer fee.
        let in_transfer_fee = transfer_fee(in_mint_bytes, epoch, amount_in)?;
        let amount_pool = amount_in.checked_sub(in_transfer_fee).ok_or_else(|| {
            AdapterRejection::PoolState(format!(
                "pool {pool}: input transfer fee exceeds input amount"
            ))
        })?;
        if amount_pool == 0 {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: input transfer fee consumes the entire amount"
            ))
            .into());
        }

        let ext = self.bitmap_extension(pool, view)?;
        let mut loader = |start: i32| -> ArbResult<ClmmTickArrayState> {
            let key = derive_tick_array_pda(pool, start, &self.program_id);
            let ta = self.decode_tick_array(view.require(&key)?)?;
            if ta.pool_id != *pool {
                return Err(ArbError::Decode(DecodeError::Malformed {
                    field: "tick_array",
                    reason: format!(
                        "tick array {} belongs to pool {}, expected {}",
                        key, ta.pool_id, pool
                    ),
                }));
            }
            if ta.start_tick_index != start {
                return Err(ArbError::Decode(DecodeError::Malformed {
                    field: "tick_array",
                    reason: format!(
                        "tick array {} start_tick_index {} does not match derived PDA start {}",
                        key, ta.start_tick_index, start
                    ),
                }));
            }
            Ok(ta)
        };
        let mut ctx = ClmmSwapContext {
            pool: &loaded.pool,
            pool_key: pool,
            config: loaded.config,
            extension: ext.as_ref().map(|(_, e)| e),
            load_tick_array: &mut loader,
            max_tick_arrays: self.max_tick_arrays,
            unix_timestamp: view.clock.unix_timestamp,
            depth_mode: false,
            boundaries: None,
        };
        let sqrt_price_limit = if zero_for_one {
            MIN_SQRT_PRICE_X64 + 1
        } else {
            MAX_SQRT_PRICE_X64 - 1
        };
        let outcome = clmm_swap_exact_base_input_with_limits(
            &mut ctx,
            amount_pool,
            sqrt_price_limit,
            zero_for_one,
            self.max_walk_steps,
            self.extension_nav_cap,
        )
        .map_err(ArbError::from)?;

        // RC-07: the walk may stop at the sqrt-price limit with input
        // unconsumed. Exact-in quotes must fail closed on a partial fill
        // instead of reporting the full requested input as consumed.
        let consumed_pool = if zero_for_one {
            outcome.amount_0
        } else {
            outcome.amount_1
        };
        if consumed_pool != amount_pool {
            return Err(ArbError::Protocol(format!(
                "pool {pool}: CLMM exact-in partial fill consumed {consumed_pool} of {amount_pool} pool input units at price limit"
            )));
        }

        let gross_out = if zero_for_one {
            outcome.amount_1
        } else {
            outcome.amount_0
        };
        // On-chain settle: the swapper receives the output net of the
        // output-side transfer fee.
        let out_transfer_fee = transfer_fee(out_mint_bytes, epoch, gross_out)?;
        let amount_out = gross_out.checked_sub(out_transfer_fee).ok_or_else(|| {
            ArbError::Protocol(format!("pool {pool}: output transfer fee exceeds output"))
        })?;
        // Raydium CLMM swap/swap_v2 rejects the instruction when either token
        // delta is zero (`TooSmallInputOrOutputAmount`, 6022).
        if amount_out == 0 || gross_out == 0 {
            return Err(ArbError::Protocol(format!(
                "pool {pool}: CLMM swap input or output amount is too small"
            )));
        }

        let protocol_fee = outcome
            .protocol_fee
            .checked_add(outcome.fund_fee)
            .ok_or_else(|| ArbError::Protocol("clmm: protocol fee overflow".into()))?;
        let lp_fee = outcome
            .trade_fee
            .checked_sub(protocol_fee)
            .ok_or_else(|| ArbError::Protocol("clmm: protocol fee exceeds trade fee".into()))?;
        let (input_mint, output_mint) = if zero_for_one {
            (loaded.pool.token_mint_0, loaded.pool.token_mint_1)
        } else {
            (loaded.pool.token_mint_1, loaded.pool.token_mint_0)
        };
        let fee_mint = if loaded.pool.is_fee_on_input(zero_for_one)? {
            input_mint
        } else {
            output_mint
        };

        let mut required_accounts = digest_keys(pool, &loaded.pool);
        if let Some((ext_key, _)) = &ext {
            required_accounts.push(*ext_key);
        }
        let array_keys = self.tick_array_pdas(pool, &outcome.tick_array_starts);
        required_accounts.extend_from_slice(&array_keys);

        let snapshot_refs: Vec<&AccountSnapshot> = required_accounts
            .iter()
            .map(|key| view.require(key))
            .collect::<Result<Vec<_>, _>>()?;

        let execution_price_x64 = arb_math::execution_price_x64(amount_out, amount_in);
        let spot_price_x64 = clmm_spot_price_x64(loaded.pool.sqrt_price_x64, zero_for_one);
        // Raydium SDK V2 defines CLMM price impact from the pool's terminal
        // sqrt price versus its initial spot price, not from average amountOut/amountIn.
        let price_impact_bps = clmm_price_impact_bps(
            loaded.pool.sqrt_price_x64,
            outcome.sqrt_price_end_x64,
            zero_for_one,
        );

        Ok(ProtocolQuote {
            amount_out,
            consumed_input: amount_in,
            fee: lp_fee,
            fee_mint,
            protocol_fee,
            // Raydium CLMM pool state at `6d7a0f82d2f293c553c69aaf943377367c6c4cc6` stores `pool_creator` and
            // protocol/fund fee buckets. There is no CPMM-style creator-fee
            // rate, so zero is a known absence.
            creator_fee: 0,
            creator_fee_mint: fee_mint,
            creator_fee_on_output: false,
            input_transfer_fee: in_transfer_fee,
            output_transfer_fee: out_transfer_fee,
            execution_price_x64,
            spot_price_x64,
            price_impact_bps,
            next_initialized_tick: outcome.next_initialized_tick,
            swap_for_y,
            end_bin: None,
            traversed_aux_accounts: array_keys,
            required_accounts,
            provenance: QuoteProvenance::from_snapshots(&view.clock, now_unix_ns(), snapshot_refs),
        })
    }

    fn depth_profile(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<PoolDepth> {
        let zero_for_one = swap_for_y.0;
        let loaded = self.load_quote_state(pool, view).ok()?;
        let state = &loaded.pool;
        if state.liquidity == 0 {
            return None;
        }

        // Marginal rate and step size: the exact first-step economics of
        // moving the price by one tick from the current point.
        let boundary_tick = if zero_for_one {
            if state.tick_current <= MIN_TICK {
                return None;
            }
            let floor = state.tick_current;
            if get_sqrt_price_at_tick(floor).ok()? == state.sqrt_price_x64 {
                floor - 1
            } else {
                floor
            }
        } else {
            state.tick_current + 1
        };
        let sqrt_target = get_sqrt_price_at_tick(boundary_tick).ok()?;
        let (in_one_tick, out_one_tick) = get_delta_amounts_for_swap(
            state.sqrt_price_x64,
            sqrt_target,
            state.liquidity,
            zero_for_one,
        )
        .ok()?;
        if in_one_tick == 0 || out_one_tick == 0 {
            return None;
        }
        let g = gcd(u128::from(in_one_tick), u128::from(out_one_tick));
        let marginal_rate = (u128::from(out_one_tick) / g, u128::from(in_one_tick) / g);

        // `step_bps` = floor(10_000 * (sqrt_t^2 - sqrt_c^2) / sqrt_c^2),
        // exact over 256-bit intermediates; sqrt prices are < 2^96 so all
        // products stay far below the 512-bit ceiling.
        let s_cur = U256::from_u128(state.sqrt_price_x64);
        let s_tgt = U256::from_u128(sqrt_target);
        // |sqrt_t^2 - sqrt_c^2| = |sqrt_t - sqrt_c| * (sqrt_t + sqrt_c): the
        // zfo direction moves the price down, so the raw difference underflows.
        let d = if s_tgt >= s_cur {
            s_tgt.checked_sub(s_cur)?
        } else {
            s_cur.checked_sub(s_tgt)?
        };
        let s_sum = s_tgt.checked_add(s_cur)?;
        let numerator = wide_mul(d.checked_mul_u128(10_000)?, s_sum);
        let denominator = s_cur.checked_mul_u128(state.sqrt_price_x64)?;
        let (q, _) = wide_div_rem(numerator, denominator)?;
        if q.hi != U256::ZERO || q.lo.hi != 0 {
            return None;
        }
        let step_bps = u16::try_from(q.lo.lo).ok()?;

        // Absorbable input: a capped walk in depth mode over the arrays
        // present in the view. Direction/array-budget exhaustion and a
        // missing extension end the walk with the partial consumption.
        let ext = self.bitmap_extension(pool, view).ok()?;
        let mut loader = |start: i32| -> ArbResult<ClmmTickArrayState> {
            let key = derive_tick_array_pda(pool, start, &self.program_id);
            self.decode_tick_array(view.require(&key)?)
        };
        let mut ctx = ClmmSwapContext {
            pool: state,
            pool_key: pool,
            config: loaded.config,
            extension: ext.as_ref().map(|(_, e)| e),
            load_tick_array: &mut loader,
            max_tick_arrays: self.max_tick_arrays,
            unix_timestamp: view.clock.unix_timestamp,
            depth_mode: true,
            boundaries: None,
        };
        let sqrt_price_limit = if zero_for_one {
            MIN_SQRT_PRICE_X64 + 1
        } else {
            MAX_SQRT_PRICE_X64 - 1
        };
        let probe_amount = u64::MAX / 4;
        let outcome = match clmm_swap_exact_base_input_with_limits(
            &mut ctx,
            probe_amount,
            sqrt_price_limit,
            zero_for_one,
            self.max_walk_steps,
            self.extension_nav_cap,
        ) {
            Ok(outcome) => outcome,
            Err(_) => return None,
        };
        let consumed = if zero_for_one {
            outcome.amount_0
        } else {
            outcome.amount_1
        };
        if consumed == 0 {
            return None;
        }

        Some(PoolDepth {
            absorbable_input: u128::from(consumed),
            marginal_rate,
            first_step_depth: in_one_tick,
            step_bps,
        })
    }

    /// Expose the first adjacent tick transition as a conservative
    /// boundary candidate. The exact CLMM swap walker remains authoritative;
    /// deeper initialized-tick boundaries are not synthesized until the adapter can
    /// expose each transition with quote-parity guarantees.
    fn depth_boundaries(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<Vec<DepthBoundary>> {
        let depth = self.depth_profile(pool, view, swap_for_y)?;
        let (rate_num, rate_den) = depth.rate()?;
        let segment_input = u128::from(depth.first_step_depth);
        let segment_output = crate::u256::mul_div_floor_256(
            crate::u256::U256::from_u128(segment_input),
            rate_num,
            crate::u256::U256::from_u128(rate_den),
        )?;
        (segment_input > 0 && segment_output > 0).then_some(vec![DepthBoundary {
            cumulative_input: segment_input,
            segment_input,
            segment_output,
            marginal_rate: (rate_num, rate_den),
        }])
    }

    /// Nearest initialized-tick capacities from the quote walk.
    ///
    /// Fixed-fee pools that the analytical curve can represent use that
    /// curve's cumulative segment ends, which are the same initialized-tick
    /// steps. Every other pool (dynamic fee, or a walk the curve refuses)
    /// records the quote walk directly. Neither path doubles
    /// `first_step_depth`.
    fn swap_boundary_capacities(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
        out: &mut [u128; 4],
    ) -> usize {
        self.swap_boundary_capacities_into(pool, view, swap_for_y, out)
            .written
    }

    fn swap_boundary_capacities_into(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
        out: &mut [u128],
    ) -> BoundaryFill {
        out.fill(0);
        if let Some(profile) = self.analytic_curve_profile(pool, view, swap_for_y) {
            return fill_boundary_capacities(
                profile
                    .segments
                    .iter()
                    .filter_map(|segment| segment.input_start.checked_add(segment.input_capacity)),
                out,
            );
        }
        let Ok(loaded) = self.load_quote_state(pool, view) else {
            return BoundaryFill::unsupported_only();
        };
        if loaded.pool.liquidity == 0 {
            return BoundaryFill::unsupported_only();
        }
        let extension = match self.bitmap_extension(pool, view) {
            Ok(extension) => extension,
            Err(_) => return BoundaryFill::unsupported_only(),
        };
        self.record_tick_capacities(
            pool,
            view,
            &loaded.pool,
            extension.as_ref().map(|(_, extension)| extension),
            swap_for_y.0,
            out,
        )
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
        let amount = quote.consumed_input;
        if amount == 0 {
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

        let state = self.pool(pool, view)?;
        let zero_for_one = quote.swap_for_y.0;
        let (input_vault, output_vault, input_mint, output_mint) = if zero_for_one {
            (
                state.token_vault_0,
                state.token_vault_1,
                state.token_mint_0,
                state.token_mint_1,
            )
        } else {
            (
                state.token_vault_1,
                state.token_vault_0,
                state.token_mint_1,
                state.token_mint_0,
            )
        };

        let (ext_key, _bump) = derive_bitmap_extension_pda(pool, &self.program_id);
        let ext_present = view.get(&ext_key).is_some();

        let mut accounts = vec![
            AccountMeta::new_readonly(*user, true),
            AccountMeta::new_readonly(state.amm_config, false),
            AccountMeta::new(*pool, false),
            AccountMeta::new(*user_token_in, false),
            AccountMeta::new(*user_token_out, false),
            AccountMeta::new(input_vault, false),
            AccountMeta::new(output_vault, false),
            AccountMeta::new(state.observation_key, false),
            AccountMeta::new_readonly(spl_token::ID, false),
            AccountMeta::new_readonly(spl_token_2022::ID, false),
            AccountMeta::new_readonly(SPL_MEMO_PROGRAM_ID, false),
            AccountMeta::new_readonly(input_mint, false),
            AccountMeta::new_readonly(output_mint, false),
        ];
        if ext_present {
            accounts.push(AccountMeta::new(ext_key, false));
        }
        for key in &quote.traversed_aux_accounts {
            accounts.push(AccountMeta::new(*key, false));
        }

        let sqrt_price_limit = if zero_for_one {
            MIN_SQRT_PRICE_X64 + 1
        } else {
            MAX_SQRT_PRICE_X64 - 1
        };
        // swap_v2 compares against the user's net output-account balance
        // delta after Token-2022 transfer fees. min_amount_out is already
        // expressed in those net receipt units; grossing it up would overstate
        // the threshold and reject valid swaps with output transfer fees.
        let mut data = CLMM_SWAP_V2_IX.to_vec();
        data.extend_from_slice(&amount.to_le_bytes());
        data.extend_from_slice(&min_amount_out.to_le_bytes());
        data.extend_from_slice(&sqrt_price_limit.to_le_bytes());
        data.push(1);

        Ok(Instruction {
            program_id: self.program_id,
            accounts,
            data,
        })
    }
}

fn fill_boundary_capacities(ends: impl Iterator<Item = u128>, out: &mut [u128]) -> BoundaryFill {
    out.fill(0);
    let mut count = 0usize;
    let mut last = 0u128;
    let mut truncated = false;
    for end in ends {
        if end == 0 || (count > 0 && end <= last) {
            continue;
        }
        if count == out.len() {
            truncated = true;
            break;
        }
        out[count] = end;
        last = end;
        count += 1;
    }
    BoundaryFill {
        written: count,
        truncated,
        unsupported: false,
    }
}

/// Tick the directional walker actually starts from. On an exact tick
/// boundary (`get_sqrt_price_at_tick(tick_current) == sqrt_price_x64`) a
/// zero-for-one walk has already crossed that tick on-chain and begins at
/// the preceding tick; every other case starts at `tick_current`.
/// `None` only when the preceding tick underflows (callers reject).
fn effective_current_tick(state: &ClmmPoolState, zero_for_one: bool) -> Option<i32> {
    if zero_for_one && get_sqrt_price_at_tick(state.tick_current).ok()? == state.sqrt_price_x64 {
        state.tick_current.checked_sub(1)
    } else {
        Some(state.tick_current)
    }
}

/// Marginal output/input rate for one analytic segment from the Q64.64
/// price derived above the U256 `current_sqrt^2` (zero-for-one:
/// `square >> 64` = floor((sqrt^2 / 2^128) * 2^64); inverse direction:
/// `2^192 / square`). The fee scaling `price_q64.lo * fee_keep /
/// (2^64 * 1_000_000)` is reduced through [`reduce_product_ratio`] so the
/// multiplication itself is exact checked integer math (gcd-stripped
/// before multiplying) instead of overflowing u128 for large prices.
/// Integer U256 inputs only — no floating point.
fn marginal_rate_from_price_q64(price_q64_lo: u128, fee_keep: u128) -> Option<(u128, u128)> {
    if price_q64_lo == 0 || fee_keep == 0 {
        return None;
    }
    let q64 = 1u128.checked_shl(64)?;
    reduce_product_ratio(price_q64_lo, fee_keep, q64.checked_mul(1_000_000)?)
}

fn reduce_ratio(mut numerator: u128, mut denominator: u128) -> Option<(u128, u128)> {
    if numerator == 0 || denominator == 0 {
        return None;
    }
    let divisor = gcd(numerator, denominator);
    numerator /= divisor;
    denominator /= divisor;
    Some((numerator, denominator))
}

fn reduce_product_ratio(mut a: u128, mut b: u128, mut denominator: u128) -> Option<(u128, u128)> {
    if a == 0 || b == 0 || denominator == 0 {
        return None;
    }
    let first = gcd(a, denominator);
    a /= first;
    denominator /= first;
    let second = gcd(b, denominator);
    b /= second;
    denominator /= second;
    reduce_ratio(a.checked_mul(b)?, denominator)
}

fn gcd(a: u128, b: u128) -> u128 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// Pre-swap marginal output/input price in Q64.64 from the initial sqrt price.
fn clmm_spot_price_x64(initial_sqrt_price_x64: u128, zero_for_one: bool) -> Option<u128> {
    if initial_sqrt_price_x64 == 0 {
        return None;
    }
    let squared =
        U256::from_u128(initial_sqrt_price_x64).checked_mul_u128(initial_sqrt_price_x64)?;
    if zero_for_one {
        let shifted = squared.checked_shr(64)?;
        (shifted.hi == 0).then_some(shifted.lo)
    } else {
        let two_pow_192 = U256 {
            lo: 0,
            hi: 1u128 << 64,
        };
        two_pow_192
            .checked_div_rem(squared)
            .and_then(|(quotient, _)| (quotient.hi == 0).then_some(quotient.lo))
    }
}

/// Exact integer price impact in basis points (`|(P_end - P_0) / P_0| * 10_000`,
/// rounded half-up) from initial and terminal Q64.64 sqrt prices.
fn clmm_price_impact_bps(
    initial_sqrt_price_x64: u128,
    terminal_sqrt_price_x64: u128,
    zero_for_one: bool,
) -> Option<i32> {
    if initial_sqrt_price_x64 == 0 || terminal_sqrt_price_x64 == 0 {
        return None;
    }
    let init_sq =
        U256::from_u128(initial_sqrt_price_x64).checked_mul_u128(initial_sqrt_price_x64)?;
    let term_sq =
        U256::from_u128(terminal_sqrt_price_x64).checked_mul_u128(terminal_sqrt_price_x64)?;
    let (mut diff, mut denom) = if zero_for_one {
        let d = if term_sq >= init_sq {
            term_sq.checked_sub(init_sq)?
        } else {
            init_sq.checked_sub(term_sq)?
        };
        (d, init_sq)
    } else {
        let d = if init_sq >= term_sq {
            init_sq.checked_sub(term_sq)?
        } else {
            term_sq.checked_sub(init_sq)?
        };
        (d, term_sq)
    };
    if denom.is_zero() {
        return None;
    }
    let scaled = match diff.checked_mul_u64(10_000) {
        Some(v) => v,
        None => {
            diff = diff.checked_shr(16)?;
            denom = denom.checked_shr(16)?;
            if denom.is_zero() {
                return None;
            }
            diff.checked_mul_u64(10_000)?
        }
    };
    let half = denom.checked_shr(1)?;
    let rounded_num = scaled.checked_add(half)?;
    let bps = rounded_num.checked_div(denom)?.to_u64_checked()?;
    i32::try_from(bps).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CLMM_AMM_CONFIG_DISC, CLMM_AMM_CONFIG_LEN, CLMM_BITMAP_EXTENSION_DISC,
        CLMM_BITMAP_EXTENSION_LEN, CLMM_POOL_DISC, CLMM_POOL_STATE_LEN, CLMM_TICK_ARRAY_DISC,
        CLMM_TICK_ARRAY_LEN,
    };
    use arb_types::{ClockContext, ProviderId, Slot, UnixTimestampNs, WriteVersion};
    use std::collections::HashMap;
    use std::sync::Arc;

    const SPACING: u16 = 10;

    fn snap(pubkey: Pubkey, owner: Pubkey, data: Vec<u8>) -> (Pubkey, AccountSnapshot) {
        (
            pubkey,
            AccountSnapshot {
                pubkey,
                owner,
                data: Arc::from(data.into_boxed_slice()),
                slot: Slot(7),
                write_version: WriteVersion(1),
                provider: ProviderId::new("test"),
                received_at_ns: UnixTimestampNs(0),
            },
        )
    }

    fn view(entries: Vec<(Pubkey, AccountSnapshot)>) -> SnapshotView {
        SnapshotView::new(
            ClockContext {
                slot: Slot(7),
                epoch: 0,
                unix_timestamp: 1_700_000_000,
            },
            entries.into_iter().collect::<HashMap<_, _>>(),
        )
    }

    fn view_of(entries: &[(Pubkey, AccountSnapshot)]) -> SnapshotView {
        view(entries.to_vec())
    }

    fn spl_mint_data(decimals: u8) -> Vec<u8> {
        let mut data = vec![0u8; 82];
        data[44] = decimals;
        data[45] = 1;
        data
    }

    fn token_2022_mint_with_transfer_fee(bps: u16) -> Vec<u8> {
        // StateWithExtensions::<Mint> layout: 82-byte base state, zero-padded
        // to Account::LEN (165), one AccountType::Mint byte, then TLV entries
        // of [type: u16][length: u16 incl. padding][value: length bytes].
        let mut data = spl_mint_data(6);
        data.resize(165, 0);
        data.push(1); // AccountType::Mint
        let ext_type = u16::from(spl_token_2022::extension::ExtensionType::TransferFeeConfig);
        data.extend_from_slice(&ext_type.to_le_bytes());
        // TransferFeeConfig value: 32 authority + 32 withheld-authority + 8
        // withheld + 2 * 18 TransferFee = 108 bytes, padded to 112.
        // get_extension::<TransferFeeConfig>() is pod_from_bytes: the stored
        // TLV length must be exactly the 108-byte packed size, no padding.
        let value_len = 108usize;
        data.extend_from_slice(&(value_len as u16).to_le_bytes());
        let mut cfg = vec![0u8; 90];
        // newer_transfer_fee (offset 90) decides the fee whenever
        // epoch >= newer.epoch, so the active fee goes there.
        cfg.extend_from_slice(&0u64.to_le_bytes());
        cfg.extend_from_slice(&u64::MAX.to_le_bytes());
        cfg.extend_from_slice(&bps.to_le_bytes());
        data.extend_from_slice(&cfg);
        data
    }

    fn token_account_data(mint: Pubkey, authority: Pubkey, amount: u64) -> Vec<u8> {
        let mut data = vec![0u8; 165];
        data[0..32].copy_from_slice(mint.as_ref());
        data[32..64].copy_from_slice(authority.as_ref());
        data[64..72].copy_from_slice(&amount.to_le_bytes());
        data[108] = 1; // AccountState::Initialized
        data
    }

    struct PoolFixture {
        pool_key: Pubkey,
        mint_0: Pubkey,
        mint_1: Pubkey,
        vault_0: Pubkey,
        vault_1: Pubkey,
        observation: Pubkey,
        ext_key: Pubkey,
        array_keys: Vec<Pubkey>,
    }

    fn pool_pda(amm_config: Pubkey, mint_0: Pubkey, mint_1: Pubkey) -> Pubkey {
        Pubkey::find_program_address(
            &[
                b"pool",
                amm_config.as_ref(),
                mint_0.as_ref(),
                mint_1.as_ref(),
            ],
            &crate::CLMM_PROGRAM_ID,
        )
        .0
    }

    fn bmp1024(bits: &[usize]) -> crate::clmm_math::bitmap::Bitmap1024 {
        let mut limbs = [0u64; 16];
        for &b in bits {
            limbs[b / 64] |= 1u64 << (b % 64);
        }
        crate::clmm_math::bitmap::Bitmap1024::from_limbs(limbs)
    }

    fn observation_data(pool: &Pubkey) -> Vec<u8> {
        let mut data = vec![0u8; crate::CLMM_OBSERVATION_STATE_LEN];
        data[crate::CLMM_OBSERVATION_POOL_ID_OFFSET..crate::CLMM_OBSERVATION_POOL_ID_OFFSET + 32]
            .copy_from_slice(pool.as_ref());
        data
    }

    fn bitmap_extension_data(pool: &Pubkey, positive: &[usize], negative: &[usize]) -> Vec<u8> {
        let mut data = vec![0u8; CLMM_BITMAP_EXTENSION_LEN];
        data[0..8].copy_from_slice(&CLMM_BITMAP_EXTENSION_DISC);
        data[8..40].copy_from_slice(pool.as_ref());
        let mut set512 = |at: usize, bits: &[usize]| {
            for &b in bits {
                let limb = b / 64;
                data[at + limb * 8..at + limb * 8 + 8]
                    .copy_from_slice(&((1u64 << (b % 64)).to_le_bytes()));
            }
        };
        for i in 0..14 {
            set512(40 + i * 64, positive);
        }
        for i in 0..14 {
            set512(936 + i * 64, negative);
        }
        data
    }

    #[allow(clippy::too_many_arguments)]
    fn pool_data(
        amm_config: Pubkey,
        mint_0: Pubkey,
        mint_1: Pubkey,
        vault_0: Pubkey,
        vault_1: Pubkey,
        observation: Pubkey,
        sqrt_price: u128,
        tick_current: i32,
        liquidity: u128,
        bitmap: crate::clmm_math::bitmap::Bitmap1024,
        status: u8,
        fee_on: u8,
        open_time: u64,
        dynamic_fee: bool,
    ) -> Vec<u8> {
        let mut data = vec![0u8; CLMM_POOL_STATE_LEN];
        data[0..8].copy_from_slice(&CLMM_POOL_DISC);
        data[9..41].copy_from_slice(amm_config.as_ref());
        data[73..105].copy_from_slice(mint_0.as_ref());
        data[105..137].copy_from_slice(mint_1.as_ref());
        data[137..169].copy_from_slice(vault_0.as_ref());
        data[169..201].copy_from_slice(vault_1.as_ref());
        data[201..233].copy_from_slice(observation.as_ref());
        data[235..237].copy_from_slice(&SPACING.to_le_bytes());
        data[237..253].copy_from_slice(&liquidity.to_le_bytes());
        data[253..269].copy_from_slice(&sqrt_price.to_le_bytes());
        data[269..273].copy_from_slice(&tick_current.to_le_bytes());
        data[389] = status;
        data[390] = fee_on;
        for (i, limb) in bitmap.limbs().iter().enumerate() {
            data[904 + i * 8..912 + i * 8].copy_from_slice(&limb.to_le_bytes());
        }
        data[1080..1088].copy_from_slice(&open_time.to_le_bytes());
        if dynamic_fee {
            // Exact packed DynamicFeeInfo field layout from Raydium's pool_fee.rs.
            data[1096..1098].copy_from_slice(&60u16.to_le_bytes());
            data[1098..1100].copy_from_slice(&3_600u16.to_le_bytes());
            data[1100..1102].copy_from_slice(&5_000u16.to_le_bytes());
            data[1102..1106].copy_from_slice(&1_000u32.to_le_bytes());
            data[1106..1110].copy_from_slice(&100_000u32.to_le_bytes());
            data[1110..1114].copy_from_slice(&0i32.to_le_bytes());
            data[1114..1118].copy_from_slice(&10_000u32.to_le_bytes());
            data[1118..1122].copy_from_slice(&10_000u32.to_le_bytes());
            data[1122..1130].copy_from_slice(&1_700_000_000u64.to_le_bytes());
        }
        data
    }

    fn config_data(trade_fee_rate: u32, protocol_fee_rate: u32, fund_fee_rate: u32) -> Vec<u8> {
        let mut data = vec![0u8; CLMM_AMM_CONFIG_LEN];
        data[0..8].copy_from_slice(&CLMM_AMM_CONFIG_DISC);
        data[8] = 255;
        data[9..11].copy_from_slice(&1u16.to_le_bytes());
        data[43..47].copy_from_slice(&protocol_fee_rate.to_le_bytes());
        data[47..51].copy_from_slice(&trade_fee_rate.to_le_bytes());
        data[53..57].copy_from_slice(&fund_fee_rate.to_le_bytes());
        data
    }

    fn tick_array_data(pool: &Pubkey, start: i32, ticks: &[(i32, i128)]) -> Vec<u8> {
        let mut data = vec![0u8; CLMM_TICK_ARRAY_LEN];
        data[0..8].copy_from_slice(&CLMM_TICK_ARRAY_DISC);
        data[8..40].copy_from_slice(pool.as_ref());
        data[40..44].copy_from_slice(&start.to_le_bytes());
        for (tick, net) in ticks {
            let i = usize::try_from((tick - start) / i32::from(SPACING)).expect("in array");
            let off = 44 + i * 168;
            data[off..off + 4].copy_from_slice(&tick.to_le_bytes());
            data[off + 4..off + 20].copy_from_slice(&net.to_le_bytes());
            let gross = (*net).unsigned_abs();
            data[off + 20..off + 36].copy_from_slice(&gross.to_le_bytes());
        }
        data
    }

    /// Synthetic pool: spacing 10, tick arrays at 0 / -600 / 600, all ticks
    /// carrying `LIQUIDITY_NET` in the walk direction, matching the
    /// `clmm_math` walk-test geometry.
    fn fixture(zero_for_one: bool, fee_on: u8) -> (PoolFixture, Vec<(Pubkey, AccountSnapshot)>) {
        let config_key = Pubkey::new_from_array([2u8; 32]);
        let mint_0 = Pubkey::new_from_array([3u8; 32]);
        let mint_1 = Pubkey::new_from_array([4u8; 32]);
        let pool_key = pool_pda(config_key, mint_0, mint_1);
        let vault_0 = Pubkey::find_program_address(
            &[b"pool_vault", pool_key.as_ref(), mint_0.as_ref()],
            &crate::CLMM_PROGRAM_ID,
        )
        .0;
        let vault_1 = Pubkey::find_program_address(
            &[b"pool_vault", pool_key.as_ref(), mint_1.as_ref()],
            &crate::CLMM_PROGRAM_ID,
        )
        .0;
        let observation = Pubkey::find_program_address(
            &[b"observation", pool_key.as_ref()],
            &crate::CLMM_PROGRAM_ID,
        )
        .0;
        let liquidity: u128 = 1_000_000_000_000_000;

        let sqrt = get_sqrt_price_at_tick(5).expect("sqrt");
        // Bits 510..514 mark arrays -1200..+1200 as initialized so discovery
        // and the depth probe can reach the third array without needing the
        // extension beyond the default-bitmap boundary.
        let bitmap = bmp1024(&[510, 511, 512, 513, 514]);
        let data = pool_data(
            config_key,
            mint_0,
            mint_1,
            vault_0,
            vault_1,
            observation,
            sqrt,
            5,
            liquidity,
            bitmap,
            0,
            fee_on,
            1_600_000_000,
            false,
        );
        let (ext_key, _bump) = derive_bitmap_extension_pda(&pool_key, &crate::CLMM_PROGRAM_ID);
        // Extension content is irrelevant to this fixture (the pool tick lives
        // inside the default-bitmap range); bits are kept small so every 512-bit
        // slot stays in bounds.
        let ext_data = bitmap_extension_data(&pool_key, &[100], &[100]);
        let starts = [0i32, -600, 600];
        let net: i128 = 500_000_000_000_000;
        let array_keys: Vec<Pubkey> = starts
            .iter()
            .map(|&s| derive_tick_array_pda(&pool_key, s, &crate::CLMM_PROGRAM_ID))
            .collect();

        let mut entries = vec![
            snap(pool_key, crate::CLMM_PROGRAM_ID, data),
            snap(
                config_key,
                crate::CLMM_PROGRAM_ID,
                config_data(10_000, 100_000, 50_000),
            ),
            snap(mint_0, spl_token::ID, spl_mint_data(9)),
            snap(mint_1, spl_token::ID, spl_mint_data(6)),
            snap(
                vault_0,
                spl_token::ID,
                token_account_data(mint_0, pool_key, 10_000_000_000),
            ),
            snap(
                vault_1,
                spl_token::ID,
                token_account_data(mint_1, pool_key, 20_000_000_000),
            ),
            snap(
                observation,
                crate::CLMM_PROGRAM_ID,
                observation_data(&pool_key),
            ),
            snap(ext_key, crate::CLMM_PROGRAM_ID, ext_data),
        ];
        for (i, &s) in starts.iter().enumerate() {
            let ticks: Vec<(i32, i128)> = (0..60)
                .map(|j| {
                    let tick = s + j * i32::from(SPACING);
                    let signed = if zero_for_one { -net } else { net };
                    (tick, signed)
                })
                .collect();
            entries.push(snap(
                array_keys[i],
                crate::CLMM_PROGRAM_ID,
                tick_array_data(&pool_key, s, &ticks),
            ));
        }

        (
            PoolFixture {
                pool_key,
                mint_0,
                mint_1,
                vault_0,
                vault_1,
                observation,
                ext_key,
                array_keys,
            },
            entries,
        )
    }

    fn adapter() -> RaydiumClmmAdapter {
        RaydiumClmmAdapter::mainnet(50).expect("adapter")
    }

    #[test]
    fn rejects_wrong_owner_and_short_data() {
        let a = adapter();
        let wrong = snap(
            Pubkey::new_from_array([1u8; 32]),
            Pubkey::new_from_array([9u8; 32]),
            vec![0u8; CLMM_POOL_STATE_LEN],
        );
        assert!(a.decode_pool(&wrong.1).is_err());
        let short = snap(
            Pubkey::new_from_array([1u8; 32]),
            crate::CLMM_PROGRAM_ID,
            vec![0u8; 100],
        );
        assert!(a.decode_pool(&short.1).is_err());

        let config = Pubkey::new_from_array([2u8; 32]);
        let mint_0 = Pubkey::new_from_array([3u8; 32]);
        let mint_1 = Pubkey::new_from_array([4u8; 32]);
        let canonical = pool_pda(config, mint_0, mint_1);
        let data = pool_data(
            config,
            mint_0,
            mint_1,
            Pubkey::new_from_array([5u8; 32]),
            Pubkey::new_from_array([6u8; 32]),
            Pubkey::new_from_array([7u8; 32]),
            get_sqrt_price_at_tick(5).unwrap(),
            5,
            1_000_000,
            bmp1024(&[512]),
            0,
            0,
            1_600_000_000,
            false,
        );
        let wrong_pda = snap(
            Pubkey::new_from_array([8u8; 32]),
            crate::CLMM_PROGRAM_ID,
            data,
        );
        let error = a.decode_pool(&wrong_pda.1).unwrap_err().to_string();
        assert!(error.contains(&canonical.to_string()) || error.contains("PoolState PDA"));

        // create_customizable_pool_v2 uses an extra u16 LE seed when nonzero.
        let seed_index = 7u16;
        let seed_bytes = seed_index.to_le_bytes();
        let seeded_pda = Pubkey::find_program_address(
            &[
                b"pool",
                config.as_ref(),
                mint_0.as_ref(),
                mint_1.as_ref(),
                seed_bytes.as_ref(),
            ],
            &crate::CLMM_PROGRAM_ID,
        )
        .0;
        let mut seeded_data = pool_data(
            config,
            mint_0,
            mint_1,
            Pubkey::new_from_array([5u8; 32]),
            Pubkey::new_from_array([6u8; 32]),
            Pubkey::new_from_array([7u8; 32]),
            get_sqrt_price_at_tick(5).unwrap(),
            5,
            1_000_000,
            bmp1024(&[512]),
            0,
            0,
            1_600_000_000,
            false,
        );
        seeded_data[391..393].copy_from_slice(&seed_bytes);
        let seeded_pool = snap(seeded_pda, crate::CLMM_PROGRAM_ID, seeded_data);
        let decoded = a
            .decode_pool(&seeded_pool.1)
            .expect("nonzero seed-index PDA");
        assert_eq!(decoded.seed_index, seed_index);
    }

    fn decoded_pool(
        tick_current: i32,
        sqrt_price: u128,
        bits: &[usize],
    ) -> (Pubkey, ClmmPoolState) {
        let config = Pubkey::new_from_array([2u8; 32]);
        let mint_0 = Pubkey::new_from_array([3u8; 32]);
        let mint_1 = Pubkey::new_from_array([4u8; 32]);
        let pool_key = pool_pda(config, mint_0, mint_1);
        let data = pool_data(
            config,
            mint_0,
            mint_1,
            Pubkey::new_from_array([5u8; 32]),
            Pubkey::new_from_array([6u8; 32]),
            Pubkey::new_from_array([7u8; 32]),
            sqrt_price,
            tick_current,
            1_000_000,
            bmp1024(bits),
            0,
            0,
            1_600_000_000,
            false,
        );
        let (_, snapshot) = snap(pool_key, crate::CLMM_PROGRAM_ID, data);
        let state = adapter().decode_pool(&snapshot).expect("pool decodes");
        (pool_key, state)
    }

    #[test]
    fn exact_tick_boundary_zero_for_one_walks_from_preceding_tick_array() {
        // Spacing 10 => 600 ticks/array. Arrays at -600 (bit 511) and 0
        // (bit 512) are initialized. tick_current = 0 sits exactly on the
        // array boundary with sqrt == get_sqrt_price_at_tick(0).
        let (pool_key, state) = decoded_pool(0, get_sqrt_price_at_tick(0).unwrap(), &[511, 512]);
        assert_eq!(effective_current_tick(&state, true), Some(-1));
        assert_eq!(effective_current_tick(&state, false), Some(0));

        let a = adapter();
        let walk = a
            .tick_array_starts_in_direction(&pool_key, &state, None, true, 4)
            .expect("walk");
        assert_eq!(
            walk.starts.first(),
            Some(&-600),
            "zero-for-one boundary walk must start in the preceding tick array"
        );

        // One-for-zero from the same boundary keeps the current array.
        let walk_up = a
            .tick_array_starts_in_direction(&pool_key, &state, None, false, 4)
            .expect("walk up");
        assert_eq!(walk_up.starts.first(), Some(&0));

        // Interior tick (sqrt exactly at tick 5, inside array 0): the
        // preceding tick is 4, still in array 0, so the walk is unchanged.
        let (_, interior) = decoded_pool(5, get_sqrt_price_at_tick(5).unwrap(), &[511, 512]);
        assert_eq!(effective_current_tick(&interior, true), Some(4));
        let walk_interior = a
            .tick_array_starts_in_direction(&pool_key, &interior, None, true, 4)
            .expect("walk interior");
        assert_eq!(walk_interior.starts.first(), Some(&0));

        // Exact boundary but sqrt not equal to the tick price: unchanged.
        let (_, off_boundary) = decoded_pool(
            0,
            get_sqrt_price_at_tick(0).unwrap().checked_add(1).unwrap(),
            &[511, 512],
        );
        assert_eq!(effective_current_tick(&off_boundary, true), Some(0));
    }

    #[test]
    fn marginal_rate_from_price_q64_is_exact_and_overflow_safe() {
        // fee_keep = 1_000_000 (zero fee): rate = price_q64 / 2^64 reduced.
        assert_eq!(
            marginal_rate_from_price_q64(1u128 << 64, 1_000_000),
            Some((1, 1))
        );
        // price = 1.5, fee_keep = 500_000: 1.5 * 0.5 = 3/4.
        assert_eq!(marginal_rate_from_price_q64(3 << 63, 500_000), Some((3, 4)));
        // Large price whose naive product with fee_keep overflows u128:
        // (2^127 * 1_000_000) / (2^64 * 1_000_000) reduces via gcd
        // stripping to 2^63 exactly.
        assert_eq!(
            marginal_rate_from_price_q64(1u128 << 127, 1_000_000),
            Some((1u128 << 63, 1))
        );
        assert_eq!(marginal_rate_from_price_q64(0, 1_000_000), None);
        assert_eq!(marginal_rate_from_price_q64(1u128 << 64, 0), None);
    }

    #[test]
    fn accepts_stored_observation_when_pool_id_matches_even_if_pda_differs() {
        let (fx, mut entries) = fixture(true, 0);
        let stored = Pubkey::new_unique();
        for (key, snapshot) in &mut entries {
            if *key == fx.pool_key {
                let mut data = snapshot.data.to_vec();
                data[201..233].copy_from_slice(stored.as_ref());
                snapshot.data = std::sync::Arc::from(data);
            }
            if *key == fx.observation {
                *key = stored;
                snapshot.pubkey = stored;
                snapshot.data = std::sync::Arc::from(observation_data(&fx.pool_key));
            }
        }
        let quote = adapter()
            .quote_exact_in(&fx.pool_key, &view_of(&entries), 1_000_000, SwapForY(true))
            .expect("stored observation bound to the pool must quote");
        assert!(quote.amount_out > 0);
    }

    #[test]
    fn rejects_disabled_pool_and_unopened_pool() {
        let a = adapter();
        let liquidity: u128 = 10u128.pow(15);
        let sqrt = get_sqrt_price_at_tick(5).expect("sqrt");
        let config_key = Pubkey::new_from_array([2u8; 32]);
        let mint_0 = Pubkey::new_from_array([3u8; 32]);
        let mint_1 = Pubkey::new_from_array([4u8; 32]);
        let mk = |status: u8, dynamic: bool, open_time: u64| {
            pool_data(
                config_key,
                mint_0,
                mint_1,
                Pubkey::new_from_array([5u8; 32]),
                Pubkey::new_from_array([6u8; 32]),
                Pubkey::new_from_array([7u8; 32]),
                sqrt,
                5,
                liquidity,
                bmp1024(&[512]),
                status,
                0,
                open_time,
                dynamic,
            )
        };
        let pool_key = pool_pda(config_key, mint_0, mint_1);
        // These gates live in load_quote_state (private), so exercise them
        // through quote_exact_in with a pool-only view: the state gate fires
        // before any config/mint account lookup.
        let entries = vec![snap(pool_key, crate::CLMM_PROGRAM_ID, mk(1 << 4, false, 0))];
        let err = a
            .quote_exact_in(&pool_key, &view(entries), 1_000, SwapForY(true))
            .map(|_| ())
            .unwrap_err();
        assert!(err.to_string().contains("swap disabled"), "{err}");

        let entries = vec![snap(
            pool_key,
            crate::CLMM_PROGRAM_ID,
            mk(0, false, 1_800_000_000),
        )];
        let err = a
            .quote_exact_in(&pool_key, &view(entries), 1_000, SwapForY(true))
            .map(|_| ())
            .unwrap_err();
        assert!(err.to_string().contains("open_time"), "{err}");
    }

    #[test]
    fn decodes_raydium_dynamic_fee_pool_state() {
        let a = adapter();
        let config_key = Pubkey::new_from_array([2u8; 32]);
        let mint_0 = Pubkey::new_from_array([3u8; 32]);
        let mint_1 = Pubkey::new_from_array([4u8; 32]);
        let pool_key = pool_pda(config_key, mint_0, mint_1);
        let data = pool_data(
            config_key,
            mint_0,
            mint_1,
            Pubkey::new_from_array([5u8; 32]),
            Pubkey::new_from_array([6u8; 32]),
            Pubkey::new_from_array([7u8; 32]),
            get_sqrt_price_at_tick(5).unwrap(),
            5,
            1_000_000_000_000_000,
            bmp1024(&[512]),
            0,
            0,
            0,
            true,
        );
        let decoded = a
            .decode_pool(&snap(pool_key, crate::CLMM_PROGRAM_ID, data).1)
            .unwrap();
        let dynamic = decoded.dynamic_fee_info.expect("dynamic fee state");
        assert!(decoded.dynamic_fee_enabled);
        assert_eq!(dynamic.filter_period, 60);
        assert_eq!(dynamic.decay_period, 3_600);
        assert_eq!(dynamic.volatility_accumulator, 10_000);
    }

    #[test]
    fn dynamic_fee_pool_quote_reprices_each_tick_spacing_boundary() {
        let (fx, mut entries) = fixture(true, 0);
        let pool_entry = entries
            .iter_mut()
            .find(|(key, _)| *key == fx.pool_key)
            .unwrap();
        let mut pool_data = pool_entry.1.data.to_vec();
        pool_data[1096..1098].copy_from_slice(&60u16.to_le_bytes());
        pool_data[1098..1100].copy_from_slice(&3_600u16.to_le_bytes());
        pool_data[1100..1102].copy_from_slice(&5_000u16.to_le_bytes());
        pool_data[1102..1106].copy_from_slice(&1_000u32.to_le_bytes());
        pool_data[1106..1110].copy_from_slice(&100_000u32.to_le_bytes());
        pool_data[1110..1114].copy_from_slice(&0i32.to_le_bytes());
        pool_data[1114..1118].copy_from_slice(&10_000u32.to_le_bytes());
        pool_data[1118..1122].copy_from_slice(&10_000u32.to_le_bytes());
        pool_data[1122..1130].copy_from_slice(&1_700_000_000u64.to_le_bytes());
        pool_entry.1.data = Arc::from(pool_data.into_boxed_slice());

        let view = view_of(&entries);
        let a = adapter();
        let amount_in = 1_000_000_000;
        let dynamic_quote = a
            .quote_exact_in(&fx.pool_key, &view, amount_in, SwapForY(true))
            .expect("dynamic-fee quote");
        let (static_fx, static_entries) = fixture(true, 0);
        let static_quote = a
            .quote_exact_in(
                &static_fx.pool_key,
                &view_of(&static_entries),
                amount_in,
                SwapForY(true),
            )
            .expect("static-fee quote");
        assert!(dynamic_quote.amount_out < static_quote.amount_out);
        assert!(dynamic_quote.fee > static_quote.fee);
        assert!(dynamic_quote.required_accounts.contains(&fx.array_keys[0]));
    }

    #[test]
    fn clmm_spot_price_is_directional_and_uses_initial_sqrt_price() {
        const Q64: u128 = 1u128 << 64;
        assert_eq!(clmm_spot_price_x64(Q64, true), Some(Q64));
        assert_eq!(clmm_spot_price_x64(2 * Q64, true), Some(4 * Q64));
        assert_eq!(clmm_spot_price_x64(2 * Q64, false), Some(Q64 / 4));
        assert_eq!(clmm_spot_price_x64(0, true), None);
    }

    #[test]
    fn quote_end_to_end_matches_direct_walk() {
        for (zero_for_one, fee_on) in [(true, 0u8), (false, 0u8), (true, 1u8), (false, 2u8)] {
            let (fx, entries) = fixture(zero_for_one, fee_on);
            let view = view_of(&entries);
            let a = adapter();
            let amount_in: u64 = 1_000_000_000;
            let swap_for_y = SwapForY(zero_for_one);
            let quote = a
                .quote_exact_in(&fx.pool_key, &view, amount_in, swap_for_y)
                .unwrap_or_else(|e| panic!("zfo={zero_for_one} fee_on={fee_on}: {e}"));
            assert_eq!(quote.consumed_input, amount_in);
            assert!(quote.amount_out > 0);
            assert!(quote.fee > 0);
            assert!(quote.execution_price_x64.is_some());
            assert!(quote.spot_price_x64.is_some());
            assert!(quote.price_impact_bps.is_some());
            assert_eq!(quote.swap_for_y, swap_for_y);
            assert_eq!(quote.end_bin, None);
            assert!(!quote.traversed_aux_accounts.is_empty());
            assert_eq!(
                quote.traversed_aux_accounts.first().expect("first"),
                &fx.array_keys[0]
            );
            for key in &quote.required_accounts {
                assert!(view.get(key).is_some(), "required {key} absent from view");
            }

            // Instruction reproduces the quote against the same view.
            let user = Pubkey::new_from_array([10u8; 32]);
            let in_ata = Pubkey::new_from_array([11u8; 32]);
            let out_ata = Pubkey::new_from_array([12u8; 32]);
            let ix = a
                .build_swap_instruction(
                    &fx.pool_key,
                    &view,
                    &quote,
                    quote.amount_out,
                    &user,
                    &in_ata,
                    &out_ata,
                )
                .expect("build");
            assert_eq!(ix.program_id, crate::CLMM_PROGRAM_ID);
            assert_eq!(&ix.data[0..8], &CLMM_SWAP_V2_IX);
            assert_eq!(
                u64::from_le_bytes(ix.data[8..16].try_into().expect("16 bytes")),
                amount_in
            );
            assert_eq!(
                u64::from_le_bytes(ix.data[16..24].try_into().expect("24 bytes")),
                quote.amount_out
            );
            let sqrt_limit = u128::from_le_bytes(ix.data[24..40].try_into().expect("40 bytes"));
            assert_eq!(
                sqrt_limit,
                if zero_for_one {
                    MIN_SQRT_PRICE_X64 + 1
                } else {
                    MAX_SQRT_PRICE_X64 - 1
                }
            );
            assert_eq!(ix.data[40], 1);
            assert_eq!(ix.accounts[0], AccountMeta::new_readonly(user, true));
            assert_eq!(ix.accounts[2], AccountMeta::new(fx.pool_key, false));
            assert_eq!(ix.accounts[3], AccountMeta::new(in_ata, false));
            assert_eq!(ix.accounts[4], AccountMeta::new(out_ata, false));
            let (in_vault, out_vault) = if zero_for_one {
                (fx.vault_0, fx.vault_1)
            } else {
                (fx.vault_1, fx.vault_0)
            };
            assert_eq!(ix.accounts[5], AccountMeta::new(in_vault, false));
            assert_eq!(ix.accounts[6], AccountMeta::new(out_vault, false));
            assert_eq!(
                ix.accounts[11],
                AccountMeta::new_readonly(if zero_for_one { fx.mint_0 } else { fx.mint_1 }, false)
            );
            assert_eq!(
                ix.accounts[12],
                AccountMeta::new_readonly(if zero_for_one { fx.mint_1 } else { fx.mint_0 }, false)
            );
            // Extension first among remaining accounts, then walk-order arrays.
            assert_eq!(ix.accounts[13], AccountMeta::new(fx.ext_key, false));
            assert_eq!(ix.accounts[14], AccountMeta::new(fx.array_keys[0], false));
        }
    }

    #[test]
    fn quote_rejects_a_vault_with_the_wrong_token_authority() {
        let (fx, entries) = fixture(true, 0);
        let wrong_authority = Pubkey::new_from_array([99u8; 32]);
        let entries: Vec<(Pubkey, AccountSnapshot)> = entries
            .into_iter()
            .map(|(key, snapshot)| {
                if key == fx.vault_0 {
                    snap(
                        fx.vault_0,
                        spl_token::ID,
                        token_account_data(fx.mint_0, wrong_authority, 10_000_000_000),
                    )
                } else {
                    (key, snapshot)
                }
            })
            .collect();
        let error = adapter()
            .quote_exact_in(&fx.pool_key, &view_of(&entries), 1_000_000, SwapForY(true))
            .expect_err("vault authority must equal the pool-state account");
        assert!(
            error.to_string().contains("authority must equal"),
            "{error}"
        );
    }

    #[test]
    fn quote_rejects_a_frozen_vault() {
        let (fx, entries) = fixture(true, 0);
        let entries: Vec<(Pubkey, AccountSnapshot)> = entries
            .into_iter()
            .map(|(key, snapshot)| {
                if key == fx.vault_0 {
                    let mut data = token_account_data(fx.mint_0, fx.pool_key, 10_000_000_000);
                    data[108] = 2; // AccountState::Frozen.
                    snap(fx.vault_0, spl_token::ID, data)
                } else {
                    (key, snapshot)
                }
            })
            .collect();
        let error = adapter()
            .quote_exact_in(&fx.pool_key, &view_of(&entries), 1_000_000, SwapForY(true))
            .expect_err("frozen vault must fail closed");
        assert!(error.to_string().contains("frozen"), "{error}");
    }

    #[test]
    fn unknown_fee_on_rejects_the_quote() {
        let (fx, entries) = fixture(true, 9);
        let err = adapter()
            .quote_exact_in(&fx.pool_key, &view_of(&entries), 1_000_000, SwapForY(true))
            .expect_err("unknown fee_on");
        let message = err.to_string();
        assert!(message.contains("fee_on 9"), "{message}");
    }

    #[test]
    fn build_keeps_min_amount_out_as_the_net_output_receipt_floor() {
        let (fx, entries) = fixture(true, 0);
        let entries: Vec<(Pubkey, AccountSnapshot)> = entries
            .into_iter()
            .map(|(key, snap_account)| {
                if key == fx.mint_1 {
                    snap(
                        fx.mint_1,
                        spl_token_2022::ID,
                        token_2022_mint_with_transfer_fee(100),
                    )
                } else if key == fx.vault_1 {
                    snap(
                        fx.vault_1,
                        spl_token_2022::ID,
                        token_account_data(fx.mint_1, fx.pool_key, 20_000_000_000),
                    )
                } else {
                    (key, snap_account)
                }
            })
            .collect();
        let view = view_of(&entries);
        let a = adapter();
        let quote = a
            .quote_exact_in(&fx.pool_key, &view, 1_000_000_000, SwapForY(true))
            .expect("quote");
        assert!(quote.output_transfer_fee > 0);
        let ix = a
            .build_swap_instruction(
                &fx.pool_key,
                &view,
                &quote,
                quote.amount_out,
                &Pubkey::new_from_array([10u8; 32]),
                &Pubkey::new_from_array([11u8; 32]),
                &Pubkey::new_from_array([12u8; 32]),
            )
            .expect("build");
        let min_out = u64::from_le_bytes(ix.data[16..24].try_into().expect("min out"));
        assert!(quote.output_transfer_fee > 0);
        assert!(quote.amount_out + quote.output_transfer_fee > quote.amount_out);
        assert_eq!(
            min_out, quote.amount_out,
            "Raydium swap_v2 checks the net amount credited to the user's token account"
        );
    }

    #[test]
    fn build_rejects_digest_drift() {
        let (fx, entries) = fixture(true, 0);
        let view = view_of(&entries);
        let a = adapter();
        let quote = a
            .quote_exact_in(&fx.pool_key, &view, 1_000_000, SwapForY(true))
            .expect("quote");
        let mutated_entries: Vec<(Pubkey, AccountSnapshot)> = entries
            .iter()
            .map(|(k, s)| {
                if *k == fx.observation {
                    {
                        let mut data = observation_data(&fx.pool_key);
                        data[8] = 1;
                        snap(fx.observation, crate::CLMM_PROGRAM_ID, data)
                    }
                } else {
                    (*k, s.clone())
                }
            })
            .collect();
        let mutated = view_of(&mutated_entries);
        let err = a
            .build_swap_instruction(
                &fx.pool_key,
                &mutated,
                &quote,
                1,
                &Pubkey::new_unique(),
                &Pubkey::new_unique(),
                &Pubkey::new_unique(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("provenance drifted"), "{err}");
    }

    #[test]
    fn transfer_fee_is_netted_on_both_sides() {
        let active_schedule =
            crate::transfer_fee_schedule(&token_2022_mint_with_transfer_fee(100), 0)
                .expect("transfer fee schedule")
                .expect("transfer fee config");
        assert_eq!(active_schedule, (0, 100, u64::MAX));
        let token_2022_mint = token_2022_mint_with_transfer_fee(100);
        assert_eq!(crate::transfer_fee(&token_2022_mint, 0, 1).unwrap(), 1);
        assert_eq!(
            crate::transfer_fee(&token_2022_mint, 0, 10_001).unwrap(),
            101
        );
        assert_eq!(
            crate::transfer_fee_schedule(&spl_mint_data(6), 0).expect("legacy mint schedule"),
            None
        );
        let config_key = Pubkey::new_from_array([2u8; 32]);
        let mint_0 = Pubkey::new_from_array([3u8; 32]);
        let mint_1 = Pubkey::new_from_array([4u8; 32]);
        let pool_key = pool_pda(config_key, mint_0, mint_1);
        let vault_0 = Pubkey::find_program_address(
            &[b"pool_vault", pool_key.as_ref(), mint_0.as_ref()],
            &crate::CLMM_PROGRAM_ID,
        )
        .0;
        let vault_1 = Pubkey::find_program_address(
            &[b"pool_vault", pool_key.as_ref(), mint_1.as_ref()],
            &crate::CLMM_PROGRAM_ID,
        )
        .0;
        let observation = Pubkey::find_program_address(
            &[b"observation", pool_key.as_ref()],
            &crate::CLMM_PROGRAM_ID,
        )
        .0;
        let liquidity: u128 = 1_000_000_000_000_000;
        let net: i128 = 500_000_000_000_000;
        let sqrt = get_sqrt_price_at_tick(5).expect("sqrt");
        let (ext_key, _bump) = derive_bitmap_extension_pda(&pool_key, &crate::CLMM_PROGRAM_ID);
        let starts = [0i32, -600, 600];
        let array_keys: Vec<Pubkey> = starts
            .iter()
            .map(|&s| derive_tick_array_pda(&pool_key, s, &crate::CLMM_PROGRAM_ID))
            .collect();

        let mut entries = vec![
            snap(
                pool_key,
                crate::CLMM_PROGRAM_ID,
                pool_data(
                    config_key,
                    mint_0,
                    mint_1,
                    vault_0,
                    vault_1,
                    observation,
                    sqrt,
                    5,
                    liquidity,
                    bmp1024(&[511, 512, 513]),
                    0,
                    0,
                    1_600_000_000,
                    false,
                ),
            ),
            snap(
                config_key,
                crate::CLMM_PROGRAM_ID,
                config_data(10_000, 100_000, 50_000),
            ),
            snap(
                mint_0,
                spl_token_2022::ID,
                token_2022_mint_with_transfer_fee(100),
            ),
            snap(mint_1, spl_token::ID, spl_mint_data(6)),
            snap(
                vault_0,
                spl_token_2022::ID,
                token_account_data(mint_0, pool_key, 10_000_000_000),
            ),
            snap(
                vault_1,
                spl_token::ID,
                token_account_data(mint_1, pool_key, 20_000_000_000),
            ),
            snap(
                observation,
                crate::CLMM_PROGRAM_ID,
                observation_data(&pool_key),
            ),
            snap(
                ext_key,
                crate::CLMM_PROGRAM_ID,
                bitmap_extension_data(&pool_key, &[100], &[100]),
            ),
        ];
        for (i, &s) in starts.iter().enumerate() {
            let ticks: Vec<(i32, i128)> = (0..60)
                .map(|j| {
                    let tick = s + j * i32::from(SPACING);
                    (tick, -net)
                })
                .collect();
            entries.push(snap(
                array_keys[i],
                crate::CLMM_PROGRAM_ID,
                tick_array_data(&pool_key, s, &ticks),
            ));
        }
        let view = view_of(&entries);
        let a = adapter();

        let amount_in: u64 = 1_000_000_000;
        let quote = a
            .quote_exact_in(&pool_key, &view, amount_in, SwapForY(true))
            .expect("quote");
        // 1% transfer fee on the token-2022 input mint: the pool receives
        // 990_000_000 and the quote consumes the full user amount.
        assert_eq!(quote.consumed_input, amount_in);
        let feeless_entries: Vec<(Pubkey, AccountSnapshot)> = entries
            .iter()
            .map(|(k, s)| {
                if *k == mint_0 {
                    snap(
                        mint_0,
                        spl_token_2022::ID,
                        token_2022_mint_with_transfer_fee(0),
                    )
                } else {
                    (*k, s.clone())
                }
            })
            .collect();
        let feeless = a
            .quote_exact_in(
                &pool_key,
                &view_of(&feeless_entries),
                amount_in,
                SwapForY(true),
            )
            .expect("feeless quote");
        assert!(
            quote.amount_out < feeless.amount_out,
            "input fee must reduce output"
        );
    }

    #[test]
    fn depth_profile_reports_exact_first_step() {
        let (fx, entries) = fixture(true, 0);
        let view = view_of(&entries);
        let a = adapter();
        let depth = a
            .depth_profile(&fx.pool_key, &view, SwapForY(true))
            .expect("depth");
        assert!(depth.absorbable_input > 0);
        assert!(depth.first_step_depth > 0);
        // One tick = 1.0001^(-1) price move => ~1 bps (floor of the exact
        // fraction).
        assert_eq!(depth.step_bps, 0);
        // Marginal rate is the gcd-reduced (out, in) pair for the exact first
        // tick below the current point: price here is 1.0001^5 > 1, so token
        // units differ and out > in is the expected shape.
        let s_cur = get_sqrt_price_at_tick(5).expect("sqrt");
        let s_tgt = get_sqrt_price_at_tick(4).expect("sqrt");
        let (in_one, out_one) =
            crate::clmm_math::get_delta_amounts_for_swap(s_tgt, s_cur, 1_000_000_000_000_000, true)
                .expect("one-tick deltas");
        let g = gcd(u128::from(in_one), u128::from(out_one));
        assert_eq!(
            depth.marginal_rate,
            (u128::from(out_one) / g, u128::from(in_one) / g)
        );
    }

    #[test]
    fn swap_boundary_capacities_match_initialized_tick_walk() {
        let (fx, entries) = fixture(true, 0);
        let view = view_of(&entries);
        let adapter = adapter();
        let mut capacities = [0u128; 4];
        let count =
            adapter.swap_boundary_capacities(&fx.pool_key, &view, SwapForY(true), &mut capacities);
        let loaded = adapter
            .load_quote_state(&fx.pool_key, &view)
            .expect("quote state");
        let extension = adapter
            .bitmap_extension(&fx.pool_key, &view)
            .expect("bitmap extension");
        let mut raw_record_buf = [0u128; 4];
        let mut loader = |start: i32| -> ArbResult<ClmmTickArrayState> {
            let key = derive_tick_array_pda(&fx.pool_key, start, &crate::CLMM_PROGRAM_ID);
            adapter.decode_tick_array(view.require(&key)?)
        };
        let mut ctx = ClmmSwapContext {
            pool: &loaded.pool,
            pool_key: &fx.pool_key,
            config: loaded.config,
            extension: extension.as_ref().map(|(_, extension)| extension),
            load_tick_array: &mut loader,
            max_tick_arrays: adapter.max_tick_arrays,
            unix_timestamp: view.clock.unix_timestamp,
            depth_mode: true,
            boundaries: Some(BoundaryRecord::into_slice(&mut raw_record_buf)),
        };
        let _ = clmm_swap_exact_base_input_with_limits(
            &mut ctx,
            u64::MAX / 4,
            MIN_SQRT_PRICE_X64 + 1,
            true,
            adapter.max_walk_steps,
            adapter.extension_nav_cap,
        );
        let record_len = ctx.boundaries.map_or(0, |b| b.len);
        assert!(
            record_len >= 2,
            "the quote walk crosses more than one initialized tick"
        );
        assert_eq!(count, record_len.min(4));
        assert_eq!(&capacities[..count], &raw_record_buf[..count]);
        assert!(capacities[..count].windows(2).all(|pair| pair[0] < pair[1]));
        let depth = adapter
            .depth_profile(&fx.pool_key, &view, SwapForY(true))
            .expect("depth");
        let first = u128::from(depth.first_step_depth);
        assert!(capacities[0] > first);
        assert_ne!(
            &capacities[..count.min(3)],
            &[first, first.saturating_mul(2), first.saturating_mul(4)][..count.min(3)]
        );
    }

    #[test]
    fn discovery_enumerates_direction_arrays() {
        for (zero_for_one, expected_starts) in [
            (true, vec![0i32, -600, -1200]),
            (false, vec![0i32, 600, 1200]),
        ] {
            let (fx, entries) = fixture(zero_for_one, 0);
            let view = view_of(&entries);
            let a = RaydiumClmmAdapter::new(crate::CLMM_PROGRAM_ID, 3, 50).expect("adapter");
            let keys = a
                .discover_account_keys(&fx.pool_key, &view, SwapForY(zero_for_one))
                .expect("discover");
            let expected_arrays: Vec<Pubkey> = expected_starts
                .iter()
                .map(|&s| derive_tick_array_pda(&fx.pool_key, s, &crate::CLMM_PROGRAM_ID))
                .collect();
            for key in &expected_arrays {
                if view.get(key).is_some() {
                    assert!(keys.required.contains(key), "missing {key}");
                } else {
                    assert!(keys.optional.contains(key), "missing {key}");
                }
            }
            assert!(keys.required.contains(&fx.ext_key));
        }

        // Without the extension in the bootstrap view, it is classified
        // optional and discovery still succeeds (the pool tick is inside the
        // default bitmap range).
        let (fx, entries) = fixture(true, 0);
        let bootstrap_entries: Vec<(Pubkey, AccountSnapshot)> = entries
            .iter()
            .filter(|(k, _)| *k != fx.ext_key)
            .cloned()
            .collect();
        let bootstrap = view_of(&bootstrap_entries);
        let a = RaydiumClmmAdapter::new(crate::CLMM_PROGRAM_ID, 3, 50).expect("adapter");
        let keys = a
            .discover_account_keys(&fx.pool_key, &bootstrap, SwapForY(true))
            .expect("discover");
        assert!(keys.optional.contains(&fx.ext_key));

        // Reproduce the live bootstrap failure: the pool's default bitmap
        // has been exhausted in this direction, but the first snapshot has
        // not fetched the extension yet. Discovery must return its PDA so
        // the caller can fetch it instead of failing before RPC is reached.
        let bootstrap = view_of(&bootstrap_entries);
        let wide = RaydiumClmmAdapter::new(crate::CLMM_PROGRAM_ID, 8, 50).expect("adapter");
        let deferred = wide
            .discover_account_keys(&fx.pool_key, &bootstrap, SwapForY(true))
            .expect("defer extension-dependent discovery until extension fetch");
        assert!(deferred.optional.contains(&fx.ext_key));
        assert!(!deferred.required.contains(&fx.ext_key));
        assert!(deferred.optional.contains(&fx.ext_key));
        assert!(!deferred.required.contains(&fx.ext_key));

        // Once the extension is in the coherent view, discovery closes over
        // the extension and the directional tick-array PDAs.
        let enriched = view_of(&entries);
        let complete = wide
            .discover_account_keys(&fx.pool_key, &enriched, SwapForY(true))
            .expect("discover with fetched extension");
        assert!(complete.required.contains(&fx.ext_key));
        assert!(!complete.optional.contains(&fx.ext_key));
    }
    #[test]
    fn real_devnet_bitmap_extension_fixture_decodes_and_matches_derived_pda() {
        // Captured from Raydium Devnet at slot 529433751. This is a real
        // 1,832-byte account, not a synthetic bitmap fixture.
        let pool = Pubkey::from_str_const("2FykG8wneJaep7cx3vurqWTKYp7mUXtHiAQfqcu3xRfq");
        let program = Pubkey::from_str_const("DRayAUgENGQBKVaX8owNhgzkEDyoHTGVEGHVJT1E9pfH");
        let (extension_key, _) = derive_bitmap_extension_pda(&pool, &program);
        assert_eq!(
            extension_key,
            Pubkey::from_str_const("EST8xJ95pY8RD4a7CRjGmyJ9vsh3UkUHNRJZDGXtEtvC")
        );

        let data: Arc<[u8]> = Arc::from(
            &include_bytes!("../tests/fixtures/raydium_devnet_pool2_bitmap_extension.bin")[..],
        );
        assert_eq!(data.len(), CLMM_BITMAP_EXTENSION_LEN);
        let snapshot = AccountSnapshot {
            pubkey: extension_key,
            owner: program,
            data,
            slot: Slot(529_433_751),
            write_version: WriteVersion(0),
            provider: ProviderId::new("raydium-devnet-fixture"),
            received_at_ns: now_unix_ns(),
        };
        let adapter = RaydiumClmmAdapter::new(program, 8, 0).expect("Devnet adapter");
        let decoded = adapter
            .decode_bitmap_extension(&pool, &snapshot)
            .expect("real Devnet Extension must decode");
        assert_eq!(decoded.pool_id, pool);
        let empty_bitmap = crate::clmm_math::bitmap::Bitmap512::from_limbs([0; 8]);
        assert!(decoded
            .positive
            .iter()
            .chain(decoded.negative.iter())
            .all(|bitmap| *bitmap == empty_bitmap));
    }
    /// Pool pinned just inside the top of the default tick-array bitmap
    /// (spacing 10: default arrays span start indices -512..=511, i.e. ticks
    /// -307_200..307_199). Arrays sit at 303_600..=306_600 with the current
    /// tick in the top array, so any further walk — and in the upward
    /// direction even the second array — needs the bitmap extension.
    fn boundary_pool_entries() -> (Pubkey, Vec<(Pubkey, AccountSnapshot)>) {
        let config_key = Pubkey::new_from_array([2u8; 32]);
        let mint_0 = Pubkey::new_from_array([3u8; 32]);
        let mint_1 = Pubkey::new_from_array([4u8; 32]);
        let pool_key = pool_pda(config_key, mint_0, mint_1);
        let vault_0 = Pubkey::find_program_address(
            &[b"pool_vault", pool_key.as_ref(), mint_0.as_ref()],
            &crate::CLMM_PROGRAM_ID,
        )
        .0;
        let vault_1 = Pubkey::find_program_address(
            &[b"pool_vault", pool_key.as_ref(), mint_1.as_ref()],
            &crate::CLMM_PROGRAM_ID,
        )
        .0;
        let observation = Pubkey::find_program_address(
            &[b"observation", pool_key.as_ref()],
            &crate::CLMM_PROGRAM_ID,
        )
        .0;
        let liquidity: u128 = 1_000_000_000_000_000;
        let sqrt = get_sqrt_price_at_tick(306_700).expect("sqrt");
        let bitmap = bmp1024(&[1018, 1019, 1020, 1021, 1022, 1023]);
        let data = pool_data(
            config_key,
            mint_0,
            mint_1,
            vault_0,
            vault_1,
            observation,
            sqrt,
            306_700,
            liquidity,
            bitmap,
            0,
            0,
            1_600_000_000,
            false,
        );
        let entries = vec![
            snap(pool_key, crate::CLMM_PROGRAM_ID, data),
            snap(
                config_key,
                crate::CLMM_PROGRAM_ID,
                config_data(10_000, 100_000, 50_000),
            ),
            snap(mint_0, spl_token::ID, spl_mint_data(9)),
            snap(mint_1, spl_token::ID, spl_mint_data(6)),
            snap(
                vault_0,
                spl_token::ID,
                token_account_data(mint_0, pool_key, 10_000_000_000),
            ),
            snap(
                vault_1,
                spl_token::ID,
                token_account_data(mint_1, pool_key, 20_000_000_000),
            ),
            snap(
                observation,
                crate::CLMM_PROGRAM_ID,
                observation_data(&pool_key),
            ),
        ];
        (pool_key, entries)
    }

    #[test]
    fn discovery_survives_missing_extension_at_bitmap_boundary() {
        let (pool_key, entries) = boundary_pool_entries();
        let (ext_key, _bump) = derive_bitmap_extension_pda(&pool_key, &crate::CLMM_PROGRAM_ID);
        let view = view(entries);
        let a = RaydiumClmmAdapter::new(crate::CLMM_PROGRAM_ID, 8, 50).expect("adapter");

        for zero_for_one in [true, false] {
            let keys = a
                .discover_account_keys(&pool_key, &view, SwapForY(zero_for_one))
                .expect("discovery must not fail while the extension is unfetched");
            assert!(
                !keys.required.contains(&ext_key),
                "extension must stay optional while absent from the view"
            );
            assert!(keys.optional.contains(&ext_key));
            assert!(keys.optional.len() <= 3 + a.max_tick_arrays);
        }

        // Downward (zero_for_one) enumerates the default-bitmap arrays below
        // the current tick before the boundary stops the walk.
        let keys = a
            .discover_account_keys(&pool_key, &view, SwapForY(true))
            .expect("discover down");
        let first_below = derive_tick_array_pda(&pool_key, 306_600, &crate::CLMM_PROGRAM_ID);
        assert!(keys.optional.contains(&first_below));

        // Upward stops immediately: the next array already lives beyond the
        // default bitmap.
        let keys = a
            .discover_account_keys(&pool_key, &view, SwapForY(false))
            .expect("discover up");
        let above = derive_tick_array_pda(&pool_key, 307_200, &crate::CLMM_PROGRAM_ID);
        assert!(!keys.optional.contains(&above));
    }

    #[test]
    fn discovery_converges_with_extension_across_bitmap_boundary() {
        let (pool_key, entries) = boundary_pool_entries();
        let (ext_key, _bump) = derive_bitmap_extension_pda(&pool_key, &crate::CLMM_PROGRAM_ID);
        let mut entries = entries;
        entries.push(snap(
            ext_key,
            crate::CLMM_PROGRAM_ID,
            bitmap_extension_data(&pool_key, &[0], &[]),
        ));
        let view = view(entries);
        let a = RaydiumClmmAdapter::new(crate::CLMM_PROGRAM_ID, 8, 50).expect("adapter");

        let keys = a
            .discover_account_keys(&pool_key, &view, SwapForY(false))
            .expect("discover up with extension");
        assert!(keys.required.contains(&ext_key));
        // The beyond-boundary array key is not in the bootstrap view, so
        // per-key classification keeps it optional.
        let beyond = derive_tick_array_pda(&pool_key, 307_200, &crate::CLMM_PROGRAM_ID);
        assert!(
            keys.optional.contains(&beyond),
            "beyond-boundary array key must be optional when absent from the view"
        );
    }

    #[test]
    fn clmm_price_impact_bps_uses_exact_integer_math() {
        let q64 = 1u128 << 64;
        assert_eq!(clmm_price_impact_bps(q64, q64, true), Some(0));
        // 1.1x sqrt price -> 1.21x price -> +2100 bps when zero_for_one
        let sqrt_1_1 = (q64 * 11) / 10;
        assert_eq!(clmm_price_impact_bps(q64, sqrt_1_1, true), Some(2_100));
        // Inverse direction (!zero_for_one): |1/1.21 - 1| / 1 = 0.21 / 1.21 ≈ 1736 bps
        assert_eq!(clmm_price_impact_bps(q64, sqrt_1_1, false), Some(1_736));
        assert_eq!(clmm_price_impact_bps(0, q64, true), None);
    }
}
