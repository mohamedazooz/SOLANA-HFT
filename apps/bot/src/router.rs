//! Production DEX registry construction shared by the bot and its
//! owner-dispatch integration tests.

use arb_config::{Cluster, Config};
use arb_damm_v2::DammV2Adapter;
use arb_errors::{ArbResult, ConfigError};
use arb_meteora_damm_v1::DammV1Adapter;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_meteora_dlmm_pro::DlmmProAdapter;
use arb_protocol_interface::MultiDexRouter;
use arb_pump::PumpFunAdapter;
use arb_raydium::{RaydiumClmmAdapter, RaydiumCpmmAdapter};
use arb_raydium_amm_v4::AmmV4Adapter;
use arb_raydium_stable::StableAdapter;
use std::sync::Arc;

/// Build the production DEX registry once from `Config`, wiring all configured
/// program IDs and adapter bounds (D12–D16, M1).
pub(crate) fn build_dex_router_from_config(config: &Config) -> ArbResult<MultiDexRouter> {
    if config.cluster == Cluster::Testnet {
        return Err(ConfigError::InvalidValue {
            field: "SOLANA_CLUSTER=testnet",
            reason: "Testnet DEX deployments are not verified; only read-only RPC/Jito probes are supported".to_string(),
        }
        .into());
    }

    let max_slot_skew = config.risk.max_slot_skew;
    let quote_bin_arrays_take = config.meteora.quote_bin_arrays_take;
    let max_bin_arrays_per_swap = config.risk.max_bin_arrays_per_swap;
    let dlmm_program_id = config.meteora.program_id;
    let damm_program_id = config.damm.program_id;
    let damm_depth_step_bps = config.damm.depth_step_bps;
    let clmm_tick_arrays = config.raydium.clmm_tick_arrays_per_quote;

    let dlmm = Arc::new(MeteoraDlmmAdapter::new(
        dlmm_program_id,
        quote_bin_arrays_take,
        max_bin_arrays_per_swap,
        max_slot_skew,
    )?);

    if config.cluster == Cluster::Devnet {
        let clmm = RaydiumClmmAdapter::devnet(max_slot_skew)?.with_walk_limits(
            config.raydium.clmm_max_walk_steps,
            config.raydium.clmm_extension_nav_cap,
        )?;
        return MultiDexRouter::new(vec![
            dlmm,
            Arc::new(clmm),
            Arc::new(RaydiumCpmmAdapter::devnet(max_slot_skew)?),
        ]);
    }
    let clmm = RaydiumClmmAdapter::new(
        config.raydium.clmm_program_id,
        clmm_tick_arrays,
        max_slot_skew,
    )?
    .with_walk_limits(
        config.raydium.clmm_max_walk_steps,
        config.raydium.clmm_extension_nav_cap,
    )?;
    MultiDexRouter::new(vec![
        dlmm,
        Arc::new(DammV2Adapter::new(
            damm_program_id,
            max_slot_skew,
            damm_depth_step_bps,
        )?),
        Arc::new(RaydiumCpmmAdapter::new(
            config.raydium.cpmm_program_id,
            max_slot_skew,
        )?),
        Arc::new(clmm),
        Arc::new(PumpFunAdapter::new(max_slot_skew)),
        Arc::new(DammV1Adapter::mainnet(max_slot_skew)),
        Arc::new(DlmmProAdapter::new(
            DlmmProAdapter::DEFAULT_PROGRAM_ID,
            // Tick arrays hold 128 ticks each; floor at 16 so a small
            // classic-DLMM bin-array take cannot truncate Pro walks.
            usize::from(quote_bin_arrays_take).max(16),
            max_slot_skew,
        )),
        Arc::new(AmmV4Adapter::mainnet(max_slot_skew)),
        Arc::new(StableAdapter::mainnet(max_slot_skew)),
    ])
}

#[cfg(test)]
mod dex_registry_tests {
    use super::{
        build_dex_router_from_config, Cluster, Config, MeteoraDlmmAdapter, RaydiumClmmAdapter,
        RaydiumCpmmAdapter,
    };
    use arb_protocol_interface::{DexAdapter, PoolMechanism};
    use arb_types::{
        AccountSnapshot, ClockContext, ProviderId, Slot, UnixTimestampNs, WriteVersion,
    };
    use solana_pubkey::Pubkey;
    use std::collections::HashMap;
    use std::sync::Arc;

    fn pool_snapshot(pool: Pubkey, owner: Pubkey) -> (Pubkey, AccountSnapshot) {
        (
            pool,
            AccountSnapshot {
                pubkey: pool,
                owner,
                data: Arc::from(&[0u8; 16][..]),
                slot: Slot(100),
                write_version: WriteVersion(1),
                provider: ProviderId::new("registry-test"),
                received_at_ns: UnixTimestampNs(1),
            },
        )
    }

