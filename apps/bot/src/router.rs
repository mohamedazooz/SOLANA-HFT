//! Production DEX registry construction shared by the bot and its
//! owner-dispatch integration tests.

use arb_config::Cluster;
use arb_damm_v2::DammV2Adapter;
use arb_errors::ArbResult;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_protocol_interface::MultiDexRouter;
use arb_raydium::{RaydiumClmmAdapter, RaydiumCpmmAdapter};
use solana_pubkey::Pubkey;
use std::sync::Arc;

/// Build the production DEX registry once, so route registration is shared
/// by the bot and its owner-dispatch integration tests.
pub(crate) fn build_dex_router(
    max_slot_skew: u64,
    quote_bin_arrays_take: u8,
    max_bin_arrays_per_swap: usize,
    cluster: Cluster,
    damm_program_id: Pubkey,
) -> ArbResult<MultiDexRouter> {
    if cluster == Cluster::Devnet {
        return MultiDexRouter::new(vec![
            Arc::new(MeteoraDlmmAdapter::new(
                MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID,
                quote_bin_arrays_take,
                max_bin_arrays_per_swap,
                max_slot_skew,
            )?),
            Arc::new(RaydiumClmmAdapter::devnet(max_slot_skew)?),
            Arc::new(RaydiumCpmmAdapter::devnet(max_slot_skew)?),
        ]);
    }
    MultiDexRouter::new(vec![
        Arc::new(MeteoraDlmmAdapter::new(
            MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID,
            quote_bin_arrays_take,
            max_bin_arrays_per_swap,
            max_slot_skew,
        )?),
        Arc::new(DammV2Adapter::new(damm_program_id, max_slot_skew, 25)?),
        Arc::new(RaydiumCpmmAdapter::mainnet(max_slot_skew)?),
        Arc::new(RaydiumClmmAdapter::mainnet(max_slot_skew)?),
    ])
}

#[cfg(test)]
mod dex_registry_tests {
    use super::{
        build_dex_router, Cluster, MeteoraDlmmAdapter, RaydiumClmmAdapter, RaydiumCpmmAdapter,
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
        let router = build_dex_router(
            0,
            3,
            4,
            Cluster::MainnetBeta,
            arb_config::pins::damm_program_id(),
        )
        .expect("production DEX registry");
        assert_eq!(router.adapters().len(), 4);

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
        let router = build_dex_router(
            0,
            3,
            4,
            Cluster::Devnet,
            arb_config::pins::damm_program_id(),
        )
        .expect("devnet DEX registry");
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
}
