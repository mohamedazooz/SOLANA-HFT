//! Yellowstone Geyser subscriber (`cargo build -p bot --features geyser`).

use arb_ingestion::{YellowstoneAccountNotice, YellowstoneGrpcConfig};
use crossbeam_channel::Sender;
use futures::{SinkExt, StreamExt};
use solana_pubkey::Pubkey;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tracing::{error, info, warn};
use yellowstone_grpc_client::GeyserGrpcClient;
use yellowstone_grpc_proto::prelude::{
    subscribe_update::UpdateOneof, CommitmentLevel, SubscribeRequest,
    SubscribeRequestFilterAccounts, SubscribeRequestPing, SubscribeUpdateAccountInfo,
};
use yellowstone_grpc_proto::tonic::transport::ClientTlsConfig;

use crate::yellowstone_grpc::{publish_notice, GRPC_PROVIDER};

const KEY_REFRESH: Duration = Duration::from_secs(5);
const RECONNECT_BACKOFF: Duration = Duration::from_secs(2);

pub(crate) fn run_grpc_loop(
    config: YellowstoneGrpcConfig,
    updates: Sender<arb_ingestion::AccountUpdate>,
    tracked_keys: Arc<RwLock<BTreeSet<Pubkey>>>,
) {
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("geyser-tokio")
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            error!(error = %err, "failed to start geyser tokio runtime");
            return;
        }
    };
    if let Err(err) = rt.block_on(run_async(config, updates, tracked_keys)) {
        error!(error = %err, "geyser worker exited with error");
    }
}

async fn run_async(
    config: YellowstoneGrpcConfig,
    updates: Sender<arb_ingestion::AccountUpdate>,
    tracked_keys: Arc<RwLock<BTreeSet<Pubkey>>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    loop {
        match connect_and_stream(&config, &updates, &tracked_keys).await {
            Ok(()) => warn!("geyser stream ended; reconnecting"),
            Err(err) => error!(error = %err, "geyser stream failed; reconnecting"),
        }
        tokio::time::sleep(RECONNECT_BACKOFF).await;
    }
}

async fn connect_and_stream(
    config: &YellowstoneGrpcConfig,
    updates: &Sender<arb_ingestion::AccountUpdate>,
    tracked_keys: &Arc<RwLock<BTreeSet<Pubkey>>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut client = build_client(config).await?;
    info!("geyser client connected");

    // Quotes stay on confirmed (or stricter finalized) bytes. `processed` can
    // reorg, so a multi-account route must not be priced from it.
    let commitment = match config.commitment.as_str() {
        "confirmed" => CommitmentLevel::Confirmed,
        "finalized" => CommitmentLevel::Finalized,
        other => {
            return Err(format!(
                "geyser commitment {other:?} is not a quote source; use confirmed"
            )
            .into());
        }
    };

    let initial_keys = read_tracked(tracked_keys);
    let (mut subscribe_tx, mut stream) = client
        .subscribe_with_request(Some(subscribe_request(&initial_keys, commitment)))
        .await?;

    let mut refresh = tokio::time::interval(KEY_REFRESH);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_keys = initial_keys;

    loop {
        tokio::select! {
            _ = refresh.tick() => {
                let keys = read_tracked(tracked_keys);
                if keys != last_keys {
                    subscribe_tx
                        .send(subscribe_request(&keys, commitment))
                        .await?;
                    last_keys = keys;
                    info!(accounts = last_keys.len(), "geyser subscription refreshed");
                }
            }
            msg = stream.next() => {
                let Some(msg) = msg else { break };
                let msg = msg?;
                if let Some(UpdateOneof::Account(account)) = msg.update_oneof {
                    let Some(info) = account.account else { continue };
                    if let Some(notice) = notice_from_account(account.slot, info) {
                        publish_notice(updates, notice);
                    }
                } else if let Some(UpdateOneof::Ping(_)) = msg.update_oneof {
                    subscribe_tx
                        .send(SubscribeRequest {
                            ping: Some(SubscribeRequestPing { id: 1 }),
                            ..Default::default()
                        })
                        .await?;
                }
            }
        }
    }
    Ok(())
}

async fn build_client(
    config: &YellowstoneGrpcConfig,
) -> Result<
    GeyserGrpcClient<impl yellowstone_grpc_client::Interceptor>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    let mut builder = GeyserGrpcClient::build_from_shared(config.endpoint.clone())?
        .x_token(config.x_token.clone())?
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30));
    if config.endpoint.starts_with("https://") {
        builder = builder.tls_config(ClientTlsConfig::new().with_native_roots())?;
    }
    Ok(builder.connect().await?)
}

fn read_tracked(tracked_keys: &Arc<RwLock<BTreeSet<Pubkey>>>) -> BTreeSet<Pubkey> {
    tracked_keys
        .read()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

fn subscribe_request(keys: &BTreeSet<Pubkey>, commitment: CommitmentLevel) -> SubscribeRequest {
    let mut accounts: HashMap<String, SubscribeRequestFilterAccounts> = HashMap::new();
    accounts.insert(
        "tracked".into(),
        SubscribeRequestFilterAccounts {
            account: keys.iter().map(|k| k.to_string()).collect(),
            owner: vec![],
            filters: vec![],
            nonempty_txn_signature: None,
        },
    );
    SubscribeRequest {
        accounts,
        commitment: Some(commitment as i32),
        ..Default::default()
    }
}

fn notice_from_account(
    slot: u64,
    info: SubscribeUpdateAccountInfo,
) -> Option<YellowstoneAccountNotice> {
    let pubkey = Pubkey::try_from(info.pubkey.as_slice()).ok()?;
    let owner = Pubkey::try_from(info.owner.as_slice()).ok()?;
    Some(YellowstoneAccountNotice {
        pubkey,
        owner,
        data: std::sync::Arc::from(info.data.into_boxed_slice()),
        slot,
        write_version: info.write_version,
        provider_name: GRPC_PROVIDER.to_string(),
    })
}
