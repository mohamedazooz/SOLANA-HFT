//! Stage 1 — background static & security gate (cold path; allocation
//! allowed here, never on the hot path).
//!
//! Validates pool lifecycle, Kamino reserve lifecycle/allowlist, SPL
//! Token / Token-2022 mint safety (TLV extensions parsed without
//! panicking on unknown extensions), and classifies the curve with fees
//! normalized to integer ppm.

use crate::config::FilterConfig;
use crate::metrics::FilterMetrics;
use crate::types::{
    CurveKind, KaminoReserveMeta, MintMeta, PoolLifecycle, PoolMeta, RejectReason,
    StaticPoolProfile, TransferFeeInfo, PPM_ONE,
};
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use spl_token_2022::extension::{
    default_account_state::DefaultAccountState, pausable::PausableConfig,
    permanent_delegate::PermanentDelegate, transfer_fee::TransferFeeConfig,
    transfer_hook::TransferHook, BaseStateWithExtensions, ExtensionType, StateWithExtensions,
};
use spl_token_2022::state::{AccountState, Mint as Mint2022};

/// Evaluate the static gate. See module docs for the check order.
pub fn evaluate_static(
    pool: &PoolMeta,
    mint_a: &MintMeta,
    mint_b: &MintMeta,
    kamino_reserve: &KaminoReserveMeta,
    cfg: &FilterConfig,
) -> Result<StaticPoolProfile, RejectReason> {
    evaluate_static_inner(pool, mint_a, mint_b, kamino_reserve, cfg)
}

/// Metered variant: records pass/rejection into `metrics`.
pub fn evaluate_static_metered(
    pool: &PoolMeta,
    mint_a: &MintMeta,
    mint_b: &MintMeta,
    kamino_reserve: &KaminoReserveMeta,
    cfg: &FilterConfig,
    metrics: &FilterMetrics,
) -> Result<StaticPoolProfile, RejectReason> {
    match evaluate_static_inner(pool, mint_a, mint_b, kamino_reserve, cfg) {
        Ok(profile) => {
            metrics.record_static_pass();
            Ok(profile)
        }
        Err(reason) => {
            metrics.record_reject(reason);
            Err(reason)
        }
    }
}

fn evaluate_static_inner(
    pool: &PoolMeta,
    mint_a: &MintMeta,
    mint_b: &MintMeta,
    kamino_reserve: &KaminoReserveMeta,
    cfg: &FilterConfig,
) -> Result<StaticPoolProfile, RejectReason> {
    // 1. Pool lifecycle.
    if pool.lifecycle != PoolLifecycle::Active {
        return Err(RejectReason::PoolNotActive);
    }
    if pool.mint_x == pool.mint_y || mint_a.pubkey == mint_b.pubkey {
        return Err(RejectReason::InvalidRoute);
    }
    let pair_matches = (pool.mint_x == mint_a.pubkey && pool.mint_y == mint_b.pubkey)
        || (pool.mint_x == mint_b.pubkey && pool.mint_y == mint_a.pubkey);
    if !pair_matches {
        return Err(RejectReason::InvalidRoute);
    }

    // 2. Mint existence, program, allowlist.
    for mint in [mint_a, mint_b] {
        if !mint.is_initialized {
            return Err(RejectReason::MintUninitialized);
        }
        if mint.token_program != spl_token::ID && mint.token_program != spl_token_2022::ID {
            return Err(RejectReason::MintUninitialized);
        }
        if !cfg.allows_mint(&mint.pubkey) {
            return Err(RejectReason::MintNotAllowlisted);
        }
    }

    // 3. Token / Token-2022 safety inspection.
    for mint in [mint_a, mint_b] {
        if mint.has_permanent_delegate
            || mint.is_non_transferable
            || mint.default_account_frozen
            || mint.is_paused
        {
            return Err(RejectReason::MintUnsafe);
        }
        if mint.has_active_transfer_hook
            && cfg.reject_transfer_hook
            && !cfg.allows_transfer_hook(&mint.pubkey)
        {
            return Err(RejectReason::MintUnsafe);
        }
        if mint.has_freeze_authority && cfg.reject_freeze_authority {
            return Err(RejectReason::FreezeAuthorityActive);
        }
    }

    // 4. Kamino reserve lifecycle + allowlist (per borrow mint).
    if !cfg.allows_mint(&kamino_reserve.mint) {
        return Err(RejectReason::MintNotAllowlisted);
    }
    match cfg.kamino_reserve_for(&kamino_reserve.mint) {
        Some(allowlisted) if allowlisted == kamino_reserve.reserve => {}
        _ => return Err(RejectReason::NoKaminoReserve),
    }
    if kamino_reserve.mint != pool.mint_x && kamino_reserve.mint != pool.mint_y {
        return Err(RejectReason::InvalidRoute);
    }
    if !kamino_reserve.is_active || !kamino_reserve.flash_enabled {
        return Err(RejectReason::KaminoReserveInactive);
    }
    if kamino_reserve.flash_fee_ppm > PPM_ONE {
        return Err(RejectReason::KaminoFeeInvalid);
    }
    if kamino_reserve.available_amount == 0 {
        return Err(RejectReason::KaminoLiquidityCap);
    }

    // 5. Curve classification & unified fee units.
    if pool.fee_ppm > PPM_ONE {
        return Err(RejectReason::CurveMismatch);
    }
    match pool.curve {
        CurveKind::Clmm | CurveKind::DlmmPro => match pool.tick_spacing {
            Some(spacing) if spacing > 0 => {}
            _ => return Err(RejectReason::CurveMismatch),
        },
        CurveKind::Dlmm => match pool.bin_step {
            Some(step) if step > 0 => {}
            _ => return Err(RejectReason::CurveMismatch),
        },
        CurveKind::ConstantProduct
        | CurveKind::StableSwap
        | CurveKind::AmmV4
        | CurveKind::DammV1
        | CurveKind::DammV2 => {}
    }
    // When a venue is classified, its program curve must agree.
    if let Some(venue) = pool.venue {
        if venue.curve() != pool.curve {
            return Err(RejectReason::CurveMismatch);
        }
    }

    let fee_for = |mint: &MintMeta| -> (u16, u64) {
        mint.transfer_fee
            .map(|f| (f.current_bps, f.maximum_fee))
            .unwrap_or((0, u64::MAX))
    };
    let ((transfer_fee_x_bps, transfer_fee_x_max), (transfer_fee_y_bps, transfer_fee_y_max)) =
        if pool.mint_x == mint_a.pubkey {
            (fee_for(mint_a), fee_for(mint_b))
        } else {
            (fee_for(mint_b), fee_for(mint_a))
        };

    Ok(StaticPoolProfile {
        pool: pool.pubkey,
        mint_x: pool.mint_x,
        mint_y: pool.mint_y,
        curve: pool.curve,
        venue: pool.venue,
        fee_ppm: pool.fee_ppm,
        transfer_fee_x_bps,
        transfer_fee_y_bps,
        transfer_fee_x_max,
        transfer_fee_y_max,
        tick_spacing: pool.tick_spacing,
        bin_step: pool.bin_step,
    })
}

