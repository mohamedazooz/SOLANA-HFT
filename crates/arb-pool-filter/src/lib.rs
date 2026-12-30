//! Two-stage pool/route filter for Kamino flash-loan Solana
//! Transaction v1 arbitrage.
//!
//! Pipeline: WebSocket (`accountSubscribe` + `slotSubscribe`) updates
//! land in a pre-allocated [`ws_adapter::MarketSnapshot`]; a background
//! static gate ([`static_gate::evaluate_static`]) classifies pools and
//! Token-2022 mint safety into [`types::StaticPoolProfile`]s; the
//! zero-allocation hot gate ([`hot_gate::evaluate_hot_route`]) then
//! fast-fails stale/skewed/thin/shallow/oversized routes before the
//! caller's optimal-sizing `quote_fn` is ever invoked.
//!
//! Supported curves: Raydium CPMM / PumpSwap constant-product, Orca /
//! Raydium CLMM ticks, classic Meteora DLMM (`lb_clmm`) bins, StableSwap
//! (incl. tight `USDT/USDC`), Raydium AMM v4, Meteora DAMM v1/v2, and
//! DLMM Pro ticks. Major pairs/venues/seeds are catalogued in
//! [`majors`] (26 mints, 38 pairs, 10 venues, verified seed pools).
//!
//! Boundaries (AGENTS.md): this crate owns filtering only — no RPC/WS
//! client (the bridge consumes decoded updates), no DEX math (spot
//! prices and the final quote are injected), no instruction building,
//! no signing/submission. Fees are integer ppm/bps; Kamino fee ppm must
//! be derived from the live reserve (`types::kamino_flash_fee_ppm_from_sf60`),
//! never hardcoded.

#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]

pub mod bridge;
pub mod cache;
pub mod config;
pub mod hot_gate;
pub mod majors;
pub mod metrics;
pub mod static_gate;
pub mod types;
pub mod ws_adapter;

pub use bridge::LiveBridge;
pub use cache::{backoff_with_jitter, plan_batches, CachedAccount, SnapshotCache, TokenBucket};
pub use config::{ConfigError, FilterConfig, KaminoReserveAllowlistEntry};
pub use hot_gate::{estimate_tx_v1_bytes, evaluate_hot_route, evaluate_hot_route_metered};
pub use majors::{
    is_major_mint, is_major_pair, major_mint_entry, major_mint_pubkeys, major_pair, pairs_for_mint,
    seed_pools_for_pair, MajorMint, MajorPair, SeedPool, Venue, MAJOR_MINTS, MAJOR_PAIRS,
    SEED_POOLS,
};
pub use metrics::FilterMetrics;
pub use static_gate::{
    classify_mint_with_policy, evaluate_static, evaluate_static_metered, parse_mint_meta,
    transfer_hook_extra_account_meta_list_pda, validate_transfer_hook_extra_account_metas,
    ClassifiedMintSafety, DexToken2022SupportPolicy, MintExtensionEntry, TokenExtensionSupport,
};
pub use types::{
    flash_fee_raw, kamino_flash_fee_ppm_from_sf60, transfer_fee_raw, CandidateRoute, CurveKind,
    KaminoReserveMeta, LegView, MintMeta, PoolLifecycle, PoolMeta, RejectReason, RouteView,
    StaticPoolProfile, TransferFeeInfo,
};
pub use ws_adapter::{MarketSnapshot, SlotState};

#[cfg(test)]
mod parser_tests {
    use super::*;
    use solana_pubkey::Pubkey;
    use spl_token_2022::extension::{
        transfer_fee::{TransferFee, TransferFeeConfig},
        BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut,
    };
    use spl_token_2022::state::Mint;