    #[test]
    fn production_registry_routes_dlmm_and_raydium_cpmm_by_pool_owner() {
        let mut cfg = Config {
            cluster: Cluster::MainnetBeta,
            ..Config::default()
        };
        cfg.risk.max_slot_skew = 0;
        cfg.meteora.quote_bin_arrays_take = 3;
        cfg.risk.max_bin_arrays_per_swap = 4;
        let router = build_dex_router_from_config(&cfg).expect("production DEX registry");
        assert_eq!(router.adapters().len(), 9); // Orca remains disabled pending written license approval.

        let dlmm_program = MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID;
        let damm_program = arb_config::pins::damm_program_id();
        let cpmm_program = RaydiumCpmmAdapter::DEFAULT_PROGRAM_ID;
        assert!(router
            .adapters()
            .iter()
            .any(|adapter| adapter.program_id() == dlmm_program));
        assert!(
            router
                .adapters()
                .iter()
                .any(|adapter| adapter.program_id() == damm_program),
            "DAMM v2 must be explicitly bound in the production registry"
        );
        assert!(
            router
                .adapters()
                .iter()
                .any(|adapter| adapter.program_id() == arb_meteora_damm_v1::DAMM_V1_PROGRAM_ID),
            "DAMM v1 must be explicitly bound in the production registry"
        );
        assert!(
            router
                .adapters()
                .iter()
                .any(|adapter| adapter.program_id() == arb_meteora_dlmm_pro::DLMM_PRO_PROGRAM_ID),
            "DLMM Pro must be explicitly bound in the production registry"
        );
        assert!(
            router
                .adapters()
                .iter()
                .any(|adapter| adapter.program_id() == arb_raydium_amm_v4::AMM_V4_PROGRAM_ID),
            "Raydium AMM v4 must be explicitly bound in the production registry"
        );
        assert!(
            router
                .adapters()
                .iter()
                .any(|adapter| adapter.program_id() == arb_raydium_stable::STABLE_PROGRAM_ID),
            "Raydium Stable must be explicitly bound in the production registry"
        );
        assert!(router
            .adapters()
            .iter()
            .any(|adapter| adapter.program_id() == cpmm_program));

        let dlmm_pool = Pubkey::new_unique();
        let cpmm_pool = Pubkey::new_unique();
        let view = arb_types::SnapshotView::new(
            ClockContext {
                slot: Slot(100),
                epoch: 0,
                unix_timestamp: 1,
            },
            HashMap::from([
                pool_snapshot(dlmm_pool, dlmm_program),
                pool_snapshot(cpmm_pool, cpmm_program),
            ]),
        );

        assert_eq!(
            router.mechanism(&dlmm_pool, &view),
            PoolMechanism::SingleBinLadder,
            "the DLMM-owned pool must be dispatched to the Meteora adapter"
        );
        assert_eq!(
            router.mechanism(&cpmm_pool, &view),
            PoolMechanism::ConstantProduct,
            "the Raydium CPMM-owned pool must be dispatched to the CPMM adapter"
        );
    }

    #[test]
    fn devnet_registry_binds_devnet_raydium_programs_and_skips_damm() {
        let mut cfg = Config {
            cluster: Cluster::Devnet,
            ..Config::default()
        };
        cfg.risk.max_slot_skew = 0;
        cfg.meteora.quote_bin_arrays_take = 3;
        cfg.risk.max_bin_arrays_per_swap = 4;
        let router = build_dex_router_from_config(&cfg).expect("devnet DEX registry");
        assert_eq!(
            router.adapters().len(),
            3,
            "DAMM v2 has no wired devnet deployment and must be absent"
        );
        assert!(router
            .adapters()
            .iter()
            .any(|adapter| adapter.program_id() == RaydiumClmmAdapter::DEVNET_PROGRAM_ID));
        assert!(router
            .adapters()
            .iter()
            .any(|adapter| adapter.program_id() == RaydiumCpmmAdapter::DEVNET_PROGRAM_ID));
    }

    #[test]
    fn testnet_registry_rejects_unverified_dex_deployments() {
        let cfg = Config {
            cluster: Cluster::Testnet,
            app_mode: arb_config::AppMode::ReadOnly,
            ..Config::default()
        };
        let error = build_dex_router_from_config(&cfg)
            .expect_err("Testnet DEX deployments must remain disabled");
        assert!(error
            .to_string()
            .contains("Testnet DEX deployments are not verified"));
    }
}