/// Authoritative classification outcome for a single Token-2022 extension
/// within a DEX/adapter context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenExtensionSupport {
    /// Supported directly with raw-unit accounting and standard CPI transfers.
    Supported,
    /// Supported only when ExtraAccountMetaList PDA is verified and extra metas are resolved.
    SupportedWithExtraAccounts,
    /// Known extension not supported by the target DEX/adapter configuration.
    Unsupported,
    /// Extension introduces unresolved custody, freeze, or transfer-math risk.
    Unsafe,
    /// Unrecognized TLV extension discriminant; fail-closed when configured.
    Unknown,
}

impl TokenExtensionSupport {
    /// Stable lowercase identifier for diagnostics and reports.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Supported => "supported",
            Self::SupportedWithExtraAccounts => "supported_with_extra_accounts",
            Self::Unsupported => "unsupported",
            Self::Unsafe => "unsafe",
            Self::Unknown => "unknown",
        }
    }
}

/// Single extension entry classified for a Token-2022 mint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintExtensionEntry {
    /// Canonical extension name.
    pub extension_name: &'static str,
    /// Contextual support classification.
    pub support: TokenExtensionSupport,
    /// Context detail explaining classification.
    pub detail: &'static str,
}

/// Contextual Token-2022 policy aligned with a target DEX adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DexToken2022SupportPolicy {
    /// Adapter only supports classic SPL Token (no Token-2022 mints).
    pub classic_spl_only: bool,
    /// Adapter can execute active Token-2022 TransferHooks when ExtraAccountMetaList resolves.
    pub supports_active_transfer_hook: bool,
    /// Explicit mint allowlist for active TransferHook execution (empty = reject all active hooks).
    pub transfer_hook_allowlist: Vec<Pubkey>,
    /// Explicit adapter opt-in for PermanentDelegate mints (false by default).
    pub allows_permanent_delegate: bool,
    /// Reject unrecognized Token-2022 TLV extensions.
    pub reject_unknown_extensions: bool,
}

impl Default for DexToken2022SupportPolicy {
    fn default() -> Self {
        Self {
            classic_spl_only: false,
            supports_active_transfer_hook: false,
            transfer_hook_allowlist: Vec::new(),
            allows_permanent_delegate: false,
            reject_unknown_extensions: true,
        }
    }
}

impl DexToken2022SupportPolicy {
    /// Build the authoritative Stage-0 policy matching each workspace DEX adapter.
    pub fn for_dex(dex: &str, transfer_hook_allowlist: &[Pubkey]) -> Self {
        let classic_spl_only = matches!(
            dex,
            "Raydium-AMMv4" | "Raydium-Stable" | "DAMM-V1" | "Meteora-DAMM-V1"
        );
        // Currently only Meteora DLMM implements swap2 TransferHook extra account resolution
        // (and even there, only for explicitly allowlisted mints with valid ExtraAccountMetaList).
        let supports_active_transfer_hook = matches!(dex, "Meteora-DLMM");
        Self {
            classic_spl_only,
            supports_active_transfer_hook,
            transfer_hook_allowlist: transfer_hook_allowlist.to_vec(),
            allows_permanent_delegate: false,
            reject_unknown_extensions: true,
        }
    }

    /// True if `mint` has explicit adapter and allowlist permission for active TransferHook.
    pub fn allows_transfer_hook(&self, mint: &Pubkey) -> bool {
        self.supports_active_transfer_hook && self.transfer_hook_allowlist.contains(mint)
    }
}

/// Complete authoritative mint safety & extension classification result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedMintSafety {
    /// Parsed `MintMeta`.
    pub meta: MintMeta,
    /// True when owned by `spl_token_2022::ID`.
    pub is_token2022: bool,
    /// Current-epoch transfer fee in bps (`0` if absent).
    pub epoch_transfer_fee_bps: u16,
    /// Aggregate support status across all extensions and policy.
    pub overall_support: TokenExtensionSupport,
    /// Per-extension classification entries.
    pub extensions: Vec<MintExtensionEntry>,
    /// Hook authority from `TransferHook`, if set.
    pub transfer_hook_authority: Option<Pubkey>,
    /// Hook program ID from `TransferHook`, if set.
    pub transfer_hook_program_id: Option<Pubkey>,
    /// Permanent delegate authority, if present and non-zero.
    pub permanent_delegate: Option<Pubkey>,
    /// Rejection reason when the mint is not immediately executable.
    pub rejection_reason: Option<RejectReason>,
    /// Human-readable reason when rejected.
    pub rejection_detail: Option<String>,
}

impl ClassifiedMintSafety {
    /// True when the mint is immediately safe and supported without extra hook resolution.
    pub fn is_supported(&self) -> bool {
        self.overall_support == TokenExtensionSupport::Supported && self.rejection_reason.is_none()
    }

    /// True when the mint is allowed only after verifying `ExtraAccountMetaList` on-chain.
    pub fn requires_transfer_hook_extra_accounts(&self) -> bool {
        self.overall_support == TokenExtensionSupport::SupportedWithExtraAccounts
            && self.rejection_reason.is_none()
    }
}

fn extension_display_name(ext: ExtensionType) -> &'static str {
    match ext {
        ExtensionType::Uninitialized => "Uninitialized",
        ExtensionType::TransferFeeConfig => "TransferFeeConfig",
        ExtensionType::TransferFeeAmount => "TransferFeeAmount",
        ExtensionType::MintCloseAuthority => "MintCloseAuthority",
        ExtensionType::ConfidentialTransferMint => "ConfidentialTransferMint",
        ExtensionType::ConfidentialTransferFeeConfig => "ConfidentialTransferFeeConfig",
        ExtensionType::DefaultAccountState => "DefaultAccountState",
        ExtensionType::ImmutableOwner => "ImmutableOwner",
        ExtensionType::MemoTransfer => "MemoTransfer",
        ExtensionType::NonTransferable => "NonTransferable",
        ExtensionType::InterestBearingConfig => "InterestBearingConfig",
        ExtensionType::CpiGuard => "CpiGuard",
        ExtensionType::PermanentDelegate => "PermanentDelegate",
        ExtensionType::TransferHook => "TransferHook",
        ExtensionType::MetadataPointer => "MetadataPointer",
        ExtensionType::TokenMetadata => "TokenMetadata",
        ExtensionType::GroupPointer => "GroupPointer",
        ExtensionType::TokenGroup => "TokenGroup",
        ExtensionType::GroupMemberPointer => "GroupMemberPointer",
        ExtensionType::TokenGroupMember => "TokenGroupMember",
        ExtensionType::Pausable => "Pausable",
        ExtensionType::ScaledUiAmount => "ScaledUiAmount",
        _ => "UnknownExtension",
    }
}

