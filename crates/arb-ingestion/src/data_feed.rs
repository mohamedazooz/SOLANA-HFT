//! Pluggable low-latency data feeds (docs/03).
//!
//! [`DataFeedProvider`] is the push-based feed abstraction: subscribers name
//! the accounts they care about (Meteora `LbPair` + `BinArray`, comparison
//! DEX pools, kLend reserves) and pull normalized [`AccountUpdate`]s with a
//! bounded wait. Implementations:
//!
//! - `geyser` feature: Yellowstone gRPC (Geyser) account subscriptions over
//!   the two-way gRPC stream; filter updates are pushed on the live stream,
//!   so `subscribe`/`unsubscribe` never reconnect.
//! - DoubleZero Edge multicast shreds: integration point only — no vendor
//!   SDK is published for the Rust client yet, so no stub code ships here.
//!   (Jito ShredStream is sunset; do not add a ShredStream backend.)

use crate::AccountUpdate;
use arb_errors::{ArbError, ArbResult, ProviderError};
use solana_pubkey::Pubkey;
use std::time::Duration;

/// Push-capable account feed (Yellowstone gRPC today, DoubleZero Edge later).
///
/// Implementations must be usable from the synchronous ingestion thread:
/// `next_update` blocks for at most `timeout` and returns `Ok(None)` when the
/// feed is quiet. Errors are terminal: after an error is delivered the feed
/// is dead and the operator must reconnect (fresh provider).
pub trait DataFeedProvider: Send {
    /// Adds account keys to the subscription set (idempotent). Must be called
    /// with the full working set (`LbPair`s, `BinArray`s, comparison pools,
    /// reserves); providers that cannot delta-update reconnect internally.
    fn subscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()>;

    /// Removes account keys from the subscription set (best effort).
    fn unsubscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()>;

    /// Pulls the next update, waiting at most `timeout`. `Ok(None)` = quiet.
    fn next_update(&mut self, timeout: Duration) -> ArbResult<Option<AccountUpdate>>;

    /// Feed identity for logs and provenance labels.
    fn describe(&self) -> String;
}

#[cfg(feature = "geyser")]
mod geyser {
    use super::*;
    use arb_errors::IngestionError;
    use arb_types::{ProviderId, UnixTimestampNs};
    use crossbeam_channel::{unbounded, Receiver as CbReceiver, Sender as CbSender};
    use futures_util::{SinkExt, StreamExt};
    use std::collections::{BTreeSet, HashMap};
    use std::sync::Arc;
    use tokio::sync::mpsc as tokio_mpsc;
    use yellowstone_grpc_client::GeyserGrpcClient;
    use yellowstone_grpc_proto::geyser::{
        subscribe_update::UpdateOneof, CommitmentLevel, SubscribeRequest,
        SubscribeRequestFilterAccounts, SubscribeRequestPing, SubscribeUpdate,
    };

    #[derive(Debug, Clone)]
    enum FeedCommand {
        Subscribe(Vec<String>),
        Unsubscribe(Vec<String>),
        Shutdown,
    }

    /// Yellowstone gRPC (Geyser) feed. A dedicated worker thread owns the
    /// tokio runtime and the gRPC stream; the public API is synchronous.
    pub struct YellowstoneGeyserProvider {
        cmd_tx: tokio_mpsc::UnboundedSender<FeedCommand>,
        updates: CbReceiver<ArbResult<AccountUpdate>>,
        subscribed: BTreeSet<Pubkey>,
        endpoint: String,
    }

    impl YellowstoneGeyserProvider {
        /// Connects and starts the stream worker. `token` authenticates via
        /// the `x-token` header (empty/None for open endpoints).
        pub fn connect(endpoint: String, token: Option<String>) -> ArbResult<Self> {
            let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel();
            let (updates_tx, updates_rx): (CbSender<ArbResult<AccountUpdate>>, _) = unbounded();

            let worker_endpoint = endpoint.clone();
            std::thread::Builder::new()
                .name("yellowstone-geyser-worker".to_string())
                .spawn(move || {
                    run_worker(worker_endpoint, token, cmd_rx, updates_tx);
                })
                .map_err(|e| {
                    ArbError::Provider(ProviderError::Transport(format!(
                        "failed to spawn gRPC worker thread: {e}"
                    )))
                })?;

            Ok(Self {
                cmd_tx,
                updates: updates_rx,
                subscribed: BTreeSet::new(),
                endpoint,
            })
        }

