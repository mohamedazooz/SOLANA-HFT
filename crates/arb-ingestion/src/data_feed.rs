//! Solana JSON-RPC WebSocket account feed.
//!
//! One PubSubClient multiplexes accountSubscribe and slotSubscribe requests.
//! The worker owns its Tokio runtime; callers use a synchronous bounded API.
//! A stream disconnect invalidates local state. The feed reconnects to the
//! next configured endpoint and restores all subscriptions, but consumers
//! must rebuild their account snapshot after every Connected event.

use crate::AccountUpdate;
use arb_errors::{ArbError, ArbResult, ProviderError};
use arb_types::ProviderId;
use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use futures_util::StreamExt;
use solana_account_decoder_client_types::UiAccount;
use solana_client::{
    nonblocking::pubsub_client::PubsubClient,
    rpc_config::{RpcAccountInfoConfig, RpcTransactionLogsConfig, RpcTransactionLogsFilter},
};
use solana_sdk::{commitment_config::CommitmentConfig, pubkey::Pubkey};
use std::{
    collections::{BTreeSet, HashMap},
    str::FromStr,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};
use tokio::sync::{mpsc as tokio_mpsc, oneshot};

const DEFAULT_ACCOUNT_SUBSCRIBE_CONCURRENCY: usize = 8;
const MAX_ACCOUNT_SUBSCRIBE_CONCURRENCY: usize = 32;

fn configured_account_subscribe_concurrency(configured: Option<&str>) -> usize {
    configured
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_ACCOUNT_SUBSCRIBE_CONCURRENCY)
        .clamp(1, MAX_ACCOUNT_SUBSCRIBE_CONCURRENCY)
}

fn configured_account_subscribe_pacing_ms(configured: Option<&str>) -> u64 {
    configured
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(25)
        .min(5_000)
}

static WS_SUBSCRIBE_CONCURRENCY: OnceLock<usize> = OnceLock::new();
static WS_SUBSCRIBE_PACING_MS: OnceLock<u64> = OnceLock::new();

fn account_subscribe_concurrency() -> usize {
    *WS_SUBSCRIBE_CONCURRENCY.get_or_init(|| {
        configured_account_subscribe_concurrency(
            std::env::var("WS_SUBSCRIBE_CONCURRENCY").ok().as_deref(),
        )
    })
}

fn account_subscribe_pacing_ms() -> u64 {
    *WS_SUBSCRIBE_PACING_MS.get_or_init(|| {
        configured_account_subscribe_pacing_ms(
            std::env::var("WS_SUBSCRIBE_PACING_MS").ok().as_deref(),
        )
    })
}
const ACCOUNT_SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(15);
const ACCOUNT_UNSUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(5);
// A timed-out accountSubscribe future must not be retried on the same
// PubSubClient session: Solana's multiplexer retains the request ID, and
// cancelling its response receiver can make a late ACK terminate the socket.
// Treat the timeout as a session-level failure and reconnect/resubscribe all
// retained keys on a fresh client instead.

/// Normalized events from the live feed.
#[derive(Debug, Clone)]
pub enum FeedEvent {
    /// An account changed at the supplied bank slot.
    Account(AccountUpdate),
    /// A bounded, ordered batch of account notifications drained together.
    /// No account updates are dropped or reordered when forming this batch.
    AccountBatch(Vec<AccountUpdate>),
    /// The WebSocket is connected and all retained subscriptions are restored.
    Connected { provider: String },
    /// The previous WebSocket session ended; account state must be rebuilt.
    Disconnected { provider: String, reason: String },
    /// Slot heartbeat. It is not an account update and must not change account state.
    Slot { slot: u64 },
    /// DEX program log notification. Telemetry only: it must never change
    /// account state or invalidate a snapshot.
    ProgramLogs {
        program: Pubkey,
        slot: u64,
        signature: String,
        failed: bool,
    },
}

/// Push-capable account feed. Subscription intent is retained across reconnects.
pub trait DataFeedProvider: Send {
    fn subscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()>;
    fn unsubscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()>;
    fn next_event(&mut self, timeout: Duration) -> ArbResult<Option<FeedEvent>>;
    fn describe(&self) -> String;
}

enum FeedCommand {
    Subscribe(Vec<Pubkey>, SyncSender<Result<(), String>>),
    Unsubscribe(Vec<Pubkey>, SyncSender<Result<(), String>>),
    SubscribeLogs(Vec<Pubkey>, SyncSender<Result<(), String>>),
    Shutdown,
}

/// A server-acknowledged account subscription request that can be polled
/// without blocking the caller's WebSocket event loop.
pub struct PendingAccountSubscription {
    keys: Vec<Pubkey>,
    ack_rx: mpsc::Receiver<Result<(), String>>,
}

impl PendingAccountSubscription {
    pub fn keys(&self) -> &[Pubkey] {
        &self.keys
    }