/// Authoritative Stage-0 and adapter-aligned Token-2022 mint classifier.
/// Never panics on malformed or unknown TLV entries; fails closed on invalid
/// ownership, uninitialized mints, unsafe extensions, or policy mismatches.
pub fn classify_mint_with_policy(
    pubkey: Pubkey,
    owner_program: &Pubkey,
    data: &[u8],
    epoch: u64,
    policy: &DexToken2022SupportPolicy,
) -> Result<ClassifiedMintSafety, RejectReason> {
    if *owner_program == spl_token::ID {
        let mint =
            spl_token::state::Mint::unpack(data).map_err(|_| RejectReason::MintUninitialized)?;
        if !mint.is_initialized {
            return Err(RejectReason::MintUninitialized);
        }
        return Ok(ClassifiedMintSafety {
            meta: MintMeta {
                pubkey,
                decimals: mint.decimals,
                token_program: *owner_program,
                is_initialized: mint.is_initialized,
                transfer_fee: None,
                has_active_transfer_hook: false,
                has_permanent_delegate: false,
                is_non_transferable: false,
                default_account_frozen: false,
                is_paused: false,
                has_freeze_authority: mint.freeze_authority.is_some(),
            },
            is_token2022: false,
            epoch_transfer_fee_bps: 0,
            overall_support: TokenExtensionSupport::Supported,
            extensions: Vec::new(),
            transfer_hook_authority: None,
            transfer_hook_program_id: None,
            permanent_delegate: None,
            rejection_reason: None,
            rejection_detail: None,
        });
    }
    if *owner_program != spl_token_2022::ID {
        return Err(RejectReason::MintUninitialized);
    }

    let unpacked_res = StateWithExtensions::<Mint2022>::unpack(data);
    let extension_types = match unpacked_res {
        Ok(ref m) => m.get_extension_types().ok(),
        Err(_) => None,
    };
    let extension_types = match extension_types {
        Some(exts) => exts,
        None => {
            // Distinguish an uninitialized/malformed mint from a valid initialized
            // mint carrying an unknown future TLV extension tag.
            if data.len() >= 166 && data[45] == 1 && data[165] == 1 {
                let mut offset = 166usize;
                let mut saw_unknown_tlv = false;
                let mut tlv_well_formed = true;
                while offset < data.len() {
                    if data.len() - offset < 4 {
                        if data[offset..].iter().any(|b| *b != 0) {
                            tlv_well_formed = false;
                        }
                        break;
                    }
                    let ext_type = u16::from_le_bytes([data[offset], data[offset + 1]]);
                    let value_len =
                        u16::from_le_bytes([data[offset + 2], data[offset + 3]]) as usize;
                    if ext_type == 0 {
                        break;
                    }
                    let Some(value_end) =
                        offset.checked_add(4).and_then(|s| s.checked_add(value_len))
                    else {
                        tlv_well_formed = false;
                        break;
                    };
                    if value_end > data.len() {
                        tlv_well_formed = false;
                        break;
                    }
                    saw_unknown_tlv = true;
                    offset = value_end;
                }
                if tlv_well_formed && saw_unknown_tlv {
                    let base_mint = spl_token_2022::state::Mint::unpack(&data[..82])
                        .map_err(|_| RejectReason::MintUninitialized)?;
                    return Ok(ClassifiedMintSafety {
                        meta: MintMeta {
                            pubkey,
                            decimals: base_mint.decimals,
                            token_program: *owner_program,
                            is_initialized: base_mint.is_initialized,
                            transfer_fee: None,
                            has_active_transfer_hook: false,
                            has_permanent_delegate: false,
                            is_non_transferable: false,
                            default_account_frozen: false,
                            is_paused: false,
                            has_freeze_authority: base_mint.freeze_authority.is_some(),
                        },
                        is_token2022: true,
                        epoch_transfer_fee_bps: 0,
                        overall_support: TokenExtensionSupport::Unknown,
                        extensions: vec![MintExtensionEntry {
                            extension_name: "UnknownExtension",
                            support: TokenExtensionSupport::Unknown,
                            detail: "unrecognized Token-2022 TLV extension discriminant",
                        }],
                        transfer_hook_authority: None,
                        transfer_hook_program_id: None,
                        permanent_delegate: None,
                        rejection_reason: policy
                            .reject_unknown_extensions
                            .then_some(RejectReason::UnknownTokenExtension),
                        rejection_detail: policy.reject_unknown_extensions.then(|| {
                            "unrecognized Token-2022 TLV extension discriminant".to_string()
                        }),
                    });
                }
            }
            return Err(RejectReason::MintUninitialized);
        }
    };
    let mint = unpacked_res.map_err(|_| RejectReason::MintUninitialized)?;
    if !mint.base.is_initialized {
        return Err(RejectReason::MintUninitialized);
    }

    let mut meta = MintMeta {
        pubkey,
        decimals: mint.base.decimals,
        token_program: *owner_program,
        is_initialized: mint.base.is_initialized,
        transfer_fee: None,
        has_active_transfer_hook: false,
        has_permanent_delegate: false,
        is_non_transferable: false,
        default_account_frozen: false,
        is_paused: false,
        has_freeze_authority: mint.base.freeze_authority.is_some(),
    };

    let mut extensions = Vec::with_capacity(extension_types.len());
    let mut epoch_transfer_fee_bps = 0u16;
    let mut transfer_hook_authority = None;
    let mut transfer_hook_program_id = None;
    let mut permanent_delegate = None;
    let mut overall_support = TokenExtensionSupport::Supported;
    let mut rejection_reason: Option<RejectReason> = None;
    let mut rejection_detail: Option<String> = None;

    fn apply_issue(
        overall_support: &mut TokenExtensionSupport,
        rejection_reason: &mut Option<RejectReason>,
        rejection_detail: &mut Option<String>,
        support: TokenExtensionSupport,
        reason: Option<RejectReason>,
        detail: &str,
    ) {
        let severity = |s: TokenExtensionSupport| -> u8 {
            match s {
                TokenExtensionSupport::Supported => 0,
                TokenExtensionSupport::SupportedWithExtraAccounts => 1,
                TokenExtensionSupport::Unsupported => 2,
                TokenExtensionSupport::Unsafe => 3,
                TokenExtensionSupport::Unknown => 4,
            }
        };
        if severity(support) > severity(*overall_support) {
            *overall_support = support;
        }
        if let Some(reason) = reason {
            if rejection_reason.is_none() {
                *rejection_reason = Some(reason);
                *rejection_detail = Some(detail.to_string());
            }
        }
    }

    if policy.classic_spl_only {
        apply_issue(
            &mut overall_support,
            &mut rejection_reason,
            &mut rejection_detail,
            TokenExtensionSupport::Unsupported,
            Some(RejectReason::MintUnsafe),
            "Token-2022 mint unsupported on classic-SPL-only DEX",
        );
    }

    for extension in extension_types.iter().copied() {
        let ext_name = extension_display_name(extension);
        match extension {
            ExtensionType::TransferFeeConfig => {
                let config = mint
                    .get_extension::<TransferFeeConfig>()
                    .map_err(|_| RejectReason::MintUninitialized)?;
                let fee = config.get_epoch_fee(epoch);
                let bps = u16::from(fee.transfer_fee_basis_points);
                epoch_transfer_fee_bps = bps;
                meta.transfer_fee = Some(TransferFeeInfo {
                    current_bps: bps,
                    maximum_fee: u64::from(fee.maximum_fee),
                });
                extensions.push(MintExtensionEntry {
                    extension_name: ext_name,
                    support: TokenExtensionSupport::Supported,
                    detail: "modeled epoch transfer fee in integer bps/max cap",
                });
            }
            ExtensionType::TransferHook => {
                let hook = mint
                    .get_extension::<TransferHook>()
                    .map_err(|_| RejectReason::MintUninitialized)?;
                let authority: Option<Pubkey> = hook.authority.into();
                let program_id: Option<Pubkey> = hook.program_id.into();
                transfer_hook_authority = authority;
                transfer_hook_program_id = program_id;
                meta.has_active_transfer_hook = program_id.is_some() || authority.is_some();

                if program_id.is_none() && authority.is_none() {
                    extensions.push(MintExtensionEntry {
                        extension_name: ext_name,
                        support: TokenExtensionSupport::Supported,
                        detail: "TransferHook fully revoked (zero program_id and zero authority)",
                    });
                } else if program_id.is_none() && authority.is_some() {
                    let detail = "TransferHook has non-zero authority with zero program_id (unrevoked/unresolvable hook)";
                    extensions.push(MintExtensionEntry {
                        extension_name: ext_name,
                        support: TokenExtensionSupport::Unsafe,
                        detail,
                    });
                    apply_issue(
                        &mut overall_support,
                        &mut rejection_reason,
                        &mut rejection_detail,
                        TokenExtensionSupport::Unsafe,
                        Some(RejectReason::MintUnsafe),
                        detail,
                    );
                } else if policy.allows_transfer_hook(&pubkey) {
                    apply_issue(
                        &mut overall_support,
                        &mut rejection_reason,
                        &mut rejection_detail,
                        TokenExtensionSupport::SupportedWithExtraAccounts,
                        None,
                        "active TransferHook allowlisted by adapter; ExtraAccountMetaList verification required",
                    );
                    extensions.push(MintExtensionEntry {
                        extension_name: ext_name,
                        support: TokenExtensionSupport::SupportedWithExtraAccounts,
                        detail: "active TransferHook allowlisted by adapter; ExtraAccountMetaList verification required",
                    });
                } else {
                    let detail = "active TransferHook is not allowlisted/supported by target DEX";
                    extensions.push(MintExtensionEntry {
                        extension_name: ext_name,
                        support: TokenExtensionSupport::Unsupported,
                        detail,
                    });
                    apply_issue(
                        &mut overall_support,
                        &mut rejection_reason,
                        &mut rejection_detail,
                        TokenExtensionSupport::Unsupported,
                        Some(RejectReason::MintUnsafe),
                        detail,
                    );
                }
            }
            ExtensionType::PermanentDelegate => {
                let delegate_ext = mint
                    .get_extension::<PermanentDelegate>()
                    .map_err(|_| RejectReason::MintUninitialized)?;
                let delegate: Option<Pubkey> = delegate_ext.delegate.into();
                permanent_delegate = delegate;
                meta.has_permanent_delegate = delegate.is_some();
                if policy.allows_permanent_delegate {
                    extensions.push(MintExtensionEntry {
                        extension_name: ext_name,
                        support: TokenExtensionSupport::Supported,
                        detail: "PermanentDelegate explicitly enabled in adapter policy",
                    });
                } else {
                    let detail = "PermanentDelegate introduces unresolved custody/clawback risk and is rejected by DEX adapters by default";
                    extensions.push(MintExtensionEntry {
                        extension_name: ext_name,
                        support: TokenExtensionSupport::Unsafe,
                        detail,
                    });
                    apply_issue(
                        &mut overall_support,
                        &mut rejection_reason,
                        &mut rejection_detail,
                        TokenExtensionSupport::Unsafe,
                        Some(RejectReason::MintUnsafe),
                        detail,
                    );
                }
            }
            ExtensionType::NonTransferable => {
                meta.is_non_transferable = true;
                let detail = "NonTransferable mint cannot settle DEX swaps";
                extensions.push(MintExtensionEntry {
                    extension_name: ext_name,
                    support: TokenExtensionSupport::Unsafe,
                    detail,
                });
                apply_issue(
                    &mut overall_support,
                    &mut rejection_reason,
                    &mut rejection_detail,
                    TokenExtensionSupport::Unsafe,
                    Some(RejectReason::MintUnsafe),
                    detail,
                );
            }
            ExtensionType::DefaultAccountState => {
                let default_state = mint
                    .get_extension::<DefaultAccountState>()
                    .map_err(|_| RejectReason::MintUninitialized)?;
                let frozen = default_state.state != AccountState::Initialized as u8;
                meta.default_account_frozen = frozen;
                if frozen {
                    let detail =
                        "DefaultAccountState is not Initialized (fresh ATAs would be frozen)";
                    extensions.push(MintExtensionEntry {
                        extension_name: ext_name,
                        support: TokenExtensionSupport::Unsafe,
                        detail,
                    });
                    apply_issue(
                        &mut overall_support,
                        &mut rejection_reason,
                        &mut rejection_detail,
                        TokenExtensionSupport::Unsafe,
                        Some(RejectReason::MintUnsafe),
                        detail,
                    );
                } else {
                    extensions.push(MintExtensionEntry {
                        extension_name: ext_name,
                        support: TokenExtensionSupport::Supported,
                        detail: "DefaultAccountState::Initialized",
                    });
                }
            }
            ExtensionType::Pausable => {
                let config = mint
                    .get_extension::<PausableConfig>()
                    .map_err(|_| RejectReason::MintUninitialized)?;
                let paused = config.paused.0 != 0;
                meta.is_paused = paused;
                if paused {
                    let detail = "mint is currently paused via Pausable extension";
                    extensions.push(MintExtensionEntry {
                        extension_name: ext_name,
                        support: TokenExtensionSupport::Unsafe,
                        detail,
                    });
                    apply_issue(
                        &mut overall_support,
                        &mut rejection_reason,
                        &mut rejection_detail,
                        TokenExtensionSupport::Unsafe,
                        Some(RejectReason::MintUnsafe),
                        detail,
                    );
                } else {
                    extensions.push(MintExtensionEntry {
                        extension_name: ext_name,
                        support: TokenExtensionSupport::Supported,
                        detail: "Pausable extension active in unpaused state",
                    });
                }
            }
            ExtensionType::ConfidentialTransferMint
            | ExtensionType::ConfidentialTransferFeeConfig => {
                let detail = "ConfidentialTransfer extensions cannot be modeled in raw units";
                extensions.push(MintExtensionEntry {
                    extension_name: ext_name,
                    support: TokenExtensionSupport::Unsafe,
                    detail,
                });
                apply_issue(
                    &mut overall_support,
                    &mut rejection_reason,
                    &mut rejection_detail,
                    TokenExtensionSupport::Unsafe,
                    Some(RejectReason::MintUnsafe),
                    detail,
                );
            }
            ExtensionType::Uninitialized
            | ExtensionType::MintCloseAuthority
            | ExtensionType::MetadataPointer
            | ExtensionType::TokenMetadata
            | ExtensionType::GroupPointer
            | ExtensionType::TokenGroup
            | ExtensionType::GroupMemberPointer
            | ExtensionType::TokenGroupMember
            | ExtensionType::InterestBearingConfig
            | ExtensionType::ScaledUiAmount
            | ExtensionType::ImmutableOwner
            | ExtensionType::CpiGuard => {
                extensions.push(MintExtensionEntry {
                    extension_name: ext_name,
                    support: TokenExtensionSupport::Supported,
                    detail: "passive/supported Token-2022 extension",
                });
            }
            _ => {
                extensions.push(MintExtensionEntry {
                    extension_name: ext_name,
                    support: TokenExtensionSupport::Unknown,
                    detail: "unrecognized Token-2022 TLV extension",
                });
                if policy.reject_unknown_extensions {
                    apply_issue(
                        &mut overall_support,
                        &mut rejection_reason,
                        &mut rejection_detail,
                        TokenExtensionSupport::Unknown,
                        Some(RejectReason::UnknownTokenExtension),
                        "unrecognized Token-2022 TLV extension",
                    );
                }
            }
        }
    }

    Ok(ClassifiedMintSafety {
        meta,
        is_token2022: true,
        epoch_transfer_fee_bps,
        overall_support,
        extensions,
        transfer_hook_authority,
        transfer_hook_program_id,
        permanent_delegate,
        rejection_reason,
        rejection_detail,
    })
}