        fn base58(keys: &[Pubkey]) -> Vec<String> {
            keys.iter().map(|k| k.to_string()).collect()
        }

        fn send(&self, command: FeedCommand) -> ArbResult<()> {
            self.cmd_tx
                .send(command)
                .map_err(|_| ArbError::Ingestion(IngestionError::ChannelClosed))
        }
    }

    impl Drop for YellowstoneGeyserProvider {
        fn drop(&mut self) {
            let _ = self.cmd_tx.send(FeedCommand::Shutdown);
        }
    }

    impl DataFeedProvider for YellowstoneGeyserProvider {
        fn subscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()> {
            if keys.is_empty() {
                return Ok(());
            }
            self.send(FeedCommand::Subscribe(Self::base58(keys)))?;
            for key in keys {
                self.subscribed.insert(*key);
            }
            Ok(())
        }

        fn unsubscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()> {
            if keys.is_empty() {
                return Ok(());
            }
            self.send(FeedCommand::Unsubscribe(Self::base58(keys)))?;
            for key in keys {
                self.subscribed.remove(key);
            }
            Ok(())
        }

        fn next_update(&mut self, timeout: Duration) -> ArbResult<Option<AccountUpdate>> {
            match self.updates.recv_timeout(timeout) {
                Ok(Ok(update)) => Ok(Some(update)),
                Ok(Err(e)) => Err(e),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(None),
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    Err(ArbError::Ingestion(IngestionError::ChannelClosed))
                }
            }
        }