    pub fn try_result(&self) -> Result<Option<Result<(), String>>, mpsc::TryRecvError> {
        match self.ack_rx.try_recv() {
            Ok(result) => Ok(Some(result)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// A single WebSocket PubSub connection with ordered endpoint failover.
pub struct SolanaWebSocketProvider {
    command_tx: tokio_mpsc::Sender<FeedCommand>,
    events: Receiver<ArbResult<FeedEvent>>,
    subscribed: BTreeSet<Pubkey>,
    pending_subscribed: BTreeSet<Pubkey>,
    log_programs: BTreeSet<Pubkey>,
    active_endpoint: Arc<Mutex<String>>,
    healthy: Arc<std::sync::atomic::AtomicBool>,
    confirmed_subscriptions: Arc<AtomicUsize>,
}

impl SolanaWebSocketProvider {
    /// Connects to the first healthy endpoint. Later disconnects rotate through
    /// the remaining endpoints and re-subscribe the retained account set.
    pub fn connect(endpoints: Vec<String>) -> ArbResult<Self> {
        Self::connect_with_capacity(endpoints, 16_384)
    }

    pub fn connect_with_capacity(endpoints: Vec<String>, capacity: usize) -> ArbResult<Self> {
        let endpoints: Vec<String> = endpoints
            .into_iter()
            .map(|url| url.trim().to_string())
            .filter(|url| !url.is_empty())
            .collect();
        if endpoints.is_empty() {
            return Err(transport_error("no WebSocket endpoints configured"));
        }

        for endpoint in &endpoints {
            if !(endpoint.starts_with("wss://") || endpoint.starts_with("ws://")) {
                return Err(transport_error(format!(
                    "invalid WebSocket endpoint scheme: {}",
                    redact_url(endpoint)
                )));
            }
        }

        let (command_tx, command_rx) = tokio_mpsc::channel(1_024);
        let (event_tx, event_rx) = bounded(capacity.max(64));
        let (first_ready_tx, first_ready_rx) = mpsc::sync_channel(1);
        let active_endpoint = Arc::new(Mutex::new(String::new()));
        let healthy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let confirmed_subscriptions = Arc::new(AtomicUsize::new(0));
        let write_version = Arc::new(AtomicU64::new(1));
        let worker_endpoint = Arc::clone(&active_endpoint);
        let worker_version = Arc::clone(&write_version);
        let worker_health = Arc::clone(&healthy);
        let worker_confirmed_subscriptions = Arc::clone(&confirmed_subscriptions);

        std::thread::Builder::new()
            .name("solana-websocket-feed".to_string())
            .spawn(move || {
                run_worker(
                    endpoints,
                    command_rx,
                    event_tx,
                    first_ready_tx,
                    FeedWorkerState {
                        active_endpoint: worker_endpoint,
                        write_version: worker_version,
                        healthy: worker_health,
                        confirmed_subscriptions: worker_confirmed_subscriptions,
                    },
                );
            })
            .map_err(|err| transport_error(format!("failed to spawn WebSocket worker: {err}")))?;

        match first_ready_rx.recv_timeout(Duration::from_secs(30)) {
            Ok(Ok(())) => Ok(Self {
                command_tx,
                events: event_rx,
                subscribed: BTreeSet::new(),
                pending_subscribed: BTreeSet::new(),
                log_programs: BTreeSet::new(),
                active_endpoint,
                healthy,
                confirmed_subscriptions,
            }),
            Ok(Err(reason)) => Err(transport_error(reason)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = command_tx.try_send(FeedCommand::Shutdown);
                Err(transport_error(
                    "timed out waiting for an initial Solana WebSocket connection",
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(transport_error("WebSocket worker exited before connecting"))
            }
        }
    }

    /// Queue account subscriptions and return immediately. The acknowledgement
    /// is completed by the feed worker after every requested accountSubscribe
    /// request in the batch has been acknowledged or rejected.
    pub fn request_subscribe(
        &mut self,
        keys: &[Pubkey],
    ) -> ArbResult<Option<PendingAccountSubscription>> {
        let mut seen = BTreeSet::new();
        let fresh = keys
            .iter()
            .copied()
            .filter(|key| {
                !self.subscribed.contains(key)
                    && !self.pending_subscribed.contains(key)
                    && seen.insert(*key)
            })
            .collect::<Vec<_>>();
        if fresh.is_empty() {
            return Ok(None);
        }

        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        self.command_tx
            .try_send(FeedCommand::Subscribe(fresh.clone(), ack_tx))
            .map_err(|_| transport_error("WebSocket worker command channel closed"))?;
        self.pending_subscribed.extend(fresh.iter().copied());
        Ok(Some(PendingAccountSubscription {
            keys: fresh,
            ack_rx,
        }))
    }

    /// Finalize the local subscription index after polling the request ACK.
    /// A failed batch is removed from the pending set so it can be retried.
    pub fn finish_subscription_request(
        &mut self,
        request: PendingAccountSubscription,
        acknowledged: bool,
    ) -> Vec<Pubkey> {
        for key in &request.keys {
            self.pending_subscribed.remove(key);
        }
        if acknowledged {
            self.subscribed.extend(request.keys.iter().copied());
        }
        request.keys
    }

    /// Returns false as soon as the worker detects a socket or subscription gap.
    pub fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }

    /// Number of account subscriptions whose server ACK tasks are currently
    /// active on this WebSocket session. Retained intent while disconnected
    /// is deliberately excluded.
    pub fn confirmed_subscription_count(&self) -> usize {
        self.confirmed_subscriptions.load(Ordering::Acquire)
    }

    fn endpoint_label(&self) -> String {
        self.active_endpoint
            .lock()
            .map(|value| redact_url(&value))
            .unwrap_or_else(|_| "<endpoint unavailable>".to_string())
    }

    /// Wait for one feed event, then drain a bounded number of immediately
    /// available events. Consecutive account notifications are returned as
    /// one ordered batch so consumers can update state before one expensive
    /// evaluation cycle. Connection transitions remain hard batch barriers.
    pub fn next_events(
        &mut self,
        timeout: Duration,
        max_events: usize,
    ) -> ArbResult<Vec<FeedEvent>> {
        if max_events == 0 {
            return Err(transport_error(
                "feed batch limit must be greater than zero",
            ));
        }

        let Some(first) = self.next_event(timeout)? else {
            return Ok(Vec::new());
        };
        let mut drained = Vec::with_capacity(max_events.min(1024));
        drained.push(first);

        while drained.len() < max_events {
            match self.events.try_recv() {
                Ok(Ok(event)) => drained.push(event),
                Ok(Err(err)) => return Err(err),
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    return Err(transport_error("WebSocket event channel closed"));
                }
            }
        }

        if drained.len() == 1 && !matches!(drained[0], FeedEvent::Account(_)) {
            return Ok(drained);
        }

        Ok(coalesce_events(drained))
    }
}

impl Drop for SolanaWebSocketProvider {
    fn drop(&mut self) {
        let _ = self.command_tx.try_send(FeedCommand::Shutdown);
    }
}

#[cfg(test)]
fn fresh_unique_subscription_keys(existing: &BTreeSet<Pubkey>, keys: &[Pubkey]) -> Vec<Pubkey> {
    let mut seen = BTreeSet::new();
    keys.iter()
        .copied()
        .filter(|key| !existing.contains(key) && seen.insert(*key))
        .collect()
}

impl DataFeedProvider for SolanaWebSocketProvider {
    fn subscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()> {
        let Some(request) = self.request_subscribe(keys)? else {
            return Ok(());
        };

        match request.ack_rx.recv_timeout(Duration::from_secs(180)) {
            Ok(Ok(())) => {
                self.finish_subscription_request(request, true);
                Ok(())
            }
            Ok(Err(reason)) => {
                self.finish_subscription_request(request, false);
                Err(transport_error(reason))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.finish_subscription_request(request, false);
                Err(transport_error(
                    "timed out waiting for accountSubscribe acknowledgements (180 seconds)",
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.finish_subscription_request(request, false);
                Err(transport_error("WebSocket subscription worker stopped"))
            }
        }
    }

    fn unsubscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()> {
        let removable: Vec<Pubkey> = keys
            .iter()
            .copied()
            .filter(|key| self.subscribed.contains(key))
            .collect();
        if removable.is_empty() {
            return Ok(());
        }

        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        self.command_tx
            .try_send(FeedCommand::Unsubscribe(removable.clone(), ack_tx))
            .map_err(|_| transport_error("WebSocket worker command channel closed"))?;
        match ack_rx.recv_timeout(Duration::from_secs(60)) {
            Ok(Ok(())) => {
                for key in removable {
                    self.subscribed.remove(&key);
                }
                Ok(())
            }
            Ok(Err(reason)) => Err(transport_error(reason)),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(transport_error(
                "timed out waiting for accountUnsubscribe acknowledgements",
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(transport_error("WebSocket unsubscription worker stopped"))
            }
        }
    }

    fn next_event(&mut self, timeout: Duration) -> ArbResult<Option<FeedEvent>> {
        match self.events.recv_timeout(timeout) {
            Ok(event) => event.map(Some),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(None),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                Err(transport_error("WebSocket event channel closed"))
            }
        }
    }

    fn describe(&self) -> String {
        format!("solana-websocket({})", self.endpoint_label())
    }
}

impl SolanaWebSocketProvider {
    /// Subscribe to DEX program log notifications (telemetry only). The intent
    /// is retained across reconnects like account subscriptions.
    pub fn subscribe_logs(&mut self, programs: &[Pubkey]) -> ArbResult<()> {
        let fresh: Vec<Pubkey> = programs
            .iter()
            .filter(|key| !self.log_programs.contains(key))
            .copied()
            .collect();
        if fresh.is_empty() {
            return Ok(());
        }

        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        self.command_tx
            .try_send(FeedCommand::SubscribeLogs(fresh.clone(), ack_tx))
            .map_err(|_| transport_error("WebSocket worker command channel closed"))?;

        match ack_rx.recv_timeout(Duration::from_secs(60)) {
            Ok(Ok(())) => {
                self.log_programs.extend(fresh);
                Ok(())
            }
            Ok(Err(reason)) => Err(transport_error(reason)),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(transport_error(
                "timed out waiting for logsSubscribe acknowledgements (60 seconds)",
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(transport_error("WebSocket subscription worker stopped"))
            }
        }
    }
}

struct FeedWorkerState {
    active_endpoint: Arc<Mutex<String>>,
    write_version: Arc<AtomicU64>,
    healthy: Arc<std::sync::atomic::AtomicBool>,
    confirmed_subscriptions: Arc<AtomicUsize>,
}

fn run_worker(
    endpoints: Vec<String>,
    mut command_rx: tokio_mpsc::Receiver<FeedCommand>,
    event_tx: Sender<ArbResult<FeedEvent>>,
    first_ready_tx: SyncSender<Result<(), String>>,
    state: FeedWorkerState,
) {
    let FeedWorkerState {
        active_endpoint,
        write_version,
        healthy,
        confirmed_subscriptions,
    } = state;
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            healthy.store(false, Ordering::Release);
            confirmed_subscriptions.store(0, Ordering::Release);
            let _ = first_ready_tx.send(Err(format!("Tokio runtime initialization failed: {err}")));
            return;
        }
    };
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async move {
        let mut subscribed = BTreeSet::<Pubkey>::new();
        let mut log_programs = BTreeSet::<Pubkey>::new();
        let mut endpoint_index = 0usize;
        let mut backoff = Duration::from_millis(500);
        let mut consecutive_ws_failures = 0usize;
        let mut first_ready_tx = Some(first_ready_tx);

        loop {
            let mut connected: Option<(Arc<PubsubClient>, String)> = None;
            let mut connection_failures = Vec::with_capacity(endpoints.len());
            for offset in 0..endpoints.len() {
                let index = (endpoint_index + offset) % endpoints.len();
                let endpoint = endpoints[index].clone();
                match tokio::time::timeout(
                    Duration::from_secs(10),
                    PubsubClient::new(&endpoint),
                )
                .await
                {
                    Ok(Ok(client)) => {
                        endpoint_index = index;
                        connected = Some((Arc::new(client), endpoint));
                        break;
                    }
                    Ok(Err(err)) => {
                        // Client errors can contain the original URL. Replace it
                        // before surfacing diagnostics so API-key query values do
                        // not enter logs or the caller-visible startup error.
                        let reason = err.to_string().replace(&endpoint, &redact_url(&endpoint));
                        connection_failures.push(format!("{}: {reason}", redact_url(&endpoint)));
                        tracing::warn!(
                            endpoint = %redact_url(&endpoint),
                            error = %reason,
                            "WebSocket connection failed; trying next endpoint"
                        );
                    }
                    Err(_) => {
                        connection_failures.push(format!(
                            "{}: connection timed out after 10s",
                            redact_url(&endpoint)
                        ));
                        tracing::warn!(
                            endpoint = %redact_url(&endpoint),
                            "WebSocket connection timed out; trying next endpoint"
                        );
                    }
                }
            }

            let Some((client, endpoint)) = connected else {
                healthy.store(false, Ordering::Release);
                confirmed_subscriptions.store(0, Ordering::Release);
                if let Some(ready) = first_ready_tx.take() {
                    let summary = if connection_failures.is_empty() {
                        "no endpoint attempt produced a result".to_string()
                    } else {
                        connection_failures.join(" | ")
                    };
                    let _ = ready.send(Err(format!(
                        "all configured WebSocket endpoints failed: {summary}"
                    )));
                    return;
                }
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {},
                    command = command_rx.recv() => {
                        match command {
                            None | Some(FeedCommand::Shutdown) => return,
                            Some(FeedCommand::Subscribe(keys, ack)) => {
                                // Retain subscription intent while disconnected.
                                // The caller must still check is_healthy() before quoting.
                                subscribed.extend(keys);
                                let _ = ack.send(Ok(()));
                            }
                            Some(FeedCommand::Unsubscribe(keys, ack)) => {
                                for key in keys {
                                    subscribed.remove(&key);
                                }
                                let _ = ack.send(Ok(()));
                            }
                            Some(FeedCommand::SubscribeLogs(programs, ack)) => {
                                // Retain log subscription intent while disconnected.
                                log_programs.extend(programs);
                                let _ = ack.send(Ok(()));
                            }
                        }
                    }
                }
                backoff = (backoff * 2).min(Duration::from_secs(15));
                continue;
            };

            backoff = Duration::from_millis(500);
            let provider_name = provider_name(&endpoint);
            let provider_id = ProviderId::new(&provider_name);
            if let Ok(mut active) = active_endpoint.lock() {
                *active = endpoint.clone();
            }

            let (failure_tx, mut failure_rx) = tokio_mpsc::channel::<String>(128);
            // Keep every local subscription task so a failed session cannot
            // leave streams alive while the worker connects to a new endpoint.
            let mut subscription_tasks = Vec::new();
            let mut account_tasks = HashMap::<Pubkey, AccountSubscriptionTask>::new();
            let account_subscription_context = AccountSubscriptionContext {
                client: Arc::clone(&client),
                provider: provider_id,
                event_tx: event_tx.clone(),
                failure_tx: failure_tx.clone(),
                write_version: Arc::clone(&write_version),
            };
            let startup_result = async {
                start_slot_subscription(
                    Arc::clone(&client),
                    event_tx.clone(),
                    failure_tx.clone(),
                    &mut subscription_tasks,
                )
                .await?;
                start_account_subscriptions(
                    account_subscription_context.clone(),
                    subscribed.iter().copied().collect(),
                    &mut account_tasks,
                    &mut subscribed,
                )
                .await?;
                // Log notifications are telemetry: a failed logsSubscribe must
                // not tear down the account feed, so its errors stay non-fatal.
                for program in log_programs.iter().copied() {
                    if let Err(err) = start_logs_subscription(
                        Arc::clone(&client),
                        program,
                        event_tx.clone(),
                        &mut subscription_tasks,
                    )
                    .await
                    {
                        tracing::warn!(
                            provider = %provider_name,
                            program = %program,
                            error = %err,
                            "logsSubscribe failed; continuing without program log telemetry"
                        );
                    }
                }
                Ok::<(), String>(())
            }
            .await;

            if let Err(reason) = startup_result {
                for (_, task) in account_tasks.drain() {
                    task.join.abort();
                    let _ = task.join.await;
                }
                for task in subscription_tasks.drain(..) {
                    task.abort();
                    let _ = task.await;
                }
                healthy.store(false, Ordering::Release);
                confirmed_subscriptions.store(0, Ordering::Release);

                // Before the first healthy connection, fail over across the
                // configured providers for session-level failures (including
                // accountSubscribe ACK timeouts). Non-session account errors
                // remain visible as an immediate startup failure.
                let initial_startup = first_ready_tx.is_some();
                if initial_startup && !is_session_level_failure(&reason) {
                    if let Some(ready) = first_ready_tx.take() {
                        let _ = ready.send(Err(reason));
                    }
                    return;
                }
                if !initial_startup {
                    let _ = send_control_event(
                        &event_tx,
                        FeedEvent::Disconnected {
                            provider: provider_name,
                            reason: reason.clone(),
                        },
                    );
                }

                drop(client);
                endpoint_index = (endpoint_index + 1) % endpoints.len();
                consecutive_ws_failures = consecutive_ws_failures.saturating_add(1);
                // Fail over immediately across remaining providers without sleeping.
                // After a full provider pass, fail initial startup closed or back off
                // before the next reconnect pass.
                if consecutive_ws_failures >= endpoints.len() {
                    if let Some(ready) = first_ready_tx.take() {
                        let _ = ready.send(Err(format!(
                            "all configured WebSocket endpoints failed during initial subscription restore; last_error={reason}"
                        )));
                        return;
                    }
                    consecutive_ws_failures = 0;
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(15));
                }
                continue;
            }

            consecutive_ws_failures = 0;
            confirmed_subscriptions.store(account_tasks.len(), Ordering::Release);
            healthy.store(true, Ordering::Release);
            if let Some(ready) = first_ready_tx.take() {
                let _ = ready.send(Ok(()));
            }
            let _ = send_control_event(
                &event_tx,
                FeedEvent::Connected {
                    provider: provider_name.clone(),
                },
            );

            let disconnect_reason = loop {
                tokio::select! {
                    command = command_rx.recv() => {
                        match command {
                            None | Some(FeedCommand::Shutdown) => {
                                healthy.store(false, Ordering::Release);
                confirmed_subscriptions.store(0, Ordering::Release);
                                for task in account_tasks.values() {
                                    task.join.abort();
                                }
                                for task in subscription_tasks.drain(..) {
                                    task.abort();
                                }
                                return;
                            },
                            Some(FeedCommand::Subscribe(keys, ack)) => {
                                let fresh = keys
                                    .into_iter()
                                    .filter(|key| !subscribed.contains(key))
                                    .collect::<Vec<_>>();
                                match start_account_subscriptions(
                                    account_subscription_context.clone(),
                                    fresh.clone(),
                                    &mut account_tasks,
                                    &mut subscribed,
                                ).await {
                                    Ok(()) => {
                                        confirmed_subscriptions
                                            .store(account_tasks.len(), Ordering::Release);
                                        let _ = ack.send(Ok(()));
                                    }
                                    Err(reason) if is_session_level_failure(&reason) => {
                                        // The socket died mid-burst, so every
                                        // in-flight key failed at once. Retain the
                                        // subscription intent for the whole batch;
                                        // the reconnect path below resubscribes all
                                        // retained keys after the session is rebuilt.
                                        tracing::warn!(
                                            provider = %provider_name,
                                            requested = fresh.len(),
                                            reason = %reason,
                                            "accountSubscribe burst failed at session level; retaining intent and rebuilding the WebSocket session"
                                        );
                                        retain_subscription_intent(&fresh, &mut subscribed);
                                        let _ = ack.send(Ok(()));
                                        break reason;
                                    }
                                    Err(reason) => {
                                        let _ = ack.send(Err(reason.clone()));
                                        break reason;
                                    }
                                }
                            }
                            Some(FeedCommand::Unsubscribe(keys, ack)) => {
                                for key in keys {
                                    if let Some(task) = account_tasks.remove(&key) {
                                        let _ = task.cancel.send(());
                                        let _ = task.join.await;
                                    }
                                    subscribed.remove(&key);
                                }
                                confirmed_subscriptions
                                    .store(account_tasks.len(), Ordering::Release);
                                let _ = ack.send(Ok(()));
                            }
                            Some(FeedCommand::SubscribeLogs(programs, ack)) => {
                                let mut failed = Vec::new();
                                for program in programs {
                                    if log_programs.contains(&program) {
                                        continue;
                                    }
                                    if let Err(err) = start_logs_subscription(
                                        Arc::clone(&client),
                                        program,
                                        event_tx.clone(),
                                        &mut subscription_tasks,
                                    )
                                    .await
                                    {
                                        // Telemetry failures never tear down the feed,
                                        // but leave failed programs unsubscribed so retries work.
                                        tracing::warn!(
                                            provider = %provider_name,
                                            program = %program,
                                            error = %err,
                                            "logsSubscribe failed; continuing without program log telemetry"
                                        );
                                        failed.push(program);
                                        continue;
                                    }
                                    log_programs.insert(program);
                                }
                                if failed.is_empty() {
                                    let _ = ack.send(Ok(()));
                                } else {
                                    let _ = ack.send(Err(format!(
                                        "logsSubscribe failed for {} program(s)",
                                        failed.len()
                                    )));
                                }
                            }
                        }
                    }
                    failure = failure_rx.recv() => {
                        break failure.unwrap_or_else(|| "WebSocket subscription task stopped".into());
                    }
                }
            };

            healthy.store(false, Ordering::Release);
                confirmed_subscriptions.store(0, Ordering::Release);
            tracing::warn!(
                provider = %provider_name,
                reason = %disconnect_reason,
                "WebSocket feed disconnected; account state requires a fresh HTTP snapshot"
            );
            let _ = send_control_event(
                &event_tx,
                FeedEvent::Disconnected {
                    provider: provider_name,
                    reason: disconnect_reason,
                },
            );

            // Abort all old streams before reconnecting; otherwise their Arc client
            // handles can keep the previous socket alive and emit stale updates.
            for task in account_tasks.values() {
                task.join.abort();
            }
            account_tasks.clear();
            for task in subscription_tasks.drain(..) {
                task.abort();
            }
            drop(client);
            endpoint_index = (endpoint_index + 1) % endpoints.len();
            consecutive_ws_failures = consecutive_ws_failures.saturating_add(1);
            // Rotate to the next WebSocket provider immediately on failure;
            // back off only after cycling through all configured endpoints.
            if consecutive_ws_failures >= endpoints.len() {
                consecutive_ws_failures = 0;
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(15));
            }
        }
    });
}

#[derive(Clone)]
struct AccountSubscriptionContext {
    client: Arc<PubsubClient>,
    provider: ProviderId,
    event_tx: Sender<ArbResult<FeedEvent>>,
    failure_tx: tokio_mpsc::Sender<String>,
    write_version: Arc<AtomicU64>,
}

struct AccountSubscriptionTask {
    cancel: oneshot::Sender<()>,
    join: tokio::task::JoinHandle<()>,
}

fn retain_subscription_intent(keys: &[Pubkey], subscribed: &mut BTreeSet<Pubkey>) {
    subscribed.extend(keys.iter().copied());
}

async fn start_account_subscriptions(
    context: AccountSubscriptionContext,
    keys: Vec<Pubkey>,
    tasks: &mut HashMap<Pubkey, AccountSubscriptionTask>,
    subscribed: &mut BTreeSet<Pubkey>,
) -> Result<(), String> {
    // Bound fan-out and pace each window. A session-level failure stops this
    // batch immediately; retrying individual requests on the same multiplexed
    // PubSubClient can leave cancelled request IDs behind.
    let provider_name = context.provider.clone();
    let mut seen = BTreeSet::new();
    let pending_keys: Vec<Pubkey> = keys.into_iter().filter(|key| seen.insert(*key)).collect();
    let mut terminal_failures = Vec::new();
    let concurrency = account_subscribe_concurrency();
    let pacing_ms = account_subscribe_pacing_ms();

    for window in pending_keys.chunks(concurrency) {
        let requests = window
            .iter()
            .copied()
            .map(|key| {
                let context = context.clone();
                async move {
                    let result = start_account_subscription(context, key).await;
                    (key, result)
                }
            })
            .collect::<Vec<_>>();

        for (key, result) in futures_util::future::join_all(requests).await {
            match result {
                Ok(task) => {
                    // Subscription intent becomes durable only after the server
                    // acknowledges accountSubscribe.
                    subscribed.insert(key);
                    tasks.insert(key, task);
                }
                Err(reason) if is_session_level_failure(&reason) => {
                    tracing::warn!(
                        provider = %provider_name,
                        account = %key,
                        reason = %reason,
                        "accountSubscribe failure requires rebuilding the WebSocket session"
                    );
                    // Preserve the complete requested set, including accounts
                    // whose ACK was pending when the session failed. The next
                    // endpoint must restore all keys, not only earlier ACKs.
                    retain_subscription_intent(&pending_keys, subscribed);
                    return Err(format!("{key}: {reason}"));
                }
                Err(reason) => terminal_failures.push(format!("{key}: {reason}")),
            }
        }

        if pacing_ms > 0 {
            tokio::time::sleep(Duration::from_millis(pacing_ms)).await;
        }
    }

    if terminal_failures.is_empty() {
        Ok(())
    } else {
        Err(terminal_failures.join(" | "))
    }
}

/// True when the reported failures indicate the WebSocket session itself died
/// (for example "connection closed" from the provider), rather than a
/// per-account rejection. In that case the reconnect path must resubscribe
/// every retained key instead of reporting each account as permanently failed.
fn is_session_level_failure(reason: &str) -> bool {
    reason.contains("connection closed")
        || reason.contains("channel closed")
        || reason.contains("acknowledgement timed out")
        || reason.contains("accountSubscribe stream ended")
        || reason.contains("slotSubscribe failed")
        || reason.contains("WebSocket session must be rebuilt")
}

async fn start_account_subscription(
    context: AccountSubscriptionContext,
    key: Pubkey,
) -> Result<AccountSubscriptionTask, String> {
    let AccountSubscriptionContext {
        client,
        provider,
        event_tx,
        failure_tx,
        write_version,
    } = context;
    let (ready_tx, ready_rx) = oneshot::channel();
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    let task = tokio::task::spawn_local(async move {
        let config = RpcAccountInfoConfig {
            encoding: Some(solana_account_decoder_client_types::UiAccountEncoding::Base64),
            commitment: Some(CommitmentConfig::confirmed()),
            ..RpcAccountInfoConfig::default()
        };
        let subscription = tokio::time::timeout(
            ACCOUNT_SUBSCRIBE_TIMEOUT,
            client.account_subscribe(&key, Some(config)),
        )
        .await;
        match subscription {
            Ok(Ok((mut notifications, unsubscribe))) => {
                let _ = ready_tx.send(Ok(()));
                loop {
                    tokio::select! {
                        _ = &mut cancel_rx => {
                            if tokio::time::timeout(ACCOUNT_UNSUBSCRIBE_TIMEOUT, unsubscribe())
                                .await
                                .is_err()
                            {
                                let _ = failure_tx.try_send(format!(
                                    "accountUnsubscribe timed out for {key}; WebSocket session must be rebuilt"
                                ));
                            }
                            return;
                        }
                        notification = notifications.next() => {
                            let Some(notification) = notification else {
                                break;
                            };
                            let version = write_version.fetch_add(1, Ordering::Relaxed);
                            let update = map_account_update(
                                key,
                                notification.context.slot,
                                notification.value,
                                &provider,
                                version,
                            );
                            let event = update.map(FeedEvent::Account);
                            match event_tx.try_send(event) {
                                Ok(()) => {}
                                Err(TrySendError::Full(_)) => {
                                    let _ = failure_tx
                                        .send("WebSocket consumer queue overflowed; state is unsafe".into())
                                        .await;
                                    return;
                                }
                                Err(TrySendError::Disconnected(_)) => return,
                            }
                        }
                    }
                }
                let _ = failure_tx
                    .send(format!("accountSubscribe stream ended for account {key}"))
                    .await;
            }
            Ok(Err(err)) => {
                let reason = format!("accountSubscribe failed for {key}: {err}");
                let _ = ready_tx.send(Err(reason));
            }
            Err(_) => {
                let reason = format!(
                    "accountSubscribe acknowledgement timed out for {key} after {} seconds",
                    ACCOUNT_SUBSCRIBE_TIMEOUT.as_secs()
                );
                let _ = ready_tx.send(Err(reason));
            }
        }
    });

    match ready_rx.await {
        Ok(Ok(())) => Ok(AccountSubscriptionTask {
            cancel: cancel_tx,
            join: task,
        }),
        Ok(Err(reason)) => {
            task.abort();
            Err(reason)
        }
        Err(_) => {
            task.abort();
            Err(format!(
                "account subscription task exited before acknowledgement for {key}"
            ))
        }
    }
}

/// Starts a program-log subscription. Returns the startup error to the caller
/// but never feeds `failure_tx`: log telemetry must not tear down the account
/// feed, and a full consumer queue silently drops log events.
async fn start_logs_subscription(
    client: Arc<PubsubClient>,
    program: Pubkey,
    event_tx: Sender<ArbResult<FeedEvent>>,
    tasks: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<(), String> {
    let (ready_tx, ready_rx) = oneshot::channel();
    let task = tokio::task::spawn_local(async move {
        let config = RpcTransactionLogsConfig {
            commitment: Some(CommitmentConfig::confirmed()),
        };
        let filter = RpcTransactionLogsFilter::Mentions(vec![program.to_string()]);
        match client.logs_subscribe(filter, config).await {
            Ok((mut notifications, _unsubscribe)) => {
                let _ = ready_tx.send(Ok(()));
                while let Some(notification) = notifications.next().await {
                    let event = Ok(FeedEvent::ProgramLogs {
                        program,
                        slot: notification.context.slot,
                        signature: notification.value.signature,
                        failed: notification.value.err.is_some(),
                    });
                    if event_tx.try_send(event).is_err() {
                        break;
                    }
                }
            }
            Err(err) => {
                let _ = ready_tx.send(Err(format!("logsSubscribe failed for {program}: {err}")));
            }
        }
    });
    tasks.push(task);

    ready_rx
        .await
        .map_err(|_| "logs subscription task exited before acknowledgement".to_string())?
}

async fn start_slot_subscription(
    client: Arc<PubsubClient>,
    event_tx: Sender<ArbResult<FeedEvent>>,
    failure_tx: tokio_mpsc::Sender<String>,
    tasks: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<(), String> {
    let (ready_tx, ready_rx) = oneshot::channel();
    let task = tokio::task::spawn_local(async move {
        match client.slot_subscribe().await {
            Ok((mut notifications, _unsubscribe)) => {
                let _ = ready_tx.send(Ok(()));
                while let Some(notification) = notifications.next().await {
                    if event_tx
                        .try_send(Ok(FeedEvent::Slot {
                            slot: notification.slot,
                        }))
                        .is_err()
                    {
                        let _ = failure_tx
                            .send("WebSocket consumer queue overflowed on slot heartbeat".into())
                            .await;
                        return;
                    }
                }
                let _ = failure_tx.send("slotSubscribe stream ended".into()).await;
            }
            Err(err) => {
                let reason = format!("slotSubscribe failed: {err}");
                let _ = ready_tx.send(Err(reason.clone()));
                let _ = failure_tx.send(reason).await;
            }
        }
    });
    tasks.push(task);

    ready_rx
        .await
        .map_err(|_| "slot subscription task exited before acknowledgement".to_string())?
}

fn map_account_update(
    pubkey: Pubkey,
    slot: u64,
    account: UiAccount,
    provider: &ProviderId,
    write_version: u64,
) -> ArbResult<AccountUpdate> {
    let owner = Pubkey::from_str(&account.owner)
        .map_err(|err| transport_error(format!("invalid owner for account {pubkey}: {err}")))?;
    let data = account.data.decode().ok_or_else(|| {
        transport_error(format!(
            "accountSubscribe returned non-binary data for {pubkey}"
        ))
    })?;
    Ok(AccountUpdate {
        pubkey,
        owner,
        data: Arc::from(data),
        slot,
        write_version,
        provider: provider.clone(),
        received_at_ns: arb_types::now_unix_ns(),
    })
}

fn provider_name(endpoint: &str) -> String {
    let without_query = endpoint
        .split('?')
        .next()
        .unwrap_or(endpoint)
        .split('#')
        .next()
        .unwrap_or(endpoint);
    let authority = without_query
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(without_query)
        .split('/')
        .next()
        .unwrap_or("unknown");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    format!("ws:{host}")
}

fn redact_url(url: &str) -> String {
    let without_query = url
        .split('?')
        .next()
        .unwrap_or(url)
        .split('#')
        .next()
        .unwrap_or(url);
    let (scheme, rest) = without_query
        .split_once("://")
        .unwrap_or(("wss", without_query));
    let authority = rest.split('/').next().unwrap_or("unknown");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    format!("{scheme}://{host}")
}

fn send_control_event(event_tx: &Sender<ArbResult<FeedEvent>>, event: FeedEvent) -> bool {
    // Connection state transitions must never be silently dropped when the
    // bounded account-update queue is busy. Backpressure here is intentional:
    // the consumer must observe Disconnected/Connected before quoting resumes.
    let mut message = Ok(event);
    loop {
        match event_tx.send_timeout(message, Duration::from_secs(1)) {
            Ok(()) => return true,
            Err(crossbeam_channel::SendTimeoutError::Timeout(returned)) => {
                message = returned;
            }
            Err(crossbeam_channel::SendTimeoutError::Disconnected(_)) => return false,
        }
    }
}

/// Coalesce account events without crossing a connection-state transition.
/// Slot heartbeats are liveness-only, so only the newest heartbeat in each
/// segment is retained; every account update remains present and ordered.
fn coalesce_events(events: Vec<FeedEvent>) -> Vec<FeedEvent> {
    fn flush_segment(
        accounts: &mut Vec<AccountUpdate>,
        latest_slot: &mut Option<u64>,
        output: &mut Vec<FeedEvent>,
    ) {
        if !accounts.is_empty() {
            output.push(FeedEvent::AccountBatch(std::mem::take(accounts)));
        }
        if let Some(slot) = latest_slot.take() {
            output.push(FeedEvent::Slot { slot });
        }
    }

    let mut output = Vec::with_capacity(events.len());
    let mut accounts = Vec::new();
    let mut latest_slot = None;

    for event in events {
        match event {
            FeedEvent::Account(update) => accounts.push(update),
            FeedEvent::AccountBatch(mut updates) => accounts.append(&mut updates),
            FeedEvent::Slot { slot } => latest_slot = Some(slot),
            control @ FeedEvent::Connected { .. } | control @ FeedEvent::Disconnected { .. } => {
                flush_segment(&mut accounts, &mut latest_slot, &mut output);
                output.push(control);
            }
            telemetry @ FeedEvent::ProgramLogs { .. } => {
                flush_segment(&mut accounts, &mut latest_slot, &mut output);
                output.push(telemetry);
            }
        }
    }

    flush_segment(&mut accounts, &mut latest_slot, &mut output);
    output
}

fn transport_error(message: impl Into<String>) -> ArbError {
    ArbError::Provider(ProviderError::Transport(message.into()))
}

#[cfg(test)]
mod batch_tests {
    use super::*;

    #[test]
    fn provider_session_closes_are_session_level_failures() {
        assert!(is_session_level_failure(
            "accountSubscribe failed for 9nNqcRJENNxY4cNCVdkB6KnQhbNfjbK59soHstX73ooR: \
             connection closed ((channel closed)"
        ));
        assert!(is_session_level_failure(
            "9nNqcRJENNxY4cNCVdkB6KnQhbNfjbK59soHstX73ooR: accountSubscribe stream ended \
             (channel closed)"
        ));
        assert!(is_session_level_failure(
            "accountSubscribe acknowledgement timed out for 9nNqcRJENNxY4cNCVdkB6KnQhbNfjbK59soHstX73ooR after 15 seconds"
        ));
        assert!(is_session_level_failure(
            "slotSubscribe failed: connection closed"
        ));
    }

    #[test]
    fn session_reconnect_retains_every_requested_subscription_intent() {
        let first_acknowledged = Pubkey::new_unique();
        let timed_out = Pubkey::new_unique();
        let not_yet_sent = Pubkey::new_unique();
        let requested = [first_acknowledged, timed_out, not_yet_sent];
        let mut subscribed = BTreeSet::from([Pubkey::new_unique()]);

        retain_subscription_intent(&requested, &mut subscribed);

        assert!(requested.iter().all(|key| subscribed.contains(key)));
        assert_eq!(subscribed.len(), 4);
    }

    #[test]
    fn subscription_concurrency_and_pacing_are_bounded_and_configurable() {
        assert_eq!(configured_account_subscribe_concurrency(None), 8);
        assert_eq!(configured_account_subscribe_concurrency(Some("1")), 1);
        assert_eq!(configured_account_subscribe_concurrency(Some("99")), 32);
        assert_eq!(configured_account_subscribe_concurrency(Some("invalid")), 8);
        assert_eq!(configured_account_subscribe_concurrency(Some("0")), 1);

        assert_eq!(configured_account_subscribe_pacing_ms(None), 25);
        assert_eq!(configured_account_subscribe_pacing_ms(Some("250")), 250);
        assert_eq!(configured_account_subscribe_pacing_ms(Some("9000")), 5_000);
        assert_eq!(configured_account_subscribe_pacing_ms(Some("invalid")), 25);
        assert!((1..=MAX_ACCOUNT_SUBSCRIBE_CONCURRENCY).contains(&account_subscribe_concurrency()));
        assert!(account_subscribe_pacing_ms() <= 5_000);
    }

    #[test]
    fn per_account_rejections_are_not_session_level() {
        assert!(!is_session_level_failure(
            "acct: invalid pubkey base58 length"
        ));
        assert!(!is_session_level_failure(
            "timed out waiting for accountSubscribe acknowledgements"
        ));
    }

    fn update(slot: u64, write_version: u64, key: u8) -> AccountUpdate {
        AccountUpdate {
            pubkey: Pubkey::new_from_array([key; 32]),
            owner: Pubkey::default(),
            data: Arc::from(vec![key].into_boxed_slice()),
            slot,
            write_version,
            provider: ProviderId::new("batch-test"),
            received_at_ns: arb_types::UnixTimestampNs(write_version),
        }
    }

    #[test]
    fn subscription_request_deduplicates_keys_and_excludes_existing_subscriptions() {
        let existing = [Pubkey::new_from_array([1; 32])].into_iter().collect();
        let duplicate = Pubkey::new_from_array([2; 32]);
        let requested = [
            Pubkey::new_from_array([1; 32]),
            duplicate,
            duplicate,
            Pubkey::new_from_array([3; 32]),
            duplicate,
        ];

        assert_eq!(
            fresh_unique_subscription_keys(&existing, &requested),
            vec![duplicate, Pubkey::new_from_array([3; 32])]
        );
    }

    #[test]
    fn coalescing_preserves_every_account_update_and_order() {
        let first = update(10, 1, 1);
        let second = update(11, 2, 2);
        let third = update(12, 3, 1);

        let events = coalesce_events(vec![
            FeedEvent::Account(first.clone()),
            FeedEvent::Slot { slot: 12 },
            FeedEvent::Account(second.clone()),
            FeedEvent::Account(third.clone()),
            FeedEvent::Slot { slot: 14 },
        ]);

        assert_eq!(events.len(), 2);
        match &events[0] {
            FeedEvent::AccountBatch(batch) => {
                assert_eq!(batch.len(), 3);
                assert_eq!(batch[0].pubkey, first.pubkey);
                assert_eq!(batch[1].pubkey, second.pubkey);
                assert_eq!(batch[2].pubkey, third.pubkey);
            }
            other => panic!("expected account batch, got {other:?}"),
        }
        assert!(matches!(events[1], FeedEvent::Slot { slot: 14 }));
    }

    #[test]
    fn connection_transitions_are_hard_batch_barriers() {
        let before = update(10, 1, 1);
        let after_disconnect = update(12, 2, 2);
        let after_reconnect = update(13, 3, 3);

        let events = coalesce_events(vec![
            FeedEvent::Account(before.clone()),
            FeedEvent::Disconnected {
                provider: "ws:one".into(),
                reason: "socket lost".into(),
            },
            FeedEvent::Account(after_disconnect.clone()),
            FeedEvent::Connected {
                provider: "ws:two".into(),
            },
            FeedEvent::Account(after_reconnect.clone()),
        ]);

        assert_eq!(events.len(), 5);
        match &events[0] {
            FeedEvent::AccountBatch(batch) => {
                assert_eq!(batch.len(), 1);
                assert_eq!(batch[0].pubkey, before.pubkey);
            }
            other => panic!("expected pre-disconnect batch, got {other:?}"),
        }
        assert!(matches!(events[1], FeedEvent::Disconnected { .. }));
        match &events[2] {
            FeedEvent::AccountBatch(batch) => {
                assert_eq!(batch.len(), 1);
                assert_eq!(batch[0].pubkey, after_disconnect.pubkey);
            }
            other => panic!("expected disconnected-session batch, got {other:?}"),
        }
        assert!(matches!(events[3], FeedEvent::Connected { .. }));
        match &events[4] {
            FeedEvent::AccountBatch(batch) => {
                assert_eq!(batch.len(), 1);
                assert_eq!(batch[0].pubkey, after_reconnect.pubkey);
            }
            other => panic!("expected post-reconnect batch, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod url_redaction_tests {
    use super::{provider_name, redact_url};

    #[test]
    fn websocket_logs_keep_only_the_host() {
        let url = "wss://user:password@stream.example/v2/path-secret?api-key=query-secret#fragment-secret";
        let redacted = redact_url(url);
        assert_eq!(redacted, "wss://stream.example");
        assert!(!redacted.contains("password"));
        assert!(!redacted.contains("path-secret"));
        assert!(!redacted.contains("query-secret"));
        assert_eq!(provider_name(url), "ws:stream.example");
    }
}

#[cfg(test)]
mod pending_subscription_ack_tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn account_subscription_ack_can_be_polled_without_waiting() {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let key = Pubkey::new_unique();
        let request = PendingAccountSubscription {
            keys: vec![key],
            ack_rx,
        };

        assert_eq!(request.keys(), &[key]);
        assert!(matches!(request.try_result(), Ok(None)));

        ack_tx.send(Ok(())).unwrap();
        assert!(matches!(request.try_result(), Ok(Some(Ok(())))));
    }

    #[test]
    fn account_subscription_rejection_is_reported_by_polling() {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let request = PendingAccountSubscription {
            keys: vec![Pubkey::new_unique()],
            ack_rx,
        };

        ack_tx
            .send(Err("accountSubscribe rejected".to_string()))
            .unwrap();
        assert!(matches!(
            request.try_result(),
            Ok(Some(Err(reason))) if reason == "accountSubscribe rejected"
        ));
    }
}