/// Derive the canonical `spl-transfer-hook-interface` `ExtraAccountMetaList`
/// PDA for `(mint, hook_program_id)`.
pub fn transfer_hook_extra_account_meta_list_pda(
    mint: &Pubkey,
    hook_program_id: &Pubkey,
) -> Pubkey {
    Pubkey::find_program_address(
        &[b"extra-account-metas".as_slice(), mint.as_ref()],
        hook_program_id,
    )
    .0
}

/// Validate an on-chain `ExtraAccountMetaList` account before admitting an
/// allowlisted active `TransferHook` mint past Stage-0.
pub fn validate_transfer_hook_extra_account_metas(
    mint: &Pubkey,
    hook_program_id: &Pubkey,
    account_key: &Pubkey,
    account_owner: &Pubkey,
    account_data: &[u8],
    max_extra_accounts: usize,
) -> Result<usize, RejectReason> {
    const EXECUTE_DISC: [u8; 8] = [105, 37, 101, 197, 75, 251, 102, 26];
    const META_LEN: usize = 35;

    let expected_pda = transfer_hook_extra_account_meta_list_pda(mint, hook_program_id);
    if *account_key != expected_pda || *account_owner != *hook_program_id {
        return Err(RejectReason::MintUnsafe);
    }

    let mut offset = 0usize;
    while let Some(header_end) = offset.checked_add(12) {
        if header_end > account_data.len() {
            return Err(RejectReason::MintUnsafe);
        }
        let disc: [u8; 8] = account_data[offset..offset + 8]
            .try_into()
            .map_err(|_| RejectReason::MintUnsafe)?;
        let len = u32::from_le_bytes(
            account_data[offset + 8..offset + 12]
                .try_into()
                .map_err(|_| RejectReason::MintUnsafe)?,
        ) as usize;
        let value_end = header_end
            .checked_add(len)
            .ok_or(RejectReason::MintUnsafe)?;
        if value_end > account_data.len() {
            return Err(RejectReason::MintUnsafe);
        }
        if disc == EXECUTE_DISC {
            let value = &account_data[header_end..value_end];
            if !value.len().is_multiple_of(META_LEN) {
                return Err(RejectReason::MintUnsafe);
            }
            let count = value.len() / META_LEN;
            if count > max_extra_accounts {
                return Err(RejectReason::TooManyStaticAccounts);
            }
            for chunk in value.as_chunks::<META_LEN>().0 {
                if chunk[33] > 1 || chunk[34] > 1 {
                    return Err(RejectReason::MintUnsafe);
                }
            }
            return Ok(count);
        }
        if disc == [0u8; 8] && len == 0 {
            return Err(RejectReason::MintUnsafe);
        }
        offset = value_end;
    }
    Err(RejectReason::MintUnsafe)
}