    fn mint_bytes(
        extensions: &[ExtensionType],
        configure: impl Fn(&mut StateWithExtensionsMut<Mint>),
    ) -> Vec<u8> {
        let len = ExtensionType::try_calculate_account_len::<Mint>(extensions).expect("mint len");
        let mut data = vec![0u8; len];
        {
            let mut state =
                StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut data).expect("mint");
            state.base.is_initialized = true;
            state.base.decimals = 6;
            state.pack_base();
            state.init_account_type().expect("account type");
            configure(&mut state);
        }
        data
    }

    #[test]
    fn parses_transfer_fee_config_epoch_values() {
        let key = Pubkey::new_unique();
        let data = mint_bytes(&[ExtensionType::TransferFeeConfig], |state| {
            let cfg = state
                .init_extension::<TransferFeeConfig>(true)
                .expect("fee cfg");
            let fee = TransferFee {
                epoch: 0.into(),
                maximum_fee: 50_000.into(),
                transfer_fee_basis_points: 100.into(),
            };
            cfg.older_transfer_fee = fee;
            cfg.newer_transfer_fee = TransferFee {
                epoch: 10.into(),
                maximum_fee: 200_000.into(),
                transfer_fee_basis_points: 250.into(),
            };
        });
        let meta = parse_mint_meta(key, &spl_token_2022::ID, &data, 5, true).expect("parse");
        assert!(meta.is_initialized);
        assert_eq!(meta.decimals, 6);
        assert_eq!(
            meta.transfer_fee,
            Some(TransferFeeInfo {
                current_bps: 100,
                maximum_fee: 50_000
            })
        );
        let meta2 = parse_mint_meta(key, &spl_token_2022::ID, &data, 10, true).expect("parse2");
        assert_eq!(meta2.transfer_fee.expect("fee").current_bps, 250);
    }

    #[test]
    fn parses_hook_and_delegate_without_panicking() {
        use spl_token_2022::extension::{
            permanent_delegate::PermanentDelegate, transfer_hook::TransferHook,
        };
        let hook_data = mint_bytes(&[ExtensionType::TransferHook], |state| {
            let hook = state.init_extension::<TransferHook>(true).expect("hook");
            hook.program_id = Some(Pubkey::new_unique()).try_into().expect("opt");
        });
        let meta = parse_mint_meta(
            Pubkey::new_unique(),
            &spl_token_2022::ID,
            &hook_data,
            0,
            true,
        )
        .expect("parse hook");
        assert!(meta.has_active_transfer_hook);

        let delegate_data = mint_bytes(&[ExtensionType::PermanentDelegate], |state| {
            let ext = state
                .init_extension::<PermanentDelegate>(true)
                .expect("delegate");
            ext.delegate = Some(Pubkey::new_unique()).try_into().expect("opt");
        });
        let meta = parse_mint_meta(
            Pubkey::new_unique(),
            &spl_token_2022::ID,
            &delegate_data,
            0,
            true,
        )
        .expect("parse delegate");
        assert!(meta.has_permanent_delegate);
    }

    #[test]
    fn garbage_and_wrong_owner_rejected_not_panicked() {
        assert_eq!(
            parse_mint_meta(
                Pubkey::new_unique(),
                &spl_token_2022::ID,
                &[1, 2, 3],
                0,
                true
            ),
            Err(RejectReason::MintUninitialized)
        );
        assert_eq!(
            parse_mint_meta(
                Pubkey::new_unique(),
                &Pubkey::new_unique(),
                &[0u8; 82],
                0,
                true
            ),
            Err(RejectReason::MintUninitialized)
        );
    }

    #[test]
    fn kamino_ppm_conversion_is_conservative_ceil() {
        // 0.001% fee -> 10 ppm exact.
        let sf = (1u128 << 60) / 100_000;
        assert_eq!(
            kamino_flash_fee_ppm_from_sf60(u64::try_from(sf).expect("fits")),
            Some(10)
        );
        // 1 unit sf -> ceil to 1 ppm (never 0 for a nonzero rate).
        assert_eq!(kamino_flash_fee_ppm_from_sf60(1), Some(1));
        assert_eq!(kamino_flash_fee_ppm_from_sf60(0), Some(0));
        assert_eq!(
            kamino_flash_fee_ppm_from_sf60(u64::MAX),
            None,
            "disabled sentinel"
        );
        assert_eq!(kamino_flash_fee_ppm_from_sf60(u64::MAX - 1), None, ">100%");
    }
}
