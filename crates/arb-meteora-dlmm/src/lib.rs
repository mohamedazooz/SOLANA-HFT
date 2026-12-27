#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Meteora DLMM (`lb_clmm`) adapter.
//!
//! Design invariants (docs/06, AGENTS.md):
//! - Quotes are computed by the official `commons` crate (pinned git rev), so
//!   quote parity with the on-chain program is inherited, not reimplemented.
//! - This adapter is pure: it reads only from the supplied [`SnapshotView`] and
//!   never opens an RPC/WebSocket connection.
//! - Missing, stale, or unsupported state is rejected explicitly.
//! - Token-2022 transfer fees are supported (handled inside `commons` from mint
//!   bytes); only fully revoked hooks are accepted; active hooks reject because swap2
//!   instruction with hook remaining-accounts it cannot quote for.
//! - Swap instructions are built exclusively from state that was quoted; a
//!   digest drift between quote-time and build-time state is a hard error.

use anchor_lang::{Discriminator, InstructionData, ToAccountMetas};
use arb_errors::{ArbError, ArbResult, ConfigError, DecodeError, RiskRejection};
use arb_protocol_interface::{
    spl_mint_decimals, AnalyticCurveProfile, AnalyticCurveSegment, DepthBoundary, DexAdapter,
    DiscoveredKeys, MintIdentity, PoolDepth, PoolMechanism, ProtocolQuote,
};
use arb_types::{
    now_unix_ns, AccountSnapshot, ClockContext, QuoteProvenance, SnapshotView, SwapForY, TokenPair,
};
use commons::dlmm::accounts::{BinArray, BinArrayBitmapExtension, LbPair};
use commons::dlmm::client::accounts::{Swap as SwapAccounts, Swap2 as Swap2Accounts};
use commons::dlmm::client::args::{Swap, Swap2};
use commons::dlmm::types::{ActivationType, PairStatus, PairType, RemainingAccountsInfo};
use commons::dlmm::ID as DLMM_PROGRAM_ID;
use commons::{
    calculate_transfer_fee_excluded_amount, calculate_transfer_fee_included_amount,
    get_bin_array_pubkeys_for_swap, get_price_from_id, pod_read_unaligned_skip_disc,
    quote_exact_in, BinArrayExtension, BinExtension, LbPairExtension, MAX_BIN_PER_ARRAY,
};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;
use solana_sdk::account::Account;
use solana_sdk::clock::Clock;
use spl_token_2022::extension::default_account_state::DefaultAccountState;
use spl_token_2022::extension::pausable::PausableConfig;
use spl_token_2022::extension::transfer_hook::TransferHook;
use spl_token_2022::extension::{BaseStateWithExtensions, ExtensionType, StateWithExtensions};
use spl_token_2022::state::{AccountState, Mint};
use std::collections::HashMap;

fn transfer_hook_is_fully_revoked(hook: &TransferHook) -> bool {
    Option::<Pubkey>::from(hook.authority).is_none()
        && Option::<Pubkey>::from(hook.program_id).is_none()
}

pub mod pda;
use pda::PdaDeriver;

/// Anchor discriminator for Meteora DLMM `Oracle` account.
const ORACLE_DISCRIMINATOR: [u8; 8] = [139, 194, 131, 179, 140, 179, 229, 244];

/// SPL Memo program (v2), required as a named account by `swap2`.
const SPL_MEMO_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");

/// Reject a pair the pinned `commons` quote would refuse: disabled status,
/// a permission pool that has not reached `activation_point`, or a clock
/// behind `last_update_timestamp`. The bin walk stays in `quote_exact_in`.
fn validate_quote_preconditions(
    pool: &Pubkey,
    lb_pair: &LbPair,
    clock: &ClockContext,
) -> ArbResult<()> {
    let status = lb_pair
        .status()
        .map_err(|err| protocol_err("dlmm pair status", err))?;
    if status != PairStatus::Enabled {
        return Err(ArbError::Risk(RiskRejection::PoolState(format!(
            "pool {pool}: pair is disabled"
        ))));
    }
    let pair_type = lb_pair
        .pair_type()
        .map_err(|err| protocol_err("dlmm pair type", err))?;
    if pair_type == PairType::Permission || pair_type == PairType::CustomizablePermissionless {
        let activation_type = lb_pair
            .activation_type()
            .map_err(|err| protocol_err("dlmm activation type", err))?;
        let current_point = match activation_type {
            ActivationType::Slot => clock.slot.0,
            ActivationType::Timestamp => clock.unix_timestamp as u64,
        };
        if current_point < lb_pair.activation_point {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: activation point {} not reached (current {current_point})",
                lb_pair.activation_point
            ))));
        }
    }
    let last_update = lb_pair.v_parameters.last_update_timestamp;
    // `i64::checked_sub` returns `Some(negative)` when the clock is merely
    // behind; it is `None` only on overflow. A negative elapsed is the
    // condition `update_references` must not price.
    if clock.unix_timestamp < last_update {
        return Err(ArbError::Risk(RiskRejection::PoolState(format!(
            "pool {pool}: clock unix_timestamp {} is behind last_update_timestamp {}",
            clock.unix_timestamp, lb_pair.v_parameters.last_update_timestamp
        ))));
    }
    Ok(())
}

/// Reject pools whose `collect_fee_mode` byte is not a known `commons` value.
///
/// The pinned `commons` `fee_on_input` falls back to charging the input token
/// when the mode byte does not convert, so an unsupported mode would be priced
/// with assumed fee semantics instead of failing. AGENTS rule 10 requires a
/// reject here (`docs/knowledge/protocols/meteora-dlmm/03-swap-algorithm.md`).
fn validate_collect_fee_mode(pool: &Pubkey, raw: u8) -> ArbResult<()> {
    commons::CollectFeeMode::try_from(raw).map_err(|_| {
        ArbError::Risk(RiskRejection::PoolState(format!(
            "pool {pool}: unsupported collect_fee_mode {raw}; refusing to assume fee semantics"
        )))
    })?;
    Ok(())
}

/// Reject a decoded pair whose oracle/reserve fields are not the PDAs the DLMM
/// program derives for its mints (`commons/src/pda.rs` seeds, see
/// `docs/knowledge/protocols/meteora-dlmm/01-accounts-and-pdas.md`).
///
/// Derivation uses `program_id` instead of the hard-coded mainnet constant so
/// devnet/localhost adapter ids validate the same relationship. A mismatch
/// means the decoded account does not belong to the claimed pool and is never
/// quoted.
fn validate_pair_pdas(deriver: &PdaDeriver, pool: &Pubkey, lb_pair: &LbPair) -> ArbResult<()> {
    let expected_oracle = deriver.oracle(*pool).address;
    if lb_pair.oracle != expected_oracle {
        return Err(ArbError::Protocol(format!(
            "pool {pool}: oracle {} is not the derived oracle PDA {expected_oracle}",
            lb_pair.oracle
        )));
    }
    let expected_reserve_x = deriver.reserve(*pool, lb_pair.token_x_mint).address;
    if lb_pair.reserve_x != expected_reserve_x {
        return Err(ArbError::Protocol(format!(
            "pool {pool}: reserve_x {} is not the derived reserve PDA {expected_reserve_x}",
            lb_pair.reserve_x
        )));
    }
    let expected_reserve_y = deriver.reserve(*pool, lb_pair.token_y_mint).address;
    if lb_pair.reserve_y != expected_reserve_y {
        return Err(ArbError::Protocol(format!(
            "pool {pool}: reserve_y {} is not the derived reserve PDA {expected_reserve_y}",
            lb_pair.reserve_y
        )));
    }
    Ok(())
}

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

