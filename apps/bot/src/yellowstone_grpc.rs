//! Optional Yellowstone gRPC account fan-in (feeds `ShardedAccountFeed::grpc_updates`).

use arb_config::Config;
use arb_ingestion::{AccountUpdate, YellowstoneAccountNotice, YellowstoneGrpcConfig};
use crossbeam_channel::Sender;
use solana_pubkey::Pubkey;
use std::sync::Arc;
use tracing::{info, warn};

#[cfg_attr(not(feature = "geyser"), allow(dead_code))]
pub(crate) const GRPC_PROVIDER: &str = "yellowstone-grpc";

/// When `runtime.grpc_endpoint` is configured, pushes normalized account updates
/// into the bot feed channel. Subscription keys are refreshed by the lifecycle
/// loop via the shared `tracked_keys` set.
pub(crate) fn spawn_grpc_worker(
    config: &Config,
    updates: Sender<AccountUpdate>,
    tracked_keys: Arc<std::sync::RwLock<std::collections::BTreeSet<Pubkey>>>,
) -> Option<std::thread::JoinHandle<()>> {
    let endpoint = config.runtime.grpc_endpoint.clone()?;
    let token = config
        .runtime
        .grpc_token
        .as_ref()
        .map(|secret| secret.expose_secret().to_string());
    let grpc_cfg = YellowstoneGrpcConfig {
        endpoint,
        x_token: token,
        commitment: "confirmed".to_string(),
    };
    if let Err(err) = grpc_cfg.validate() {
        warn!(error = %err, "invalid GRPC_ENDPOINT; Yellowstone leg disabled");
        return None;
    }
    info!(
        endpoint = %grpc_cfg.endpoint,
        geyser_feature = cfg!(feature = "geyser"),
        "optional Yellowstone worker configured; confirmed WebSocket remains the production account source"
    );
    match std::thread::Builder::new()
        .name("yellowstone-grpc-feed".into())
        .spawn(move || run_grpc_loop(grpc_cfg, updates, tracked_keys))
    {
        Ok(handle) => Some(handle),
        Err(err) => {
            warn!(error = %err, "failed to spawn Yellowstone gRPC worker; leg disabled");
            None
        }
    }
}

fn run_grpc_loop(
    config: YellowstoneGrpcConfig,
    updates: Sender<AccountUpdate>,
    tracked_keys: Arc<std::sync::RwLock<std::collections::BTreeSet<Pubkey>>>,
) {
    #[cfg(feature = "geyser")]
    {
        crate::geyser_impl::run_grpc_loop(config, updates, tracked_keys)
    }
    #[cfg(not(feature = "geyser"))]
    {
        let _ = (config, updates, tracked_keys);
        tracing::error!(
            "GRPC_ENDPOINT is set but bot was built without the `geyser` feature; \
             rebuild with `cargo build -p bot --features geyser`"
        );
    }
}

/// Test hook for pushing a normalized Yellowstone notice into the feed channel.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn push_notice_for_test(tx: &Sender<AccountUpdate>, pubkey: Pubkey, data: Vec<u8>) {
    let notice = YellowstoneAccountNotice {
        pubkey,
        owner: Pubkey::default(),
        data: std::sync::Arc::from(data.into_boxed_slice()),
        slot: 1,
        write_version: 1,
        provider_name: GRPC_PROVIDER.to_string(),
    };
    let _ = tx.send(arb_ingestion::normalize_yellowstone_update(notice));
}

#[cfg_attr(not(feature = "geyser"), allow(dead_code))]
pub(crate) fn publish_notice(tx: &Sender<AccountUpdate>, notice: YellowstoneAccountNotice) {
    let update = arb_ingestion::normalize_yellowstone_update(notice);
    if tx.try_send(update).is_err() {
        warn!("Yellowstone gRPC channel backpressure; update dropped");
    }
}
