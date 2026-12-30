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
}