fn dlmm_gcd(a: u128, b: u128) -> u128 {
    if b == 0 {
        a
    } else {
        dlmm_gcd(b, a % b)
    }
}

fn dlmm_reduce_scaled_ratio(
    numerator: u128,
    denominator: u128,
    factor_num: u128,
    factor_den: u128,
) -> Option<(u128, u128)> {
    if numerator == 0 || denominator == 0 || factor_num == 0 || factor_den == 0 {
        return None;
    }
    let first = dlmm_gcd(numerator, factor_den);
    let numerator = numerator / first;
    let factor_den = factor_den / first;
    let second = dlmm_gcd(factor_num, denominator);
    let factor_num = factor_num / second;
    let denominator = denominator / second;
    let numerator = numerator.checked_mul(factor_num)?;
    let denominator = denominator.checked_mul(factor_den)?;
    let divisor = dlmm_gcd(numerator, denominator);
    Some((numerator / divisor, denominator / divisor))
}

/// Exact fee-adjusted marginal rate for one fixed-price DLMM bin.
/// Prices are Q64.64: X->Y is price/Q64, Y->X is Q64/price.
fn dlmm_fee_adjusted_marginal_rate(
    price: u128,
    swap_for_y: bool,
    fee_rate: u128,
) -> Option<(u128, u128)> {
    let q64 = 1u128.checked_shl(64)?;
    let fee_den = u128::from(commons::FEE_PRECISION);
    let fee_keep = fee_den.checked_sub(fee_rate)?;
    if swap_for_y {
        dlmm_reduce_scaled_ratio(price, q64, fee_keep, fee_den)
    } else {
        dlmm_reduce_scaled_ratio(q64, price, fee_keep, fee_den)
    }
}

fn protocol_err(context: &str, e: anyhow::Error) -> ArbError {
    ArbError::Protocol(format!("{context}: {e}"))
}

/// Adapter for the Meteora DLMM program. [`DexAdapter`] implementation.
#[derive(Debug, Clone)]
pub struct MeteoraDlmmAdapter {
    program_id: Pubkey,
    pda_deriver: PdaDeriver,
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
            pda_deriver: PdaDeriver::new(program_id),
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