/// Parse raw mint account bytes into [`MintMeta`] without panicking.
///
/// Handles classic SPL Token and Token-2022 (TLV). Unknown extensions
/// never panic: they are rejected when `reject_unknown_extensions` is
/// set, otherwise ignored (the mint's known-dangerous extensions are
/// still extracted either way). Confidential-transfer extensions are
/// always unsafe here because raw-unit accounting cannot model them.
pub fn parse_mint_meta(
    pubkey: Pubkey,
    owner_program: &Pubkey,
    data: &[u8],
    epoch: u64,
    reject_unknown_extensions: bool,
) -> Result<MintMeta, RejectReason> {
    if *owner_program == spl_token::ID {
        let mint =
            spl_token::state::Mint::unpack(data).map_err(|_| RejectReason::MintUninitialized)?;
        return Ok(MintMeta {
            pubkey,
            decimals: mint.decimals,
            token_program: *owner_program,
            is_initialized: mint.is_initialized,
            transfer_fee: None,
            has_active_transfer_hook: false,
            has_permanent_delegate: false,
            is_non_transferable: false,
            default_account_frozen: false,
            is_paused: false,
            has_freeze_authority: mint.freeze_authority.is_some(),
        });
    }
    if *owner_program != spl_token_2022::ID {
        return Err(RejectReason::MintUninitialized);
    }
    let mint = StateWithExtensions::<Mint2022>::unpack(data)
        .map_err(|_| RejectReason::MintUninitialized)?;
    let extension_types = mint
        .get_extension_types()
        .map_err(|_| RejectReason::MintUninitialized)?;

    let mut meta = MintMeta {
        pubkey,
        decimals: mint.base.decimals,
        token_program: *owner_program,
        is_initialized: mint.base.is_initialized,
        transfer_fee: None,
        has_active_transfer_hook: false,
        has_permanent_delegate: false,
        is_non_transferable: false,
        default_account_frozen: false,
        is_paused: false,
        has_freeze_authority: mint.base.freeze_authority.is_some(),
    };

    for extension in extension_types.iter().copied() {
        match extension {
            ExtensionType::TransferFeeConfig => {
                let config = mint
                    .get_extension::<TransferFeeConfig>()
                    .map_err(|_| RejectReason::MintUninitialized)?;
                let fee = config.get_epoch_fee(epoch);
                meta.transfer_fee = Some(TransferFeeInfo {
                    current_bps: u16::from(fee.transfer_fee_basis_points),
                    maximum_fee: u64::from(fee.maximum_fee),
                });
            }
            ExtensionType::TransferHook => {
                let hook = mint
                    .get_extension::<TransferHook>()
                    .map_err(|_| RejectReason::MintUninitialized)?;
                let authority: Option<Pubkey> = hook.authority.into();
                let program_id: Option<Pubkey> = hook.program_id.into();
                // Active if a program is set, or an authority can still set one.
                meta.has_active_transfer_hook = program_id.is_some() || authority.is_some();
            }
            ExtensionType::PermanentDelegate => {
                let delegate_ext = mint
                    .get_extension::<PermanentDelegate>()
                    .map_err(|_| RejectReason::MintUninitialized)?;
                let delegate: Option<Pubkey> = delegate_ext.delegate.into();
                meta.has_permanent_delegate = delegate.is_some();
            }
            ExtensionType::NonTransferable => {
                meta.is_non_transferable = true;
            }
            ExtensionType::DefaultAccountState => {
                let default_state = mint
                    .get_extension::<DefaultAccountState>()
                    .map_err(|_| RejectReason::MintUninitialized)?;
                meta.default_account_frozen = default_state.state == AccountState::Frozen as u8;
            }
            ExtensionType::Pausable => {
                let config = mint
                    .get_extension::<PausableConfig>()
                    .map_err(|_| RejectReason::MintUninitialized)?;
                meta.is_paused = config.paused.0 != 0;
            }
            // Known, modelled/safe for raw amounts (aligned across DEX
            // adapters and arb-kamino-klend).
            ExtensionType::Uninitialized
            | ExtensionType::MintCloseAuthority
            | ExtensionType::MetadataPointer
            | ExtensionType::TokenMetadata
            | ExtensionType::GroupPointer
            | ExtensionType::TokenGroup
            | ExtensionType::GroupMemberPointer
            | ExtensionType::TokenGroupMember
            | ExtensionType::InterestBearingConfig
            | ExtensionType::ScaledUiAmount
            | ExtensionType::CpiGuard => {}
            // Confidential transfers cannot be modelled in raw units.
            ExtensionType::ConfidentialTransferMint
            | ExtensionType::ConfidentialTransferFeeConfig => {
                return Err(RejectReason::MintUnsafe);
            }
            _ => {
                if reject_unknown_extensions {
                    return Err(RejectReason::UnknownTokenExtension);
                }
            }
        }
    }
    Ok(meta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{USDC_MINT, USDT_MINT, WSOL_MINT};
    use crate::types::CurveKind as CK;
    use spl_token_2022::extension::BaseStateWithExtensionsMut;

    fn mint_meta(pubkey: Pubkey) -> MintMeta {
        MintMeta {
            pubkey,
            decimals: 6,
            token_program: spl_token::ID,
            is_initialized: true,
            transfer_fee: None,
            has_active_transfer_hook: false,
            has_permanent_delegate: false,
            is_non_transferable: false,
            default_account_frozen: false,
            is_paused: false,
            has_freeze_authority: false,
        }
    }

    fn pool_meta() -> (PoolMeta, Pubkey) {
        let reserve = Pubkey::new_unique();
        (
            PoolMeta {
                pubkey: Pubkey::new_unique(),
                mint_x: USDC_MINT,
                mint_y: USDT_MINT,
                lifecycle: PoolLifecycle::Active,
                curve: CK::StableSwap,
                venue: None,
                fee_ppm: 100,
                tick_spacing: None,
                bin_step: None,
            },
            reserve,
        )
    }

    fn cfg_with_reserve(reserve: Pubkey) -> FilterConfig {
        FilterConfig {
            kamino_reserves: vec![crate::config::KaminoReserveAllowlistEntry {
                mint: USDC_MINT,
                reserve,
            }],
            ..FilterConfig::default()
        }
    }

    fn kamino(reserve: Pubkey) -> KaminoReserveMeta {
        KaminoReserveMeta {
            reserve,
            mint: USDC_MINT,
            is_active: true,
            flash_enabled: true,
            flash_fee_ppm: 10,
            available_amount: 1_000_000_000,
        }
    }

    #[test]
    fn active_stable_pool_passes_and_carries_transfer_fees() {
        let (pool, reserve) = pool_meta();
        let mut a = mint_meta(USDC_MINT);
        a.transfer_fee = Some(TransferFeeInfo {
            current_bps: 25,
            maximum_fee: 5_000,
        });
        let b = mint_meta(USDT_MINT);
        let profile = evaluate_static(&pool, &a, &b, &kamino(reserve), &cfg_with_reserve(reserve))
            .expect("valid stable pool");
        assert_eq!(profile.transfer_fee_x_bps, 25);
        assert_eq!(profile.transfer_fee_x_max, 5_000);
        assert_eq!(profile.transfer_fee_y_bps, 0);
        assert_eq!(profile.transfer_fee_y_max, u64::MAX);
        assert_eq!(profile.curve, CK::StableSwap);
    }

    #[test]
    fn paused_or_migrating_pool_rejected() {
        let (mut pool, reserve) = pool_meta();
        let cfg = cfg_with_reserve(reserve);
        for lifecycle in [
            PoolLifecycle::Paused,
            PoolLifecycle::Migrating,
            PoolLifecycle::Uninitialized,
            PoolLifecycle::Disabled,
        ] {
            pool.lifecycle = lifecycle;
            assert_eq!(
                evaluate_static(
                    &pool,
                    &mint_meta(USDC_MINT),
                    &mint_meta(USDT_MINT),
                    &kamino(reserve),
                    &cfg
                ),
                Err(RejectReason::PoolNotActive),
                "{lifecycle:?}"
            );
        }
    }

    #[test]
    fn kamino_allowlist_and_lifecycle_enforced() {
        let (pool, reserve) = pool_meta();
        let a = mint_meta(USDC_MINT);
        let b = mint_meta(USDT_MINT);
        // Empty allowlist fails closed.
        assert_eq!(
            evaluate_static(&pool, &a, &b, &kamino(reserve), &FilterConfig::default()),
            Err(RejectReason::NoKaminoReserve)
        );
        // Wrong reserve address.
        let mut k = kamino(Pubkey::new_unique());
        assert_eq!(
            evaluate_static(&pool, &a, &b, &k, &cfg_with_reserve(reserve)),
            Err(RejectReason::NoKaminoReserve)
        );
        // Paused/disabled reserve.
        k = kamino(reserve);
        k.flash_enabled = false;
        assert_eq!(
            evaluate_static(&pool, &a, &b, &k, &cfg_with_reserve(reserve)),
            Err(RejectReason::KaminoReserveInactive)
        );
        k = kamino(reserve);
        k.is_active = false;
        assert_eq!(
            evaluate_static(&pool, &a, &b, &k, &cfg_with_reserve(reserve)),
            Err(RejectReason::KaminoReserveInactive)
        );
        // Zero liquidity.
        k = kamino(reserve);
        k.available_amount = 0;
        assert_eq!(
            evaluate_static(&pool, &a, &b, &k, &cfg_with_reserve(reserve)),
            Err(RejectReason::KaminoLiquidityCap)
        );
        let _ = WSOL_MINT;
    }

    #[test]
    fn unsafe_mints_rejected() {
        let (pool, reserve) = pool_meta();
        let cfg = cfg_with_reserve(reserve);
        let good = mint_meta(USDT_MINT);
        let mut bad = mint_meta(USDC_MINT);
        bad.has_active_transfer_hook = true;
        assert_eq!(
            evaluate_static(&pool, &bad, &good, &kamino(reserve), &cfg),
            Err(RejectReason::MintUnsafe)
        );
        bad.has_active_transfer_hook = false;
        bad.has_permanent_delegate = true;
        assert_eq!(
            evaluate_static(&pool, &bad, &good, &kamino(reserve), &cfg),
            Err(RejectReason::MintUnsafe)
        );
        bad.has_permanent_delegate = false;
        bad.is_non_transferable = true;
        assert_eq!(
            evaluate_static(&pool, &bad, &good, &kamino(reserve), &cfg),
            Err(RejectReason::MintUnsafe)
        );
        bad.is_non_transferable = false;
        bad.default_account_frozen = true;
        assert_eq!(
            evaluate_static(&pool, &bad, &good, &kamino(reserve), &cfg),
            Err(RejectReason::MintUnsafe)
        );
        bad.default_account_frozen = false;
        bad.has_freeze_authority = true;
        assert_eq!(
            evaluate_static(&pool, &bad, &good, &kamino(reserve), &cfg),
            Err(RejectReason::FreezeAuthorityActive)
        );
        // Allowlist opt-out for freeze authority (explicit config only).
        let cfg2 = FilterConfig {
            reject_freeze_authority: false,
            ..cfg_with_reserve(reserve)
        };
        assert!(evaluate_static(&pool, &bad, &good, &kamino(reserve), &cfg2).is_ok());
        // Transfer-hook allowlist opt-in.
        bad.has_freeze_authority = false;
        bad.has_active_transfer_hook = true;
        let cfg3 = FilterConfig {
            transfer_hook_allowlist: vec![USDC_MINT],
            ..cfg_with_reserve(reserve)
        };
        assert!(evaluate_static(&pool, &bad, &good, &kamino(reserve), &cfg3).is_ok());
    }

    #[test]
    fn curve_shape_validated() {
        let (mut pool, reserve) = pool_meta();
        let cfg = cfg_with_reserve(reserve);
        let a = mint_meta(USDC_MINT);
        let b = mint_meta(USDT_MINT);
        pool.curve = CK::Clmm;
        assert_eq!(
            evaluate_static(&pool, &a, &b, &kamino(reserve), &cfg),
            Err(RejectReason::CurveMismatch)
        );
        pool.tick_spacing = Some(64);
        assert!(evaluate_static(&pool, &a, &b, &kamino(reserve), &cfg).is_ok());
        pool.curve = CK::Dlmm;
        pool.tick_spacing = None;
        assert_eq!(
            evaluate_static(&pool, &a, &b, &kamino(reserve), &cfg),
            Err(RejectReason::CurveMismatch)
        );
        pool.bin_step = Some(25);
        assert!(evaluate_static(&pool, &a, &b, &kamino(reserve), &cfg).is_ok());
        pool.fee_ppm = PPM_ONE + 1;
        assert_eq!(
            evaluate_static(&pool, &a, &b, &kamino(reserve), &cfg),
            Err(RejectReason::CurveMismatch)
        );
    }

    #[test]
    fn all_repo_venue_curves_validate() {
        use crate::majors::Venue;
        let (mut pool, reserve) = pool_meta();
        let cfg = cfg_with_reserve(reserve);
        let a = mint_meta(USDC_MINT);
        let b = mint_meta(USDT_MINT);
        for (curve, venue) in [
            (CK::AmmV4, Venue::RaydiumAmmV4),
            (CK::DammV1, Venue::MeteoraDammV1),
            (CK::DammV2, Venue::MeteoraDammV2),
        ] {
            pool.curve = curve;
            pool.venue = Some(venue);
            pool.tick_spacing = None;
            pool.bin_step = None;
            assert!(
                evaluate_static(&pool, &a, &b, &kamino(reserve), &cfg).is_ok(),
                "{venue:?} should validate"
            );
            // Venue/curve disagreement is a typed mismatch.
            pool.venue = Some(Venue::OrcaWhirlpool);
            assert_eq!(
                evaluate_static(&pool, &a, &b, &kamino(reserve), &cfg),
                Err(RejectReason::CurveMismatch)
            );
            pool.venue = Some(venue);
        }
        // DLMM Pro is tick-based: tick spacing required, like CLMM.
        pool.curve = CK::DlmmPro;
        pool.venue = Some(Venue::MeteoraDlmmPro);
        assert_eq!(
            evaluate_static(&pool, &a, &b, &kamino(reserve), &cfg),
            Err(RejectReason::CurveMismatch)
        );
        pool.tick_spacing = Some(10);
        assert!(evaluate_static(&pool, &a, &b, &kamino(reserve), &cfg).is_ok());
        // Profile carries the venue through.
        let profile = evaluate_static(&pool, &a, &b, &kamino(reserve), &cfg).expect("profile");
        assert_eq!(profile.venue, Some(Venue::MeteoraDlmmPro));
    }

    #[test]
    fn non_allowlisted_mint_rejected() {
        let (pool, reserve) = pool_meta();
        let stranger = Pubkey::new_unique();
        let mut p = pool;
        p.mint_y = stranger;
        assert_eq!(
            evaluate_static(
                &p,
                &mint_meta(USDC_MINT),
                &mint_meta(stranger),
                &kamino(reserve),
                &cfg_with_reserve(reserve)
            ),
            Err(RejectReason::MintNotAllowlisted)
        );
    }

    fn build_t22_mint(
        extensions: &[ExtensionType],
        configure: impl Fn(&mut spl_token_2022::extension::StateWithExtensionsMut<Mint2022>),
    ) -> Vec<u8> {
        use spl_token_2022::extension::{BaseStateWithExtensionsMut, StateWithExtensionsMut};
        let len =
            ExtensionType::try_calculate_account_len::<Mint2022>(extensions).expect("mint len");
        let mut data = vec![0u8; len];
        {
            let mut state = StateWithExtensionsMut::<Mint2022>::unpack_uninitialized(&mut data)
                .expect("unpack");
            state.base.is_initialized = true;
            state.base.decimals = 6;
            state.pack_base();
            state.init_account_type().expect("account type");
            configure(&mut state);
        }
        data
    }

    #[test]
    fn phase5_transfer_hook_with_valid_and_invalid_extra_metas() {
        let mint = Pubkey::new_unique();
        let hook_program = Pubkey::new_unique();
        let authority = Pubkey::new_unique();
        let active_mint_data = build_t22_mint(&[ExtensionType::TransferHook], |state| {
            let ext = state.init_extension::<TransferHook>(true).expect("hook");
            ext.authority = Some(authority).try_into().expect("auth");
            ext.program_id = Some(hook_program).try_into().expect("prog");
        });

        // Unallowlisted active hook rejects as Unsupported / MintUnsafe even on DLMM.
        let dlmm_no_allow = DexToken2022SupportPolicy::for_dex("Meteora-DLMM", &[]);
        let res = classify_mint_with_policy(
            mint,
            &spl_token_2022::ID,
            &active_mint_data,
            0,
            &dlmm_no_allow,
        )
        .expect("classified");
        assert!(!res.is_supported());
        assert!(!res.requires_transfer_hook_extra_accounts());
        assert_eq!(res.overall_support, TokenExtensionSupport::Unsupported);
        assert_eq!(res.rejection_reason, Some(RejectReason::MintUnsafe));

        // Raydium CLMM does not support active hooks even if mint were in allowlist.
        let raydium_policy = DexToken2022SupportPolicy::for_dex("Raydium-CLMM", &[mint]);
        let res_ray = classify_mint_with_policy(
            mint,
            &spl_token_2022::ID,
            &active_mint_data,
            0,
            &raydium_policy,
        )
        .expect("classified");
        assert_eq!(res_ray.overall_support, TokenExtensionSupport::Unsupported);
        assert_eq!(res_ray.rejection_reason, Some(RejectReason::MintUnsafe));

        // DLMM with allowlist requires ExtraAccountMetaList PDA verification.
        let dlmm_allow = DexToken2022SupportPolicy::for_dex("Meteora-DLMM", &[mint]);
        let res_allow =
            classify_mint_with_policy(mint, &spl_token_2022::ID, &active_mint_data, 0, &dlmm_allow)
                .expect("classified");
        assert!(res_allow.requires_transfer_hook_extra_accounts());
        assert_eq!(
            res_allow.overall_support,
            TokenExtensionSupport::SupportedWithExtraAccounts
        );

        // Valid ExtraAccountMetaList PDA owned by hook_program passes.
        let expected_pda = transfer_hook_extra_account_meta_list_pda(&mint, &hook_program);
        let mut valid_tlv = vec![105, 37, 101, 197, 75, 251, 102, 26]; // Execute disc
        valid_tlv.extend_from_slice(&35u32.to_le_bytes());
        valid_tlv.extend_from_slice(&[0u8; 35]); // one readonly non-signer extra meta
        assert_eq!(
            validate_transfer_hook_extra_account_metas(
                &mint,
                &hook_program,
                &expected_pda,
                &hook_program,
                &valid_tlv,
                16,
            ),
            Ok(1)
        );

        // Invalid PDA key, wrong owner, truncated data, or too many accounts reject fail-closed.
        assert_eq!(
            validate_transfer_hook_extra_account_metas(
                &mint,
                &hook_program,
                &Pubkey::new_unique(),
                &hook_program,
                &valid_tlv,
                16,
            ),
            Err(RejectReason::MintUnsafe)
        );
        assert_eq!(
            validate_transfer_hook_extra_account_metas(
                &mint,
                &hook_program,
                &expected_pda,
                &Pubkey::new_unique(),
                &valid_tlv,
                16,
            ),
            Err(RejectReason::MintUnsafe)
        );
        assert_eq!(
            validate_transfer_hook_extra_account_metas(
                &mint,
                &hook_program,
                &expected_pda,
                &hook_program,
                &[0u8; 8],
                16,
            ),
            Err(RejectReason::MintUnsafe)
        );
        assert_eq!(
            validate_transfer_hook_extra_account_metas(
                &mint,
                &hook_program,
                &expected_pda,
                &hook_program,
                &valid_tlv,
                0,
            ),
            Err(RejectReason::TooManyStaticAccounts)
        );
    }

    #[test]
    fn phase5_authority_only_transfer_hook_is_unsafe() {
        let mint = Pubkey::new_unique();
        let authority = Pubkey::new_unique();
        // Mirrors PUMP: program_id == None, authority != None.
        let data = build_t22_mint(&[ExtensionType::TransferHook], |state| {
            let ext = state.init_extension::<TransferHook>(true).expect("hook");
            ext.authority = Some(authority).try_into().expect("auth");
            ext.program_id = None::<Pubkey>.try_into().expect("prog");
        });
        let policy = DexToken2022SupportPolicy::for_dex("Meteora-DLMM", &[mint]);
        let res = classify_mint_with_policy(mint, &spl_token_2022::ID, &data, 0, &policy)
            .expect("classified");
        assert!(!res.is_supported());
        assert!(!res.requires_transfer_hook_extra_accounts());
        assert_eq!(res.overall_support, TokenExtensionSupport::Unsafe);
        assert_eq!(res.rejection_reason, Some(RejectReason::MintUnsafe));
    }

    #[test]
    fn phase5_permanent_delegate_and_confidential_and_unknown_extensions() {
        let mint = Pubkey::new_unique();
        let pd_data = build_t22_mint(&[ExtensionType::PermanentDelegate], |state| {
            let pd = state.init_extension::<PermanentDelegate>(true).expect("pd");
            pd.delegate = Some(Pubkey::new_unique()).try_into().expect("delegate");
        });
        let unsupported_pd = DexToken2022SupportPolicy::for_dex("Meteora-DLMM", &[]);
        let res =
            classify_mint_with_policy(mint, &spl_token_2022::ID, &pd_data, 0, &unsupported_pd)
                .expect("classified");
        assert_eq!(res.overall_support, TokenExtensionSupport::Unsafe);
        assert_eq!(res.rejection_reason, Some(RejectReason::MintUnsafe));

        let supported_pd = DexToken2022SupportPolicy {
            allows_permanent_delegate: true,
            ..Default::default()
        };
        let res_ok =
            classify_mint_with_policy(mint, &spl_token_2022::ID, &pd_data, 0, &supported_pd)
                .expect("classified");
        assert!(res_ok.is_supported());

        // ConfidentialTransferMint always rejected as Unsafe.
        let conf_data = build_t22_mint(
            &[spl_token_2022::extension::ExtensionType::ConfidentialTransferMint],
            |state| {
                let _ = state
                    .init_extension::<spl_token_2022::extension::confidential_transfer::ConfidentialTransferMint>(true)
                    .expect("conf");
            },
        );
        let conf_res = classify_mint_with_policy(
            mint,
            &spl_token_2022::ID,
            &conf_data,
            0,
            &DexToken2022SupportPolicy::default(),
        )
        .expect("classified");
        assert_eq!(conf_res.overall_support, TokenExtensionSupport::Unsafe);
        assert_eq!(conf_res.rejection_reason, Some(RejectReason::MintUnsafe));

        // Unknown mint TLV extension triggers UnknownTokenExtension when reject_unknown_extensions=true.
        let mut memo_data = build_t22_mint(&[], |_| {});
        memo_data.resize(166, 0);
        memo_data[165] = 1; // AccountType::Mint
        memo_data.extend_from_slice(&250u16.to_le_bytes()); // synthetic unknown extension discriminant
        memo_data.extend_from_slice(&4u16.to_le_bytes());
        memo_data.extend_from_slice(&[1, 2, 3, 4]);
        let unknown_res = classify_mint_with_policy(
            mint,
            &spl_token_2022::ID,
            &memo_data,
            0,
            &DexToken2022SupportPolicy::default(),
        )
        .expect("classified");
        assert_eq!(unknown_res.overall_support, TokenExtensionSupport::Unknown);
        assert_eq!(
            unknown_res.rejection_reason,
            Some(RejectReason::UnknownTokenExtension)
        );
    }

    #[test]
    fn phase5_spl_vs_token2022_and_classic_only_dex() {
        let mint = Pubkey::new_unique();
        let spl_data = {
            let mut d = vec![0u8; 82];
            d[45] = 1;
            d[44] = 9;
            d
        };
        let classic_policy = DexToken2022SupportPolicy::for_dex("Raydium-AMMv4", &[]);
        let spl_res =
            classify_mint_with_policy(mint, &spl_token::ID, &spl_data, 0, &classic_policy)
                .expect("spl ok");
        assert!(spl_res.is_supported());
        assert!(!spl_res.is_token2022);

        let t22_res =
            classify_mint_with_policy(mint, &spl_token_2022::ID, &spl_data, 0, &classic_policy)
                .expect("t22 classified");
        assert!(!t22_res.is_supported());
        assert_eq!(t22_res.overall_support, TokenExtensionSupport::Unsupported);
        assert_eq!(t22_res.rejection_reason, Some(RejectReason::MintUnsafe));

        assert_eq!(
            classify_mint_with_policy(mint, &Pubkey::new_unique(), &spl_data, 0, &classic_policy),
            Err(RejectReason::MintUninitialized)
        );
    }
}