        fn describe(&self) -> String {
            format!("yellowstone-grpc({})", self.endpoint)
        }
    }

    fn apply_filter_delta(
        filters: &mut HashMap<String, SubscribeRequestFilterAccounts>,
        keys: &[String],
        subscribe: bool,
    ) {
        for key in keys {
            if subscribe {
                filters.insert(
                    key.clone(),
                    SubscribeRequestFilterAccounts {
                        account: vec![key.clone()],
                        owner: Vec::new(),
                        filters: Vec::new(),
                        nonempty_txn_signature: None,
                        cuckoo_accounts_filter: None,
                    },
                );
            } else {
                filters.remove(key);
            }
        }
    }

    fn build_request(
        filters: &HashMap<String, SubscribeRequestFilterAccounts>,
    ) -> SubscribeRequest {
        SubscribeRequest {
            accounts: filters.clone(),
            commitment: Some(CommitmentLevel::Processed as i32),
            ..Default::default()
        }
    }

    fn map_update(update: SubscribeUpdate, provider: &ProviderId) -> Option<AccountUpdate> {
        let received_at_ns = UnixTimestampNs(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_nanos()
                .try_into()
                .ok()?,
        );
        match update.update_oneof? {
            UpdateOneof::Account(account) => {
                let info = account.account?;
                Some(AccountUpdate {
                    pubkey: Pubkey::try_from(info.pubkey.as_slice()).ok()?,
                    owner: Pubkey::try_from(info.owner.as_slice()).ok()?,
                    data: Arc::from(info.data.as_slice()),
                    slot: account.slot,
                    write_version: info.write_version,
                    provider: provider.clone(),
                    received_at_ns,
                })
            }
            _ => None,
        }
    }

    fn run_worker(
        endpoint: String,
        token: Option<String>,
        mut cmd_rx: tokio_mpsc::UnboundedReceiver<FeedCommand>,
        updates_tx: CbSender<ArbResult<AccountUpdate>>,
    ) {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                let _ = updates_tx.send(Err(ArbError::Provider(ProviderError::Transport(
                    format!("tokio runtime build failed: {e}"),
                ))));
                return;
            }
        };

        runtime.block_on(async move {
            let builder = match GeyserGrpcClient::build_from_shared(endpoint) {
                Ok(b) => b,
                Err(e) => {
                    let _ = updates_tx.send(Err(ArbError::Provider(ProviderError::Transport(
                        format!("invalid gRPC endpoint: {e}"),
                    ))));
                    return;
                }
            };
            let builder = match token.as_deref() {
                Some(t) if !t.is_empty() => match builder.x_token(Some(t.to_string())) {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = updates_tx.send(Err(ArbError::Provider(
                            ProviderError::Transport(format!("invalid x-token: {e}")),
                        )));
                        return;
                    }
                },
                _ => builder,
            };
            let mut client = match builder.connect().await {
                Ok(c) => c,
                Err(e) => {
                    let _ = updates_tx.send(Err(ArbError::Provider(ProviderError::Transport(
                        format!("gRPC connect failed: {e}"),
                    ))));
                    return;
                }
            };
            let (mut sink, mut stream) = match client.subscribe().await {
                Ok(pair) => pair,
                Err(e) => {
                    let _ = updates_tx.send(Err(ArbError::Provider(ProviderError::Transport(
                        format!("gRPC subscribe failed: {e}"),
                    ))));
                    return;
                }
            };

            let mut filters: HashMap<String, SubscribeRequestFilterAccounts> = HashMap::new();
            let provider = ProviderId::new("yellowstone-grpc");
            loop {
                tokio::select! {
                    command = cmd_rx.recv() => {
                        match command {
                            None | Some(FeedCommand::Shutdown) => break,
                            Some(FeedCommand::Subscribe(keys)) => {
                                apply_filter_delta(&mut filters, &keys, true);
                                if let Err(e) = sink.send(build_request(&filters)).await {
                                    let _ = updates_tx.send(Err(ArbError::Provider(
                                        ProviderError::Transport(format!(
                                            "filter update failed: {e}"
                                        )),
                                    )));
                                    break;
                                }
                            }
                            Some(FeedCommand::Unsubscribe(keys)) => {
                                apply_filter_delta(&mut filters, &keys, false);
                                if let Err(e) = sink.send(build_request(&filters)).await {
                                    let _ = updates_tx.send(Err(ArbError::Provider(
                                        ProviderError::Transport(format!(
                                            "filter update failed: {e}"
                                        )),
                                    )));
                                    break;
                                }
                            }
                        }
                    }
                    item = stream.next() => {
                        match item {
                            None => {
                                let _ = updates_tx.send(Err(ArbError::Ingestion(
                                    IngestionError::ChannelClosed,
                                )));
                                break;
                            }
                            Some(Err(status)) => {
                                let _ = updates_tx.send(Err(ArbError::Provider(
                                    ProviderError::Transport(format!("gRPC stream error: {status}")),
                                )));
                                break;
                            }
                            Some(Ok(update)) => {
                                if matches!(update.update_oneof, Some(UpdateOneof::Ping(_))) {
                                    // Reply to the server keepalive so idle
                                    // connections survive LB timeouts (60-90s
                                    // idle close); the empty maps change no
                                    // filters.
                                    let pong = SubscribeRequest {
                                        ping: Some(SubscribeRequestPing { id: 0 }),
                                        ..Default::default()
                                    };
                                    if let Err(e) = sink.send(pong).await {
                                        let _ = updates_tx.send(Err(ArbError::Provider(
                                            ProviderError::Transport(format!(
                                                "gRPC pong failed: {e}"
                                            )),
                                        )));
                                        break;
                                    }
                                    continue;
                                }
                                if let Some(account_update) = map_update(update, &provider) {
                                    if updates_tx.send(Ok(account_update)).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
    }
}

#[cfg(feature = "geyser")]
pub use geyser::YellowstoneGeyserProvider;

#[cfg(not(feature = "geyser"))]
/// Placeholder type that rejects every connection attempt with a typed
/// error; keeps downstream wiring compilable without the `geyser` feature.
pub struct YellowstoneGeyserProvider;

#[cfg(not(feature = "geyser"))]
impl YellowstoneGeyserProvider {
    pub fn connect(_endpoint: String, _token: Option<String>) -> ArbResult<Self> {
        Err(ArbError::Provider(ProviderError::YellowstoneNotCompiled))
    }
}