    /// Snapshot PDA-cache counters for runtime diagnostics. This is an
    /// observational API only; callers must not use cache metrics to make
    /// quote or execution decisions.
    pub fn pda_cache_stats(&self) -> pda::PdaCacheStats {
        self.pda_deriver.cache_stats()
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
        let lb_pair = pod_read_unaligned_skip_disc::<LbPair>(&snap.data)
            .map_err(|e| protocol_err("lb_pair decode", e))?;
        validate_collect_fee_mode(&snap.pubkey, lb_pair.parameters.collect_fee_mode)?;
        validate_pair_pdas(&self.pda_deriver, &snap.pubkey, &lb_pair)?;
        Ok(lb_pair)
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
        expected_authority: &Pubkey,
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
        let authority_bytes: [u8; 32] = snap.data[32..64].try_into().map_err(|_| {
            ArbError::Decode(DecodeError::Malformed {
                field: label,
                reason: "missing authority bytes".into(),
            })
        })?;
        let authority = Pubkey::new_from_array(authority_bytes);
        if authority != *expected_authority {
            return Err(ArbError::Protocol(format!(
                "{label} {} authority mismatch: expected pool {expected_authority}, got {authority}",
                snap.pubkey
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

    fn validate_oracle_account(&self, snap: &AccountSnapshot, expected: &Pubkey) -> ArbResult<()> {
        if snap.pubkey != *expected {
            return Err(ArbError::Protocol(format!(
                "oracle pubkey {} does not match lb_pair.oracle {expected}",
                snap.pubkey
            )));
        }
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
                // The pinned commons helper never emits a
                // "BitmapExtensionAccountIsNotProvided" text; the active
                // array outside the base bitmap is the derivation-failure
                // signal that the extension account is required.
                if bitmap_ext.is_none() && active_needs_ext {
                    let ext_key = self.pda_deriver.bitmap_extension(*pool).address;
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
            if bitmap_ext.is_none() {
                // Direction-aware (RUN14): the commons walk breaks at the
                // internal bitmap boundary when no extension is supplied,
                // so an empty internal result does NOT prove the pool has
                // no liquidity in the swap direction — liquidity may live
                // in extension-only arrays beyond ±512, even when the
                // active array itself is inside the base range. Require
                // the extension account to prove either way instead of
                // mislabeling this `insufficient_bin_array_coverage`.
                let ext_key = self.pda_deriver.bitmap_extension(*pool).address;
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
                | ExtensionType::InterestBearingConfig
                // Passive capabilities that never alter transfer amounts,
                // fees, or quote math for ordinary (non-confidential)
                // token accounts, so supported explicitly (RUN14 follow-up:
                // tokenized-stock mints such as MU carry several at once):
                // - PermanentDelegate: a delegate *may* move holders'
                //   tokens; it does not change what a swap transfers.
                //   Exposure is bounded by the atomic transaction plus
                //   pre-submission simulation of the exact state.
                // - ConfidentialTransferMint: mint-level configuration
                //   only; transfers to/from ordinary accounts stay
                //   non-confidential (vaults/ATAs have no account-level
                //   confidential extension), so raw amounts are exact.
                // - ScaledUiAmount: scales *displayed* UI amounts only;
                //   all pool/accounting math here is raw units.
                // - CpiGuard: restricts privileged mint operations via
                //   CPI; ordinary transfers are unaffected.
                | ExtensionType::PermanentDelegate
                | ExtensionType::ConfidentialTransferMint
                | ExtensionType::ScaledUiAmount
                | ExtensionType::CpiGuard => {}
                ExtensionType::Pausable => {
                    let config =
                        unpacked
                            .get_extension::<PausableConfig>()
                            .map_err(|error| {
                                ArbError::Decode(DecodeError::Malformed {
                                    field: "mint_pausable_config",
                                    reason: format!("{}: {error}", snap.pubkey),
                                })
                            })?;
                    if config.paused.0 != 0 {
                        return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                            "mint {} is paused (Pausable extension); transfers would fail",
                            snap.pubkey
                        ))));
                    }
                }
                ExtensionType::DefaultAccountState => {
                    let state =
                        unpacked
                            .get_extension::<DefaultAccountState>()
                            .map_err(|error| {
                                ArbError::Decode(DecodeError::Malformed {
                                    field: "mint_default_account_state",
                                    reason: format!("{}: {error}", snap.pubkey),
                                })
                            })?;
                    if state.state != AccountState::Initialized as u8 {
                        return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                            "mint {} creates non-initialized Token-2022 accounts; the swap composer cannot thaw the user's token account",
                            snap.pubkey
                        ))));
                    }
                }
                ExtensionType::TransferHook => {
                    let hook = unpacked.get_extension::<TransferHook>().map_err(|error| {
                        ArbError::Decode(DecodeError::Malformed {
                            field: "mint_transfer_hook",
                            reason: format!("{}: {error}", snap.pubkey),
                        })
                    })?;
                    if !transfer_hook_is_fully_revoked(hook) {
                        return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                            "mint {} has an active transfer-hook extension; hook extra accounts are not supported",
                            snap.pubkey
                        ))));
                    }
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

        let bitmap_ext_key = self.pda_deriver.bitmap_extension(*pool).address;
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
            let expected_key = self.pda_deriver.bin_array(*pool, decoded.index).address;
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
            pool,
            &lb_pair.token_x_mint,
            "reserve_x",
        )?;
        self.validate_reserve_account(
            view.require(&lb_pair.reserve_y)?,
            &token_programs[1],
            pool,
            &lb_pair.token_y_mint,
            "reserve_y",
        )?;
        self.validate_oracle_account(view.require(&lb_pair.oracle)?, &lb_pair.oracle)?;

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
    /// The marginal rate is the first non-empty bin's output-per-input rate
    /// after the current total fee. It is a sizing hint, never a quote.
    /// `quote_exact_in` remains the admission number. Token-2022 transfer
    /// fees stay outside this hint.
    fn bin_ladder_depth(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<PoolDepth> {
        let state = self.load_quote_state(pool, view, swap_for_y).ok()?;
        let boundaries =
            self.bin_ladder_boundaries_from_state(&state, swap_for_y, view.clock.unix_timestamp)?;
        let first = boundaries.first()?;
        let last = boundaries.last()?;
        Some(PoolDepth {
            absorbable_input: last.cumulative_input,
            marginal_rate: first.marginal_rate,
            first_step_depth: u64::try_from(first.segment_input).ok()?,
            step_bps: state.lb_pair.bin_step,
        })
    }

    /// Return the shortest commons bin-array prefix that fully consumes the
    /// input. In the pinned dlmm-sdk revision, amount_left is internal to
    /// quote_exact_in: it returns Ok only after the loop consumes the input,
    /// and returns Err when no further bin array can be loaded.
    #[allow(clippy::too_many_arguments)]
    fn commons_traversed_bin_arrays(
        pool: &Pubkey,
        lb_pair: &LbPair,
        amount_in: u64,
        swap_for_y: bool,
        bin_arrays: &HashMap<Pubkey, BinArray>,
        bitmap_ext: Option<&BinArrayBitmapExtension>,
        clock: &Clock,
        mint_x: &Account,
        mint_y: &Account,
        take_count: u8,
    ) -> ArbResult<Vec<Pubkey>> {
        let candidates =
            get_bin_array_pubkeys_for_swap(*pool, lb_pair, bitmap_ext, swap_for_y, take_count)
                .map_err(|error| protocol_err("dlmm bin arrays for swap", error))?;
        if candidates.is_empty() {
            return Err(ArbError::Protocol(
                "DLMM commons returned no bin arrays for the swap".into(),
            ));
        }

        for count in 1..=candidates.len() {
            let prefix = &candidates[..count];
            let mut subset = HashMap::with_capacity(count);
            for key in prefix {
                let Some(array) = bin_arrays.get(key) else {
                    return Err(ArbError::Risk(RiskRejection::MissingAccount(
                        key.to_string(),
                    )));
                };
                subset.insert(*key, *array);
            }
            match quote_exact_in(
                *pool, lb_pair, amount_in, swap_for_y, subset, bitmap_ext, clock, mint_x, mint_y,
            ) {
                // The pinned commons::quote_exact_in implementation loops until
                // the input is fully consumed and returns Err("Pool out of liquidity")
                // if it cannot obtain another bin array. SwapExactInQuote intentionally
                // exposes no amount_left field; therefore Ok is the full-fill signal.
                Ok(_) => return Ok(prefix.to_vec()),
                Err(_) => continue,
            }
        }

        Err(ArbError::Protocol(
            "no commons bin-array prefix fully consumes the requested input".into(),
        ))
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
        self.bin_ladder_boundaries_from_state(&state, swap_for_y, view.clock.unix_timestamp)
    }

    /// Shared traversal for depth summaries and BAMOS boundary candidates.
    /// It walks only the BinArrays already hydrated in this snapshot, jumping
    /// across uninitialized gaps to match `commons::quote_exact_in`.
    fn bin_ladder_boundaries_from_state(
        &self,
        state: &QuoteState,
        swap_for_y: SwapForY,
        unix_timestamp: i64,
    ) -> Option<Vec<DepthBoundary>> {
        let total_fee_rate = current_total_fee_rate(&state.lb_pair, unix_timestamp)?;
        let active_id = state.lb_pair.active_id;
        let bin_step = state.lb_pair.bin_step;
        let support_limit_order = state.lb_pair.is_support_limit_order();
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
                let out_amount =
                    bin.get_max_amount_out_with_limit_orders(swap_for_y.0, support_limit_order);
                if out_amount > 0 && price > 0 {
                    let (marginal_rate, input_for_bin) =
                        bin_rate_and_input(swap_for_y.0, out_amount, price, total_fee_rate)?;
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

/// Current total fee after the same reference update `quote_exact_in` applies
/// once, then the volatility update for the active bin. `None` when that
/// update overflows or the rate is not a fraction of `FEE_PRECISION`.
/// A clock behind `last_update_timestamp` is rejected by the quote
/// precondition; this helper does not invent a fee for that case.
fn current_total_fee_rate(lb_pair: &LbPair, unix_timestamp: i64) -> Option<u128> {
    let mut pair = *lb_pair;
    pair.update_references(unix_timestamp).ok()?;
    pair.update_volatility_accumulator().ok()?;
    let rate = pair.get_total_fee().ok()?;
    let precision = u128::from(commons::FEE_PRECISION);
    if rate >= precision {
        None
    } else {
        Some(rate)
    }
}

/// Return a schedule-specific explanation when the active Token-2022 epoch
/// charges an amount-dependent transfer fee. Exact quotes support this
/// schedule; the continuous optimizer does not yet model its ceil/cap staircase.
fn token_2022_fee_schedule_reason(
    mint: &Account,
    mint_key: &Pubkey,
    epoch: u64,
    side: &str,
) -> ArbResult<Option<String>> {
    let Some(schedule) = commons::get_epoch_transfer_fee(mint, epoch)
        .map_err(|error| protocol_err("DLMM Token-2022 transfer-fee schedule", error))?
    else {
        return Ok(None);
    };
    let schedule_epoch = u64::from(schedule.epoch);
    let basis_points = u16::from(schedule.transfer_fee_basis_points);
    let maximum_fee = u64::from(schedule.maximum_fee);
    if basis_points == 0 || maximum_fee == 0 {
        return Ok(None);
    }
    Ok(Some(format!(
        "DLMM {side} mint {mint_key} has an active Token-2022 transfer-fee schedule (clock_epoch={epoch}, schedule_epoch={schedule_epoch}, basis_points={basis_points}, maximum_fee_raw={maximum_fee}); exact quotes apply it, but analytical sizing rejects the amount-dependent ceil/cap staircase"
    )))
}

/// Marginal rate (raw output per raw input, exact `num / den`) and the raw
/// input that fully consumes `out_amount` at one bin priced `price`
/// (Q64.64 Y-raw per X-raw). The input ceiling is then shrunk by
/// `total_fee_rate` so the hint does not treat the pre-fee amount as
/// executable. A zero rate leaves the price ratio unchanged. Transfer fees
/// stay outside this hint. Admission is still `quote_exact_in`.
fn bin_rate_and_input(
    swap_for_y: bool,
    out_amount: u64,
    price: u128,
    total_fee_rate: u128,
) -> Option<((u128, u128), u128)> {
    let q64_one: u128 = 1u128 << 64;
    let out = u128::from(out_amount);
    let (rate_num, rate_den, in_consumed) = if swap_for_y {
        let in_consumed = arb_math::mul_div_ceil(out, q64_one, price).ok()?;
        (price, q64_one, in_consumed)
    } else {
        let in_consumed = arb_math::mul_div_ceil(out, price, q64_one).ok()?;
        (q64_one, price, in_consumed)
    };
    if total_fee_rate == 0 {
        return Some(((rate_num, rate_den), in_consumed));
    }
    let precision = u128::from(commons::FEE_PRECISION);
    let kept = precision.checked_sub(total_fee_rate)?;
    let input = arb_math::mul_div_floor(in_consumed, kept, precision).ok()?;
    let num = rate_num.checked_mul(kept)?;
    let den = rate_den.checked_mul(precision)?;
    Some(((num, den), input))
}

impl MeteoraDlmmAdapter {
    /// Cumulative gross inputs of the first four non-empty bins, including
    /// limit-order liquidity when the pool mode prices it.
    ///
    /// The analytical curve returns nothing as soon as it sees a limit order,
    /// which dropped every earlier bin. This walk uses the same reference
    /// update, per-bin volatility update, and fee inclusion as
    /// `commons::quote_exact_in`. It stops at a missing array instead of
    /// jumping the gap. Amount-dependent Token-2022 fees still produce no
    /// boundary, because those fees are not a fixed bin edge.
    fn limit_order_boundary_capacities(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
        out: &mut [u128],
    ) -> arb_protocol_interface::BoundaryFill {
        out.fill(0);
        let Ok(state) = self.load_quote_state(pool, view, swap_for_y) else {
            return arb_protocol_interface::BoundaryFill::unsupported_only();
        };
        let epoch = view.clock.epoch;
        let (input_mint, output_mint, input_key, output_key) = if swap_for_y.0 {
            (
                &state.mint_x,
                &state.mint_y,
                &state.lb_pair.token_x_mint,
                &state.lb_pair.token_y_mint,
            )
        } else {
            (
                &state.mint_y,
                &state.mint_x,
                &state.lb_pair.token_y_mint,
                &state.lb_pair.token_x_mint,
            )
        };
        if token_2022_fee_schedule_reason(input_mint, input_key, epoch, "input")
            .ok()
            .and_then(|reason| reason)
            .is_some()
            || token_2022_fee_schedule_reason(output_mint, output_key, epoch, "output")
                .ok()
                .and_then(|reason| reason)
                .is_some()
        {
            return arb_protocol_interface::BoundaryFill::unsupported_only();
        }

        let mut fee_pair = state.lb_pair;
        if fee_pair
            .update_references(view.clock.unix_timestamp)
            .is_err()
        {
            return arb_protocol_interface::BoundaryFill::unsupported_only();
        }
        let support_limit_order = fee_pair.is_support_limit_order();
        let fee_on_input = fee_pair.fee_on_input(swap_for_y.0);
        let active_id = state.lb_pair.active_id;
        let bin_step = state.lb_pair.bin_step;
        let Ok(active_array_index) = BinArray::bin_id_to_bin_array_index(active_id) else {
            return arb_protocol_interface::BoundaryFill::unsupported_only();
        };
        let active_array_index = i64::from(active_array_index);
        if state.bin_arrays.is_empty() {
            return arb_protocol_interface::BoundaryFill::unsupported_only();
        }
        let mut ordered: Vec<&BinArray> = state
            .bin_arrays
            .values()
            .filter(|array| {
                if swap_for_y.0 {
                    array.index <= active_array_index
                } else {
                    array.index >= active_array_index
                }
            })
            .collect();
        if swap_for_y.0 {
            ordered.sort_unstable_by_key(|array| std::cmp::Reverse(array.index));
        } else {
            ordered.sort_unstable_by_key(|array| array.index);
        }
        if ordered
            .first()
            .is_none_or(|array| array.index != active_array_index)
        {
            return arb_protocol_interface::BoundaryFill::unsupported_only();
        }

        let Ok(bins_per_array) = i32::try_from(MAX_BIN_PER_ARRAY) else {
            return arb_protocol_interface::BoundaryFill::unsupported_only();
        };
        let mut cumulative = 0u128;
        let mut count = 0usize;
        let mut truncated = false;
        let mut last_written = 0u128;
        let array_direction = if swap_for_y.0 { -1i64 } else { 1i64 };
        let mut expected_array_index = active_array_index;
        let ordered_len = ordered.len();
        for (array_position, array) in ordered.into_iter().enumerate() {
            if array.index != expected_array_index {
                break;
            }
            let Some(next_expected) = expected_array_index.checked_add(array_direction) else {
                break;
            };
            expected_array_index = next_expected;
            let Ok(array_index) = i32::try_from(array.index) else {
                break;
            };
            let Some(lower_bin) = array_index.checked_mul(bins_per_array) else {
                break;
            };
            let Some(upper_bin) = lower_bin.checked_add(bins_per_array - 1) else {
                break;
            };
            let (mut bin_id, end_bin, step) = if swap_for_y.0 {
                (
                    if array.index == active_array_index {
                        active_id.min(upper_bin)
                    } else {
                        upper_bin
                    },
                    lower_bin,
                    -1i32,
                )
            } else {
                (
                    if array.index == active_array_index {
                        active_id.max(lower_bin)
                    } else {
                        lower_bin
                    },
                    upper_bin,
                    1i32,
                )
            };
            loop {
                let Ok(bin) = array.get_bin(bin_id) else {
                    break;
                };
                let price = if bin.price == 0 {
                    let Ok(derived) = get_price_from_id(bin_id, bin_step) else {
                        return arb_protocol_interface::BoundaryFill {
                            written: count,
                            truncated,
                            unsupported: false,
                        };
                    };
                    derived
                } else {
                    bin.price
                };
                let mm_out = bin.get_max_amount_out(swap_for_y.0);
                let (open_order, processed_order) = if support_limit_order {
                    bin.get_limit_order_amounts_by_direction(swap_for_y.0)
                } else {
                    (0, 0)
                };
                if (mm_out > 0 || open_order > 0 || processed_order > 0) && price > 0 {
                    if fee_pair.update_volatility_accumulator().is_err() {
                        return arb_protocol_interface::BoundaryFill {
                            written: count,
                            truncated,
                            unsupported: false,
                        };
                    }
                    let Some(net_input) = limit_order_net_input(
                        bin,
                        price,
                        swap_for_y.0,
                        mm_out,
                        processed_order,
                        open_order,
                    ) else {
                        return arb_protocol_interface::BoundaryFill {
                            written: count,
                            truncated,
                            unsupported: false,
                        };
                    };
                    let gross_input = if fee_on_input {
                        let Ok(net_u64) = u64::try_from(net_input) else {
                            return arb_protocol_interface::BoundaryFill {
                                written: count,
                                truncated,
                                unsupported: false,
                            };
                        };
                        let Ok(fee) = fee_pair.compute_fee(net_u64) else {
                            return arb_protocol_interface::BoundaryFill {
                                written: count,
                                truncated,
                                unsupported: false,
                            };
                        };
                        net_input.saturating_add(u128::from(fee))
                    } else {
                        net_input
                    };
                    if gross_input > 0 {
                        let Some(next) = cumulative.checked_add(gross_input) else {
                            return arb_protocol_interface::BoundaryFill {
                                written: count,
                                truncated,
                                unsupported: false,
                            };
                        };
                        if count == 0 || next > last_written {
                            if count == out.len() {
                                truncated = true;
                                return arb_protocol_interface::BoundaryFill {
                                    written: count,
                                    truncated,
                                    unsupported: false,
                                };
                            }
                            cumulative = next;
                            out[count] = cumulative;
                            last_written = cumulative;
                            count += 1;
                        }
                    }
                }
                if bin_id == end_bin {
                    break;
                }
                if fee_pair.advance_active_bin(swap_for_y.0).is_err() {
                    return arb_protocol_interface::BoundaryFill {
                        written: count,
                        truncated,
                        unsupported: false,
                    };
                }
                let Some(next_bin) = bin_id.checked_add(step) else {
                    return arb_protocol_interface::BoundaryFill {
                        written: count,
                        truncated,
                        unsupported: false,
                    };
                };
                bin_id = next_bin;
            }
            if array_position + 1 < ordered_len
                && fee_pair.advance_active_bin(swap_for_y.0).is_err()
            {
                return arb_protocol_interface::BoundaryFill {
                    written: count,
                    truncated,
                    unsupported: false,
                };
            }
        }
        arb_protocol_interface::BoundaryFill {
            written: count,
            truncated,
            unsupported: false,
        }
    }
}

/// Net input that exhausts one bin: market-maker inventory, then the
/// processed limit order, then the open limit order. Each piece uses the
/// SDK ceiling. Summing the three ceilings matches `get_amount_in` in the
/// pinned quote, rather than ceiling the combined output once.
fn limit_order_net_input(
    bin: &commons::dlmm::types::Bin,
    price: u128,
    swap_for_y: bool,
    mm_out: u64,
    processed_order: u64,
    open_order: u64,
) -> Option<u128> {
    let mut net = 0u128;
    if mm_out > 0 {
        net = net.checked_add(u128::from(bin.get_max_amount_in(price, swap_for_y).ok()?))?;
    }
    for amount in [processed_order, open_order] {
        if amount == 0 {
            continue;
        }
        net = net.checked_add(u128::from(amount_in_for_out(amount, price, swap_for_y)?))?;
    }
    Some(net)
}

fn amount_in_for_out(amount_out: u64, price: u128, swap_for_y: bool) -> Option<u64> {
    if amount_out == 0 || price == 0 {
        return Some(0);
    }
    let scale = 1u128 << 64;
    let raw = if swap_for_y {
        arb_math::mul_div_ceil(u128::from(amount_out), scale, price).ok()?
    } else {
        arb_math::mul_div_ceil(u128::from(amount_out), price, scale).ok()?
    };
    u64::try_from(raw).ok()
}

impl DexAdapter for MeteoraDlmmAdapter {
    fn analytic_curve_profile_rejection_reason(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<String> {
        let state = match self.load_quote_state(pool, view, swap_for_y) {
            Ok(state) => state,
            Err(error) => {
                return Some(format!("DLMM quote-state hydration failed: {error}"));
            }
        };

        let epoch = view.clock.epoch;
        let (input_mint, output_mint) = if swap_for_y.0 {
            (&state.mint_x, &state.mint_y)
        } else {
            (&state.mint_y, &state.mint_x)
        };
        match token_2022_fee_schedule_reason(
            input_mint,
            if swap_for_y.0 {
                &state.lb_pair.token_x_mint
            } else {
                &state.lb_pair.token_y_mint
            },
            epoch,
            "input",
        ) {
            Ok(Some(reason)) => return Some(reason),
            Ok(None) => {}
            Err(error) => {
                return Some(format!(
                    "DLMM input Token-2022 schedule decode failed: {error}"
                ))
            }
        }
        match token_2022_fee_schedule_reason(
            output_mint,
            if swap_for_y.0 {
                &state.lb_pair.token_y_mint
            } else {
                &state.lb_pair.token_x_mint
            },
            epoch,
            "output",
        ) {
            Ok(Some(reason)) => return Some(reason),
            Ok(None) => {}
            Err(error) => {
                return Some(format!(
                    "DLMM output Token-2022 schedule decode failed: {error}"
                ))
            }
        }
        if current_total_fee_rate(&state.lb_pair, view.clock.unix_timestamp).is_none() {
            return Some(
                "DLMM current volatility/reference fee could not be computed from the snapshot clock"
                    .into(),
            );
        }
        if state.bin_arrays.is_empty() {
            return Some("DLMM has no hydrated BinArray accounts in the quote snapshot".into());
        }
        let active_array_idx = match BinArray::bin_id_to_bin_array_index(state.lb_pair.active_id) {
            Ok(index) => i64::from(index),
            Err(error) => return Some(format!("DLMM active bin index is invalid: {error}")),
        };
        let has_active_array = state
            .bin_arrays
            .values()
            .any(|array| array.index == active_array_idx);
        if !has_active_array {
            return Some(format!(
                "DLMM active BinArray {active_array_idx} is missing from the hydrated snapshot"
            ));
        }

        // A matching limit order is not represented by the ordinary-bin curve.
        for array in state.bin_arrays.values() {
            let array_index = match i32::try_from(array.index) {
                Ok(index) => index,
                Err(_) => continue,
            };
            let bins_per_array = match i32::try_from(MAX_BIN_PER_ARRAY) {
                Ok(value) => value,
                Err(_) => continue,
            };
            let lower = match array_index.checked_mul(bins_per_array) {
                Some(value) => value,
                None => continue,
            };
            let upper = match lower.checked_add(bins_per_array - 1) {
                Some(value) => value,
                None => continue,
            };
            let step = if swap_for_y.0 { -1 } else { 1 };
            let mut bin_id = if swap_for_y.0 { upper } else { lower };
            loop {
                if let Ok(bin) = array.get_bin(bin_id) {
                    let (open_order, processed_order) =
                        bin.get_limit_order_amounts_by_direction(swap_for_y.0);
                    if open_order > 0 || processed_order > 0 {
                        return Some(
                            "DLMM has limit-order liquidity in the selected direction; the bin curve excludes it"
                                .into(),
                        );
                    }
                }
                if bin_id == if swap_for_y.0 { lower } else { upper } {
                    break;
                }
                match bin_id.checked_add(step) {
                    Some(next) => bin_id = next,
                    None => break,
                }
            }
        }
        Some(
            "DLMM has no representable directional bin segment (zero bin liquidity/price or checked curve arithmetic failed)"
                .into(),
        )
    }

    fn analytic_curve_profile(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<AnalyticCurveProfile> {
        let state = self.load_quote_state(pool, view, swap_for_y).ok()?;

        let epoch = view.clock.epoch;
        if token_2022_fee_schedule_reason(
            if swap_for_y.0 {
                &state.mint_x
            } else {
                &state.mint_y
            },
            if swap_for_y.0 {
                &state.lb_pair.token_x_mint
            } else {
                &state.lb_pair.token_y_mint
            },
            epoch,
            "input",
        )
        .ok()?
        .is_some()
            || token_2022_fee_schedule_reason(
                if swap_for_y.0 {
                    &state.mint_y
                } else {
                    &state.mint_x
                },
                if swap_for_y.0 {
                    &state.lb_pair.token_y_mint
                } else {
                    &state.lb_pair.token_x_mint
                },
                epoch,
                "output",
            )
            .ok()?
            .is_some()
        {
            return None;
        }

        // The SDK updates time-based references once per swap. Dynamic fee
        // accumulator updates then happen before each non-empty bin.
        let mut fee_pair = state.lb_pair;
        fee_pair.update_references(view.clock.unix_timestamp).ok()?;
        let precision = u128::from(commons::FEE_PRECISION);
        let fee_on_input = fee_pair.fee_on_input(swap_for_y.0);
        let active_id = state.lb_pair.active_id;
        let bin_step = state.lb_pair.bin_step;
        let active_array_idx = i64::from(BinArray::bin_id_to_bin_array_index(active_id).ok()?);
        if state.bin_arrays.is_empty() {
            return None;
        }

        let mut ordered: Vec<&BinArray> = state
            .bin_arrays
            .values()
            .filter(|array| {
                if swap_for_y.0 {
                    array.index <= active_array_idx
                } else {
                    array.index >= active_array_idx
                }
            })
            .collect();
        if swap_for_y.0 {
            ordered.sort_unstable_by_key(|array| std::cmp::Reverse(array.index));
        } else {
            ordered.sort_unstable_by_key(|array| array.index);
        }
        // Start from the active bin's own array and never jump over an
        // unhydrated array. A missing array could contain better-priced
        // liquidity and would invalidate a global optimum claim.
        if ordered
            .first()
            .is_none_or(|array| array.index != active_array_idx)
        {
            return None;
        }

        let bins_per_array = i32::try_from(MAX_BIN_PER_ARRAY).ok()?;
        let mut input_start = 0u128;
        let mut output_start = 0u128;
        let mut segments = Vec::new();
        let array_direction = if swap_for_y.0 { -1i64 } else { 1i64 };
        let mut expected_array_index = active_array_idx;
        let ordered_len = ordered.len();

        for (array_position, array) in ordered.into_iter().enumerate() {
            if array.index != expected_array_index {
                break;
            }
            expected_array_index = expected_array_index.checked_add(array_direction)?;
            let array_index = i32::try_from(array.index).ok()?;
            let lower_bin = array_index.checked_mul(bins_per_array)?;
            let upper_bin = lower_bin.checked_add(bins_per_array - 1)?;
            let (mut bin_id, end_bin, step) = if swap_for_y.0 {
                (
                    if array.index == active_array_idx {
                        active_id.min(upper_bin)
                    } else {
                        upper_bin
                    },
                    lower_bin,
                    -1i32,
                )
            } else {
                (
                    if array.index == active_array_idx {
                        active_id.max(lower_bin)
                    } else {
                        lower_bin
                    },
                    upper_bin,
                    1i32,
                )
            };

            loop {
                let bin = array.get_bin(bin_id).ok()?;
                let price = if bin.price == 0 {
                    get_price_from_id(bin_id, bin_step).ok()?
                } else {
                    bin.price
                };
                // The ordinary-bin curve excludes limit orders. Reject a
                // profile that contains any matching order liquidity rather
                // than silently understate a price tier or capacity.
                let (open_order, processed_order) =
                    bin.get_limit_order_amounts_by_direction(swap_for_y.0);
                if open_order > 0 || processed_order > 0 {
                    return None;
                }
                let raw_output = bin.get_max_amount_out(swap_for_y.0);
                if raw_output > 0 && price > 0 {
                    // Match the pinned SDK: update volatility once per
                    // non-empty bin, then price this bin using that fee state.
                    fee_pair.update_volatility_accumulator().ok()?;
                    let fee_rate = fee_pair.get_total_fee().ok()?;
                    if fee_rate >= precision {
                        return None;
                    }
                    let net_input = u128::from(bin.get_max_amount_in(price, swap_for_y.0).ok()?);
                    let (gross_input, net_output) = if fee_on_input {
                        let fee =
                            u128::from(fee_pair.compute_fee(u64::try_from(net_input).ok()?).ok()?);
                        (net_input.checked_add(fee)?, u128::from(raw_output))
                    } else {
                        let fee = u128::from(fee_pair.compute_fee_from_amount(raw_output).ok()?);
                        (net_input, u128::from(raw_output).checked_sub(fee)?)
                    };
                    if gross_input == 0 || net_output == 0 {
                        return None;
                    }
                    let (marginal_rate_num, marginal_rate_den) =
                        dlmm_fee_adjusted_marginal_rate(price, swap_for_y.0, fee_rate)?;
                    segments.push(AnalyticCurveSegment {
                        fee_rate: Some((fee_rate, precision)),
                        volatility_fee_state: Some(
                            arb_protocol_interface::AnalyticVolatilityFeeState {
                                active_bin_id: fee_pair.active_id,
                                index_reference: fee_pair.v_parameters.index_reference,
                                volatility_reference: fee_pair.v_parameters.volatility_reference,
                                volatility_accumulator: fee_pair
                                    .v_parameters
                                    .volatility_accumulator,
                                last_update_timestamp: fee_pair.v_parameters.last_update_timestamp,
                            },
                        ),
                        input_start,
                        output_start,
                        input_capacity: gross_input,
                        marginal_rate_num,
                        marginal_rate_den,
                        virtual_input_reserve_num: 0,
                        virtual_input_reserve_den: 1,
                    });
                    input_start = input_start.checked_add(gross_input)?;
                    output_start = output_start.checked_add(net_output)?;
                }
                if bin_id == end_bin {
                    break;
                }
                fee_pair.advance_active_bin(swap_for_y.0).ok()?;
                bin_id = bin_id.checked_add(step)?;
            }
            if array_position + 1 < ordered_len {
                fee_pair.advance_active_bin(swap_for_y.0).ok()?;
            }
        }

        (!segments.is_empty()).then_some(AnalyticCurveProfile {
            segments,
            monotone_concave: true,
            complete: false,
        })
    }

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

    fn mint_identity(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        mint: &Pubkey,
    ) -> ArbResult<MintIdentity> {
        let lb_pair = self.decode_lb_pair(view.require(pool)?)?;
        let programs = lb_pair
            .get_token_programs()
            .map_err(|err| protocol_err("token program flags", err))?;
        let program = if lb_pair.token_x_mint == *mint {
            programs[0]
        } else if lb_pair.token_y_mint == *mint {
            programs[1]
        } else {
            return Err(ArbError::Routing(format!(
                "pool {pool}: mint {mint} is not token_x or token_y"
            )));
        };
        let snap = view.require(mint)?;
        let _validated = self.mint_account_from_snapshot(snap, &program)?;
        Ok(MintIdentity {
            token_program: program,
            decimals: spl_mint_decimals(&snap.data)?,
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

    /// Active bin, then the next bins, using the per-bin volatility update
    /// from the analytical walk. That walk applies `update_references` once
    /// and `update_volatility_accumulator` before each non-empty bin, which
    /// is the fee state `commons::quote_exact_in` uses (dlmm-sdk `1532e540`).
    /// A single active-bin fee stretched across later bins is not used here.
    ///
    /// When the analytical curve refuses a limit order, the capacities still
    /// come from that same fee schedule and include the order liquidity.
    /// Returning zero there made a pool with live bins look empty.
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
    ) -> arb_protocol_interface::BoundaryFill {
        out.fill(0);
        let Some(profile) = self.analytic_curve_profile(pool, view, swap_for_y) else {
            return self.limit_order_boundary_capacities(pool, view, swap_for_y, out);
        };
        let mut count = 0usize;
        let mut truncated = false;
        let mut last_end = 0u128;
        for segment in &profile.segments {
            let Some(end) = segment.input_start.checked_add(segment.input_capacity) else {
                break;
            };
            if end == 0 || (count > 0 && end <= last_end) {
                continue;
            }
            if count == out.len() {
                truncated = true;
                break;
            }
            out[count] = end;
            last_end = end;
            count += 1;
        }
        arb_protocol_interface::BoundaryFill {
            written: count,
            truncated,
            unsupported: false,
        }
    }

    fn discover_account_keys(
        &self,
        pool: &Pubkey,
        bootstrap: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> ArbResult<DiscoveredKeys> {
        let lb_pair = self.decode_lb_pair(bootstrap.require(pool)?)?;
        let bitmap_ext_key = self.pda_deriver.bitmap_extension(*pool).address;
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
            Ok(initial_bin_array_keys) => {
                if bitmap_ext.is_some() {
                    required.push(bitmap_ext_key);
                } else {
                    optional.push(bitmap_ext_key);
                }

                // The initial take range is consumed by every exact quote, so
                // its BinArrays are required even when they have not reached
                // AccountStore yet. Missing-from-bootstrap is not the same as
                // absent-on-chain; the bot must HTTP-hydrate these keys first.
                required.extend(initial_bin_array_keys.iter().copied());

                // Exact quotes may expand take_count when the input walks past
                // the initially loaded arrays. Discover the configured maximum
                // envelope as optional dependencies so the bot can prefetch
                // any already-initialized arrays before the optimizer probes
                // larger principals. They remain optional because DLMM may
                // legitimately have no account allocated at a farther PDA.
                // Keep the checked conversion explicit; Clippy's suggestion
                // would introduce an unwrap API, which this codebase avoids.
                #[allow(clippy::manual_unwrap_or)]
                let max_take = match u8::try_from(self.max_bin_arrays) {
                    Ok(value) => value,
                    Err(_) => u8::MAX,
                };
                if max_take > self.bin_array_take_count {
                    if let Ok(expanded_bin_array_keys) = self.required_bin_array_keys_with_take(
                        pool,
                        &lb_pair,
                        bitmap_ext.as_ref(),
                        swap_for_y,
                        max_take,
                    ) {
                        for key in expanded_bin_array_keys {
                            if !initial_bin_array_keys.contains(&key) {
                                optional.push(key);
                            }
                        }
                    }
                }
            }
            Err(ArbError::Risk(RiskRejection::MissingAccount(missing)))
                if missing == bitmap_ext_key.to_string() =>
            {
                required.push(bitmap_ext_key);
            }
            Err(ArbError::Risk(RiskRejection::PoolState(ref msg)))
                if bitmap_ext.is_none()
                    && msg.contains("no bin array with liquidity within take range") =>
            {
                // One-sided pool (RUN14): no initialized array in this
                // swap direction. Discovery must not hard-fail — the
                // scanner probes the reverse direction for every hop and
                // a route-direction quote will reject with the same
                // classified reason. Return base keys with the extension
                // optional so hydration can still prove coverage.
                optional.push(bitmap_ext_key);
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
        let (
            lb_pair,
            _bitmap_ext_key,
            mint_x,
            mint_y,
            bitmap_ext,
            required_accounts,
            traversed_aux_accounts,
            spot_price_x64,
            quote,
        ) = loop {
            let state = self.load_quote_state_with_take(pool, view, swap_for_y, take_count)?;
            validate_quote_preconditions(pool, &state.lb_pair, &view.clock)?;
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
            // Boundary-truncated walk (RUN14): commons silently stops at
            // the internal bitmap edge (-512 / 511) when no extension is
            // supplied, so a quote that exhausts the loaded arrays may
            // simply have run out of *loaded* coverage, not pool
            // liquidity. Detect that shape from the loaded indices: fewer
            // arrays than requested and the extreme array in the swap
            // direction sits exactly on the internal bitmap edge.
            let boundary_truncated =
                bitmap_ext.is_none() && loaded_count < usize::from(take_count) && {
                    let indices: Vec<i64> =
                        state.bin_arrays.values().map(|arr| arr.index).collect();
                    if swap_for_y.0 {
                        indices.iter().min() == Some(&-512)
                    } else {
                        indices.iter().max() == Some(&511)
                    }
                };
            let QuoteState {
                lb_pair,
                bitmap_ext_key,
                bin_arrays,
                mint_x,
                mint_y,
                ..
            } = state;
            match quote_exact_in(
                *pool,
                &lb_pair,
                amount_in,
                swap_for_y.0,
                bin_arrays.clone(),
                bitmap_ext.as_ref(),
                &clock,
                &mint_x,
                &mint_y,
            ) {
                // The pinned commons implementation only returns Ok after its
                // amount_left loop reaches zero; exhaustion is an Err. Keep this
                // success path fail-closed and do not inspect a non-existent field.
                Ok(q) => {
                    let traversed_aux_accounts = Self::commons_traversed_bin_arrays(
                        pool,
                        &lb_pair,
                        amount_in,
                        swap_for_y.0,
                        &bin_arrays,
                        bitmap_ext.as_ref(),
                        &clock,
                        &mint_x,
                        &mint_y,
                        u8::try_from(loaded_count.max(1)).unwrap_or(u8::MAX),
                    )?;
                    break (
                        lb_pair,
                        bitmap_ext_key,
                        mint_x,
                        mint_y,
                        bitmap_ext,
                        required_accounts,
                        traversed_aux_accounts,
                        spot_price_x64,
                        q,
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    // Replaces the dead "BitmapExtensionAccountIsNotProvided"
                    // string match (that text does not exist in the pinned
                    // commons revision): exhaustion after a boundary-
                    // truncated walk means the extension arrays were never
                    // loaded, so require the extension account instead of
                    // reporting pool illiquidity.
                    if boundary_truncated
                        && (msg.contains("Pool out of liquidity")
                            || msg.contains("not enough liquidity"))
                    {
                        return Err(ArbError::Risk(RiskRejection::MissingAccount(
                            bitmap_ext_key.to_string(),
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

        let execution_price_x64 = arb_math::execution_price_x64(quote.amount_out, amount_in);
        let price_impact_bps = execution_price_x64
            .zip(spot_price_x64)
            .and_then(|(execution, spot)| arb_math::price_impact_bps_from_prices(execution, spot));

        let (input_mint, output_mint, input_mint_account, output_mint_account) = if swap_for_y.0 {
            (lb_pair.token_x_mint, lb_pair.token_y_mint, &mint_x, &mint_y)
        } else {
            (lb_pair.token_y_mint, lb_pair.token_x_mint, &mint_y, &mint_x)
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
        let fee_mint = if lb_pair.fee_on_input(swap_for_y.0) {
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
            // Pinned commons `SwapExactInQuote` has no creator-fee field.
            // DLMM trading fees are the protocol/LP split only.
            creator_fee: 0,
            creator_fee_mint: fee_mint,
            creator_fee_on_output: false,
            input_transfer_fee,
            output_transfer_fee,
            execution_price_x64,
            spot_price_x64,
            price_impact_bps,
            next_initialized_tick: None,
            swap_for_y,
            // `commons::quote_exact_in` copies `LbPair` internally and
            // `SwapExactInQuote` returns only amount_out, fee, and
            // protocol_fee. The ending active bin is not on that struct, and
            // the fee-aware depth walk is not the commons quote, so this
            // stays unset rather than inventing a landing bin.
            end_bin: None,
            traversed_aux_accounts,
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

        let event_authority = self.pda_deriver.event_authority().address;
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

#[cfg(test)]
mod collect_fee_mode_tests {
    use super::validate_collect_fee_mode;
    use arb_errors::ArbError;
    use solana_pubkey::Pubkey;

    #[test]
    fn rejects_unknown_collect_fee_mode_fail_closed() {
        let pool = Pubkey::new_unique();
        let err = validate_collect_fee_mode(&pool, 2).unwrap_err();
        match err {
            ArbError::Risk(arb_errors::RiskRejection::PoolState(msg)) => {
                assert!(msg.contains("unsupported collect_fee_mode 2"));
                assert!(msg.contains("refusing to assume fee semantics"));
            }
            other => panic!("expected PoolState rejection, got {other:?}"),
        }
    }

    #[test]
    fn accepts_known_collect_fee_modes() {
        let pool = Pubkey::new_unique();
        validate_collect_fee_mode(&pool, 0).expect("mode 0 should be accepted");
        validate_collect_fee_mode(&pool, 1).expect("mode 1 should be accepted");
    }
}

#[cfg(test)]
mod analytical_curve_tests {
    use super::*;

    #[test]
    fn fixed_bin_marginal_rate_uses_price_direction_and_fee_not_capacity_rounding() {
        let q64 = 1u128 << 64;
        // Price 2.0, fee 1%: X->Y marginal output is 1.98.
        assert_eq!(
            dlmm_fee_adjusted_marginal_rate(2 * q64, true, 10_000_000),
            Some((99, 50))
        );
        // Reverse direction is 0.5 * 0.99 = 0.495.
        assert_eq!(
            dlmm_fee_adjusted_marginal_rate(2 * q64, false, 10_000_000),
            Some((99, 200))
        );
        assert_eq!(
            dlmm_fee_adjusted_marginal_rate(2 * q64, true, 0),
            Some((2, 1))
        );
        assert_eq!(
            dlmm_fee_adjusted_marginal_rate(2 * q64, false, 0),
            Some((1, 2))
        );
    }

    #[test]
    fn input_and_output_fee_modes_share_the_same_continuous_net_slope() {
        let q64 = 1u128 << 64;
        let precision = u128::from(commons::FEE_PRECISION);
        let fee_rate = precision / 100; // 1%
        let price = 2u128;

        // Mirrors the pinned DLMM SDK's input-fee formula:
        // fee = ceil(net_input * f / (1-f)).
        let net_input = 99_000u128;
        let input_fee = (net_input * fee_rate).div_ceil(precision - fee_rate);
        let gross_user_input = net_input + input_fee;
        let input_mode_output = net_input * price;

        // Mirrors compute_fee_from_amount(): ceil(gross_output * f).
        let gross_output = 200_000u128;
        let output_fee = (gross_output * fee_rate).div_ceil(precision);
        let output_mode_net = gross_output - output_fee;

        assert_eq!(input_fee, 1_000);
        assert_eq!(gross_user_input, 100_000);
        assert_eq!(input_mode_output, 198_000);
        assert_eq!(output_fee, 2_000);
        assert_eq!(output_mode_net, 198_000);
        assert_eq!(
            dlmm_fee_adjusted_marginal_rate(2 * q64, true, fee_rate),
            Some((99, 50))
        );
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
