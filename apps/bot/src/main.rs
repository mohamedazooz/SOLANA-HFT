//! Production entry point: config-driven arbitrage engine over blocking RPC
//! transports. The binary owns only I/O and process lifecycle; every protocol,
//! math, risk, and execution decision lives in the library crates (AGENTS.md).
//!
//! Safety posture (docs/09): the process starts in the configured app mode,
//! loads signing material only when the policy explicitly allows live
//! submission, simulates before every submission, and engages the kill switch
//! after repeated consecutive failures instead of retrying blindly.

use arb_config::{Cluster, Config, SignerBackend};
use arb_damm_v2::DammV2Adapter;
use arb_errors::{ArbError, ArbResult, ConfigError, DecodeError, ProviderError, StateError};
use arb_executor::engine::{CycleReport, Engine};
use arb_executor::landing::{LandingStatus, LandingStatusSource, LandingTracker, SubmissionRef};
mod realized_pnl_ledger;
mod submission_journal;
mod transaction_reconciliation;
use arb_executor::metrics::Metrics;
use arb_executor::priority_fee::PriorityFeeSource;
use arb_executor::{
    BlockhashContext, BlockhashSource, ExecutionOutcome, ExecutionPolicy, Executor,
    JitoBundleDispatcher, LandingDecision, SimulationReport, Simulator, SubmissionIntentSink,
    Submitter,
};
use arb_ingestion::{
    AccountUpdate, DataFeedProvider, DedupTracker, FeedEvent, IngestionPipeline,
    SolanaWebSocketProvider,
};
use arb_kamino_klend::KaminoKlendAdapter;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_protocol_interface::MultiDexRouter;
use arb_provider::{AccountFetcher, ProviderRegistry};
use arb_raydium::{RaydiumClmmAdapter, RaydiumCpmmAdapter};
use arb_state::reconcile::reconcile;
use arb_state::AccountStore;
use arb_strategy::risk::{KillSwitch, RiskLedger, TRADE_WINDOW_MS};
use arb_strategy::ArbLoop;
use arb_tx::{keypair_v1_from_bytes, FlashArbAccounts, KeypairSignerTrait, KeypairV1, SealedV1};
use arb_types::{AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotRejection, WriteVersion};
use clap::Parser;
use realized_pnl_ledger::{RealizedPnlLedger, RealizedPnlRecord};
use serde_json::{json, Value};
use solana_client::rpc_client::RpcClient;
use solana_pubkey::Pubkey;
use solana_sdk::commitment_config::CommitmentConfig;
use solana_sdk::signature::Signature;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use submission_journal::{JournalOutcome, PendingRef, PendingSubmission, SubmissionJournal};
use tracing::{debug, error, info, warn};
use transaction_reconciliation::reconcile_finalized_transaction;

#[derive(Debug, Parser)]
#[command(name = "bot", about = "Solana HFT flash-loan arbitrage engine")]
struct Args {
    /// Path to the JSON configuration file. Defaults to the built-in safe
    /// read-only configuration; environment overrides apply on top.
    #[arg(long, value_name = "PATH")]
    config: Option<String>,

    /// Maximum time to wait for the next WebSocket event, in milliseconds.
    #[arg(long, default_value_t = 1_000)]
    poll_ms: u64,

    /// Run exactly one engine cycle and exit.
    #[arg(long)]
    once: bool,

    /// Stop after this many engine cycles.
    #[arg(long, value_name = "N")]
    max_cycles: Option<u64>,

    /// Probe every configured HTTP RPC endpoint with a read-only
    /// `getEpochInfo` call, print the result, and exit without starting the
    /// engine. Loads no signing material and submits nothing.
    #[arg(long)]
    probe_rpc: bool,

    /// Engage the kill switch and exit after this many consecutive cycles
    /// that failed at the process level.
    #[arg(long, default_value_t = 10)]
    max_consecutive_failures: u32,
}

/// Clock sysvar payload (`solana_sdk::clock::Clock`, borsh): slot@0,
/// epoch_start_timestamp@8, epoch@16, leader_schedule_epoch@24,
/// unix_timestamp@32. Only `epoch` (offset 16) and `unix_timestamp` (offset
/// 32) are consumed; the head slot for staleness accounting comes from the
/// RPC context (current confirmed tip), never from the sysvar payload itself.
const CLOCK_SYSVAR_MIN_LEN: usize = 40;

/// Minimum spacing between landing-status polls. Jito documents a default
/// block-engine rate limit of one request per second per IP per region, so
/// polling faster than this risks 429s that would stall the landing EWMA.
const LANDING_POLL_INTERVAL_MS: u64 = 1_000;

/// Maximum direct-RPC signature polls per tick. Jito bundle correlation is
/// separately limited to one request per tick to respect its default IP rate limit.
const MAX_LANDING_POLLS_PER_TICK: usize = 4;

/// Maximum number of WebSocket notifications processed before one engine cycle.
const MAX_FEED_EVENTS_PER_TICK: usize = 256;

struct Bot {
    fetcher: FailoverRpcFetcher,
    finalized_fetcher: RpcFetcher,

    feed: SolanaWebSocketProvider,
    store: Arc<AccountStore>,
    engine: Engine,
    dedup: DedupTracker,
    pipeline: IngestionPipeline,
    risk: arb_config::RiskConfig,
    loops: Vec<ArbLoop>,
    tracked_keys: Vec<Pubkey>,
    write_version_counter: AtomicU64,
    kill_switch: KillSwitch,
    poll: Duration,
    max_consecutive_failures: u32,
    landing_source: RpcLandingStatusSource,
    landing_tracker: Arc<LandingTracker>,
    metrics: Arc<Metrics>,
    pending: Vec<PendingSubmission>,
    submission_journal: Arc<Mutex<SubmissionJournal>>,
    realized_pnl_ledger: RealizedPnlLedger,
    risk_ledger: Arc<RiskLedger>,
    wallet: Pubkey,
    jito_tip_accounts: Vec<String>,
    last_pending_poll_ms: u64,
    cycles_since_reconcile: u64,
    account_refresh_period: Option<Duration>,
    last_account_refresh: Instant,
}

/// Loads the ignored local .env file before config resolution. Existing
/// process environment variables always win over file values.
fn load_dotenv_file() -> std::io::Result<()> {
    let raw = match std::fs::read_to_string(".env") {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };

    for (index, line) in raw.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let (key, raw_value) = line.split_once('=').ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(".env line {} is missing '='", index + 1),
            )
        })?;
        let key = key.trim();
        if key.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(".env line {} has an empty key", index + 1),
            ));
        }
        if std::env::var_os(key).is_some() {
            continue;
        }

        let value = raw_value.trim();
        let value = if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            value[1..value.len() - 1].to_string()
        } else {
            value
                .split_once(" #")
                .map(|(value, _)| value.trim_end().to_string())
                .unwrap_or_else(|| value.to_string())
        };
        std::env::set_var(key, value);
    }
    Ok(())
}

fn main() {
    if let Err(err) = load_dotenv_file() {
        eprintln!("failed to load local .env: {err}");
        std::process::exit(2);
    }
    let args = Args::parse();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();

    let code = match run(&args) {
        Ok(code) => code,
        Err(err) => {
            error!("fatal: {err:#}");
            1
        }
    };
    std::process::exit(code);
}

fn run(args: &Args) -> ArbResult<i32> {
    let config = Config::load_or_default(args.config.as_deref())?;
    let risk = config.risk.clone();
    let strategy = config.strategy.clone();
    let app_mode = config.app_mode;
    let policy = ExecutionPolicy {
        app_mode,
        enable_live_submit: config.enable_live_submit,
    };

    if args.probe_rpc {
        probe_rpc_endpoints(&rpc_pool(&config)?, probe_timeout_from_env());
        return Ok(0);
    }

    if strategy.loops.is_empty() {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "strategy.loops",
            reason: "no arbitrage loops configured".into(),
        }));
    }

    let rpc_urls = rpc_pool(&config)?;
    let rpc_url = rpc_urls[0].clone();
    let landing = policy.decide();
    if landing == LandingDecision::LiveSubmit {
        // Live submission is a fully environment-driven policy decision:
        // APP_MODE=canary|production AND ENABLE_LIVE_SUBMIT=true AND a valid
        // signer configuration, all validated by `Config::validate` and
        // `ExecutionPolicy::decide`. No hidden hard block remains here.
        // Every submission stays gated by the kill switch, risk admission,
        // blockhash-margin checks, simulation, and the submission journal.
        warn!(
            cluster = ?config.cluster,
            app_mode = ?app_mode,
            signer = ?config.signer_backend,
            "LIVE SUBMISSION ENABLED BY CONFIGURATION: real funds are at risk; every submission remains gated by the kill switch, risk admission, and the submission journal"
        );
    }
    info!(
        cluster = ?config.cluster,
        app_mode = ?app_mode,
        rpc = %redacted_url(&rpc_url),
        loops = strategy.loops.len(),
        landing = ?landing,
        "starting bot"
    );

    let mut rpc_urls = vec![rpc_url.clone()];
    for url in &config.rpc_http_fallback_urls {
        if !rpc_urls.contains(url) {
            rpc_urls.push(url.clone());
        }
    }
    let account_fetchers: Vec<Box<dyn AccountFetcher>> = rpc_urls
        .iter()
        .map(|url| {
            Box::new(RpcFetcher {
                rpc: new_rpc(url),
                provider: rpc_provider_id(url),
                commitment: CommitmentConfig::confirmed(),
            }) as Box<dyn AccountFetcher>
        })
        .collect();
    let fetcher = FailoverRpcFetcher::new(account_fetchers)?;
    info!(
        account_rpc_providers = rpc_urls.len(),
        execution_rpc = %redacted_url(&rpc_url),
        "HTTP RPC provider pool configured (WebSocket capture remains independent)"
    );
    probe_rpc_endpoints(&rpc_urls[..1], STARTUP_PROBE_TIMEOUT);
    let finalized_fetcher = RpcFetcher {
        rpc: new_rpc_with_commitment(&rpc_url, CommitmentConfig::finalized()),
        provider: ProviderId::new("rpc-finalized"),
        commitment: CommitmentConfig::finalized(),
    };
    let metrics = Arc::new(Metrics::new());
    let risk_ledger = Arc::new(RiskLedger::new(now_ms()));

    let mut ws_endpoints: Vec<String> = config.ws_url.clone().into_iter().collect();
    ws_endpoints.extend(config.ws_fallback_urls.iter().cloned());
    if ws_endpoints.is_empty() {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "WS_URL",
            reason: "required: configure one primary WebSocket endpoint".into(),
        }));
    }
    let feed = SolanaWebSocketProvider::connect(ws_endpoints)?;

    let keypair = if landing == LandingDecision::LiveSubmit {
        let path = config
            .keypair_path
            .as_deref()
            .ok_or(ArbError::Config(ConfigError::LiveModeIncomplete))?;
        let keypair = load_keypair(path)?;
        let keypair_pubkey = Pubkey::new_from_array(keypair.pubkey().to_bytes());
        if let Some(wallet) = config.wallet_pubkey {
            if wallet != keypair_pubkey {
                return Err(ArbError::Config(ConfigError::InvalidValue {
                    field: "wallet_pubkey",
                    reason: format!("does not match loaded keypair {keypair_pubkey}"),
                }));
            }
        }
        info!(wallet = %keypair_pubkey, "signing material loaded");
        Some(keypair)
    } else {
        if matches!(config.signer_backend, SignerBackend::FileKeypair) {
            warn!("signer backend configured but policy is simulate-only; keys stay unloaded");
        }
        None
    };

    let wallet = keypair
        .as_ref()
        .map(|k| Pubkey::new_from_array(k.pubkey().to_bytes()))
        .or(config.wallet_pubkey)
        .ok_or_else(|| {
            ArbError::Config(ConfigError::InvalidValue {
                field: "wallet_pubkey",
                reason: "required: simulation exercises real token accounts".into(),
            })
        })?;

    let journal_path = std::env::var("HFT_SUBMISSION_JOURNAL")
        .unwrap_or_else(|_| "data/submission-journal.json".to_string());
    let submission_journal = Arc::new(Mutex::new(
        SubmissionJournal::open(&journal_path).map_err(ArbError::Executor)?,
    ));
    let submission_intent_sink: Arc<dyn SubmissionIntentSink> =
        Arc::new(DurableSubmissionObserver {
            journal: Arc::clone(&submission_journal),
            risk_ledger: Arc::clone(&risk_ledger),
            wallet: wallet.to_string(),
            raw_per_lamport: strategy.loan_mint_raw_per_lamport,
            tip_accounts: config
                .jito
                .tip_accounts
                .iter()
                .map(ToString::to_string)
                .collect(),
        });

    let submitter: Option<Box<dyn Submitter>> = keypair.map(|keypair| {
        Box::new(KeypairSubmitter {
            rpc_url: rpc_url.clone(),
            keypair,
        }) as Box<dyn Submitter>
    });
    let simulator = Box::new(RpcSimulator {
        rpc_url: rpc_url.clone(),
    });
    let blockhash_source = RpcBlockhashSource {
        rpc: new_rpc(&rpc_url),
    };

    let kill_switch = KillSwitch::new();
    let mut executor = Executor::new(policy, simulator, submitter, kill_switch.clone_handle())
        .with_submission_intent_sink(submission_intent_sink);
    if config.jito.bundle_enabled {
        info!(
            block_engine = %config.jito.block_engine_url,
            tip_accounts = config.jito.tip_accounts.len(),
            "jito bundle dispatch enabled"
        );
        let mut dispatcher = JitoBundleDispatcher::new(config.jito.block_engine_url.clone());
        if let (Some(url), Some(uuid)) = (&config.jito.dbi_url, &config.jito.dbi_auth_uuid) {
            info!(dbi_endpoint = %redacted_url(url), "BAM DBI large-v1 bundle route configured");
            dispatcher = dispatcher.with_dbi(url.clone(), uuid.expose_secret().to_owned());
        }
        executor = executor.with_bundle_dispatcher(Box::new(dispatcher));
    }

    let dex_router = build_dex_router(
        risk.max_slot_skew,
        config.meteora.quote_bin_arrays_take,
        risk.max_bin_arrays_per_swap,
        config.cluster,
        config.damm.program_id,
    )?;
    let feed_programs: Vec<Pubkey> = dex_router
        .adapters()
        .iter()
        .map(|adapter| adapter.program_id())
        .collect();
    let dex: Arc<dyn arb_protocol_interface::DexAdapter> = Arc::new(dex_router);
    let flash: Arc<dyn arb_protocol_interface::FlashLoanSource> = Arc::new(
        KaminoKlendAdapter::new(config.kamino.program_id, risk.max_slot_skew),
    );
    let store = Arc::new(AccountStore::new());
    let mut engine_strategy = strategy.clone();
    let engine_tip_accounts = if config.jito.bundle_enabled {
        config.jito.tip_accounts.clone()
    } else {
        // A Jito tip transfer without the bundle auction is an unnecessary SOL
        // payment. Keep direct-RPC v1 submission free of Jito-only tip logic.
        engine_strategy.jito_tip_profit_bps = None;
        Vec::new()
    };
    let landing_tracker = Arc::new(LandingTracker::new(
        config.strategy.landing_ewma_alpha_bps,
        config.strategy.landing_min_samples,
    ));
    let engine = Engine::new(
        Arc::clone(&dex),
        Arc::clone(&flash),
        Arc::clone(&store),
        risk.clone(),
        engine_strategy,
        executor,
        engine_tip_accounts,
    )
    .with_priority_fee_source(Arc::new(RpcPriorityFeeSource {
        rpc_url: rpc_url.clone(),
        refresh_ms: config.strategy.priority_fee_refresh_ms,
        cache: std::sync::Mutex::new(None),
    }) as Arc<dyn PriorityFeeSource>)
    .with_risk_ledger(Arc::clone(&risk_ledger))
    .with_landing_tracker(Arc::clone(&landing_tracker));

    let landing_source = RpcLandingStatusSource {
        rpc_url: rpc_url.clone(),
        bundle_engine_url: if config.jito.bundle_enabled {
            Some(config.jito.block_engine_url.clone())
        } else {
            None
        },
    };
    if let Some(bind) = &config.strategy.metrics_bind {
        spawn_metrics_server(bind, Arc::clone(&metrics))?;
        info!(bind = %bind, "metrics endpoint enabled");
    }

    let loops: Vec<ArbLoop> = strategy
        .loops
        .iter()
        .map(|spec| ArbLoop {
            flash_reserve: spec.flash_reserve,
            loan_mint: spec.loan_mint,
            pool_a: spec.pool_a,
            pool_b: spec.pool_b,
        })
        .collect();

    let mut tracked_keys: Vec<Pubkey> = Vec::new();
    for loop_def in &loops {
        for key in [
            loop_def.flash_reserve,
            loop_def.loan_mint,
            loop_def.pool_a,
            loop_def.pool_b,
        ] {
            if !tracked_keys.contains(&key) {
                tracked_keys.push(key);
            }
        }
    }

    let pnl_path = std::env::var("HFT_REALIZED_PNL_LEDGER")
        .unwrap_or_else(|_| "data/realized-pnl-ledger.json".to_string());
    let realized_pnl_ledger = RealizedPnlLedger::open(&pnl_path).map_err(ArbError::Executor)?;
    // Rehydrate today's risk total from the durable, signature-keyed ledger.
    let today = now_ms() / 86_400_000;
    let mut realized_records = realized_pnl_ledger.records();
    realized_records.sort_by_key(|record| record.block_time_ms);
    for record in realized_records
        .into_iter()
        .filter(|record| record.block_time_ms / 86_400_000 == today)
    {
        risk_ledger.record_realized_pnl(record.block_time_ms, record.realized_pnl_lamports);
    }
    let all_journal_records = submission_journal
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .pending();
    let now = now_ms();
    let mut recent_submission_times: Vec<u64> = all_journal_records
        .iter()
        .map(|item| item.submitted_at_ms)
        .filter(|timestamp| *timestamp >= now.saturating_sub(TRADE_WINDOW_MS))
        .collect();
    recent_submission_times.sort_unstable();
    for timestamp in recent_submission_times {
        risk_ledger.record_trade(timestamp);
    }
    let _ = risk_ledger.trades_in_window(now, TRADE_WINDOW_MS);
    let recovered_pending: Vec<_> = all_journal_records
        .into_iter()
        .filter(|item| !item.reconciled)
        .collect();
    info!(journal = %journal_path, pnl_ledger = %pnl_path, recovered = recovered_pending.len(),
        "durable submission and realized-PnL ledgers loaded; unresolved records restored");

    let mut bot = Bot {
        fetcher,
        finalized_fetcher,
        feed,
        store,
        engine,
        dedup: DedupTracker::new(),
        pipeline: IngestionPipeline::new(16_384),
        risk,
        loops,
        tracked_keys,
        write_version_counter: AtomicU64::new(0),
        kill_switch,
        poll: Duration::from_millis(args.poll_ms),
        max_consecutive_failures: args.max_consecutive_failures,
        landing_source,
        landing_tracker,
        metrics,
        pending: recovered_pending,
        submission_journal,
        realized_pnl_ledger,
        risk_ledger,
        wallet,
        jito_tip_accounts: config
            .jito
            .tip_accounts
            .iter()
            .map(ToString::to_string)
            .collect(),
        last_pending_poll_ms: 0,
        cycles_since_reconcile: 0,
        account_refresh_period: match config.strategy.account_refresh_secs {
            0 => None,
            secs => Some(Duration::from_secs(secs)),
        },
        last_account_refresh: Instant::now(),
    };

    let cycle_limit = if args.once { Some(1) } else { args.max_cycles };
    if cycle_limit == Some(0) {
        return Ok(0);
    }

    // Subscribe before the initial snapshot. accountSubscribe emits an initial
    // account value, while the HTTP snapshot closes the bootstrap race.
    bot.feed.subscribe(&bot.tracked_keys)?;
    info!(
        accounts = bot.tracked_keys.len(),
        websocket = %bot.feed.describe(),
        "live account subscriptions installed"
    );
    bot.feed.subscribe_logs(&feed_programs)?;
    info!(
        programs = feed_programs.len(),
        "live program log telemetry subscriptions installed"
    );

    // The feed is already connected and the base accounts are subscribed;
    // unchanged accounts remain valid as long as this health flag stays up.
    bot.store.set_live_feed_active(true);
    let mut consecutive_failures: u32 = 0;
    let mut cycles: u64 = 1;
    let initial_had_error = match bot.run_cycle(&blockhash_source, &wallet, true) {
        Ok(had_error) => had_error,
        Err(err) => {
            bot.kill_switch.engage("initial bootstrap cycle failed");
            error!(error = %err, "initial bootstrap failed");
            return Ok(1);
        }
    };
    if record_cycle_outcome(
        &bot,
        cycles,
        initial_had_error,
        &mut consecutive_failures,
        bot.max_consecutive_failures,
    ) {
        return Ok(1);
    }
    if cycle_limit.is_some_and(|limit| cycles >= limit) {
        info!(cycles, "cycle limit reached; exiting");
        return Ok(0);
    }

    let mut has_current_snapshot = true;
    loop {
        if let Some(limit) = cycle_limit {
            if cycles >= limit {
                info!(cycles, "cycle limit reached; exiting");
                return Ok(0);
            }
        }
        if bot.kill_switch.is_engaged() {
            error!("kill switch engaged; exiting");
            return Ok(1);
        }

        bot.poll_pending();

        let events = match bot.feed.next_events(bot.poll, MAX_FEED_EVENTS_PER_TICK) {
            Ok(events) => events,
            Err(err) => {
                bot.store
                    .mark_uncertain_external(format!("feed event channel failed: {err}"));
                bot.kill_switch.engage("WebSocket event channel failed");
                error!(error = %err, "cannot safely continue without feed events");
                return Ok(1);
            }
        };

        if events.is_empty() {
            if !bot.feed.is_healthy() && has_current_snapshot {
                bot.store.mark_uncertain_external(
                    "WebSocket disconnected without a queued notification",
                );
                has_current_snapshot = false;
            }
            continue;
        }

        // A reconnect may already have happened by the time this queue is drained.
        // Never evaluate a pre-disconnect account batch just because the feed's
        // current health flag has returned to healthy; the following Connected
        // event will rebuild a coherent snapshot before quoting resumes.
        let disconnect_after: Vec<bool> = (0..events.len())
            .map(|index| has_disconnect_after(&events, index))
            .collect();

        for (index, event) in events.into_iter().enumerate() {
            match event {
                FeedEvent::Disconnected { provider, reason } => {
                    bot.store.mark_uncertain_external(format!(
                        "WebSocket disconnected from {provider}: {reason}"
                    ));
                    has_current_snapshot = false;
                    warn!(
                        provider = %provider,
                        reason = %reason,
                        "feed disconnected; trading paused until HTTP state rebuild completes"
                    );
                }
                FeedEvent::Connected { provider } => {
                    if disconnect_after[index] || !bot.feed.is_healthy() {
                        bot.store.mark_uncertain_external(
                            "ignoring reconnect event superseded by a later disconnect",
                        );
                        has_current_snapshot = false;
                        continue;
                    }
                    if has_current_snapshot {
                        debug!(provider = %provider, "WebSocket connection healthy");
                        continue;
                    }

                    info!(provider = %provider, "WebSocket reconnected; rebuilding tracked state");
                    match bot.rebuild_snapshot() {
                        Ok(()) => {
                            bot.store.set_live_feed_active(true);
                            has_current_snapshot = true;
                        }
                        Err(err) => {
                            bot.store.mark_uncertain_external(format!(
                                "HTTP state rebuild failed after WebSocket reconnect: {err}"
                            ));
                            consecutive_failures += 1;
                            error!(
                                provider = %provider,
                                error = %err,
                                consecutive = consecutive_failures,
                                "state rebuild failed; no quotes will be evaluated"
                            );
                            if consecutive_failures >= bot.max_consecutive_failures {
                                bot.kill_switch
                                    .engage("repeated WebSocket recovery failures");
                                return Ok(1);
                            }
                            continue;
                        }
                    }

                    if !bot.feed.is_healthy() {
                        bot.store.mark_uncertain_external(
                            "WebSocket disconnected during reconnect snapshot recovery",
                        );
                        has_current_snapshot = false;
                        continue;
                    }

                    cycles += 1;
                    match bot.run_cycle(&blockhash_source, &wallet, false) {
                        Ok(had_error) => {
                            if record_cycle_outcome(
                                &bot,
                                cycles,
                                had_error,
                                &mut consecutive_failures,
                                bot.max_consecutive_failures,
                            ) {
                                return Ok(1);
                            }
                        }
                        Err(err) => {
                            bot.kill_switch.engage("post-reconnect engine cycle failed");
                            error!(cycle = cycles, error = %err, "post-reconnect cycle failed");
                            return Ok(1);
                        }
                    }
                }
                FeedEvent::Account(update) => {
                    if disconnect_after[index] {
                        bot.store.mark_uncertain_external(
                            "discarding account update queued before WebSocket disconnect",
                        );
                        has_current_snapshot = false;
                        continue;
                    }
                    if process_account_updates(
                        &mut bot,
                        vec![update],
                        &blockhash_source,
                        &wallet,
                        &mut has_current_snapshot,
                        &mut cycles,
                        &mut consecutive_failures,
                    ) {
                        return Ok(1);
                    }
                }
                FeedEvent::AccountBatch(updates) => {
                    if disconnect_after[index] {
                        bot.store.mark_uncertain_external(
                            "discarding account batch queued before WebSocket disconnect",
                        );
                        has_current_snapshot = false;
                        continue;
                    }
                    if process_account_updates(
                        &mut bot,
                        updates,
                        &blockhash_source,
                        &wallet,
                        &mut has_current_snapshot,
                        &mut cycles,
                        &mut consecutive_failures,
                    ) {
                        return Ok(1);
                    }
                }
                FeedEvent::Slot { slot } => {
                    debug!(slot, "WebSocket slot heartbeat");
                }
                FeedEvent::ProgramLogs {
                    program,
                    slot,
                    signature,
                    failed,
                } => {
                    Metrics::inc(&bot.metrics.program_log_events);
                    debug!(
                        program = %program,
                        slot,
                        signature = %signature,
                        failed,
                        "program log activity"
                    );
                }
            }
        }
    }
}

/// Returns whether a disconnect barrier appears later in this already-drained
/// event sequence. Pre-barrier account data must be discarded because the
/// reconnect handler will rebuild a coherent snapshot.
fn has_disconnect_after(events: &[FeedEvent], index: usize) -> bool {
    events
        .iter()
        .skip(index.saturating_add(1))
        .any(|event| matches!(event, FeedEvent::Disconnected { .. }))
}

#[cfg(test)]
mod feed_batch_barrier_tests {
    use super::*;

    #[test]
    fn queued_disconnect_invalidates_earlier_account_batches_only() {
        let events = vec![
            FeedEvent::AccountBatch(Vec::new()),
            FeedEvent::Disconnected {
                provider: "ws".into(),
                reason: "reconnect".into(),
            },
            FeedEvent::Connected {
                provider: "ws".into(),
            },
            FeedEvent::AccountBatch(Vec::new()),
        ];

        assert!(has_disconnect_after(&events, 0));
        assert!(!has_disconnect_after(&events, 1));
        assert!(!has_disconnect_after(&events, 2));
        assert!(!has_disconnect_after(&events, 3));
    }
}
/// Apply every account update in an ordered feed batch, then execute at most
/// one expensive engine cycle for the batch. Snapshot recovery remains a hard
/// barrier: a failed rebuild leaves the state uncertain and prevents quoting.
fn process_account_updates(
    bot: &mut Bot,
    updates: Vec<AccountUpdate>,
    blockhash_source: &dyn BlockhashSource,
    wallet: &Pubkey,
    has_current_snapshot: &mut bool,
    cycles: &mut u64,
    consecutive_failures: &mut u32,
) -> bool {
    if updates.is_empty() {
        return false;
    }
    if !bot.feed.is_healthy() {
        bot.store
            .mark_uncertain_external("WebSocket health flag is down during account batch");
        *has_current_snapshot = false;
        return false;
    }
    if !*has_current_snapshot || bot.store.is_uncertain() {
        return false;
    }

    for update in updates {
        if !bot.feed.is_healthy() {
            bot.store
                .mark_uncertain_external("WebSocket disconnected while applying account batch");
            *has_current_snapshot = false;
            return false;
        }

        if let Err(err) = bot.pipeline.publish(update) {
            bot.store
                .mark_uncertain_external(format!("ingestion pipeline backpressure: {err}"));
            *has_current_snapshot = false;
            error!(
                error = %err,
                "ingestion pipeline rejected an account update; state is uncertain"
            );
            return false;
        }
    }

    let mut changed = false;
    for update in bot.pipeline.drain() {
        if !bot.feed.is_healthy() {
            bot.store
                .mark_uncertain_external("WebSocket disconnected while applying account batch");
            *has_current_snapshot = false;
            return false;
        }

        if !bot.dedup.accept_identical(&update) {
            continue;
        }

        if let Some(existing) = bot.store.get(&update.pubkey) {
            if update.slot < existing.slot.0 {
                let reason = format!(
                    "account {} regressed from slot {} to {}",
                    update.pubkey, existing.slot.0, update.slot
                );
                bot.store.mark_uncertain_external(reason.clone());
                *has_current_snapshot = false;
                warn!(reason = %reason, "account slot regression; rebuilding tracked state");

                match bot.rebuild_snapshot() {
                    Ok(()) => {
                        bot.store.set_live_feed_active(true);
                        *has_current_snapshot = true;
                        changed = true;
                        // The HTTP snapshot supersedes this regressed update.
                        continue;
                    }
                    Err(err) => {
                        *consecutive_failures = (*consecutive_failures).saturating_add(1);
                        error!(
                            error = %err,
                            consecutive = *consecutive_failures,
                            "account regression recovery failed; state remains uncertain"
                        );
                        if *consecutive_failures >= bot.max_consecutive_failures {
                            bot.kill_switch
                                .engage("repeated account regression recovery failures");
                            return true;
                        }
                        return false;
                    }
                }
            }
        }

        if let Err(err) = bot.store.apply(update) {
            if is_fatal_state_error(&err) {
                bot.kill_switch
                    .engage("account feed state integrity failure");
                error!(error = %err, "account feed state became unsafe");
                return true;
            }
            warn!(error = %err, "account update rejected");
            continue;
        }
        changed = true;
    }

    if !changed {
        return false;
    }

    let refresh_accounts = bot.account_refresh_due();
    *cycles = (*cycles).saturating_add(1);
    match bot.run_cycle(blockhash_source, wallet, refresh_accounts) {
        Ok(had_error) => record_cycle_outcome(
            bot,
            *cycles,
            had_error,
            consecutive_failures,
            bot.max_consecutive_failures,
        ),
        Err(err) => {
            bot.kill_switch
                .engage("WebSocket-batch engine cycle failed");
            error!(cycle = *cycles, error = %err, "WebSocket-batch engine cycle failed");
            true
        }
    }
}

fn record_cycle_outcome(
    bot: &Bot,
    cycle: u64,
    had_error: bool,
    consecutive_failures: &mut u32,
    max_consecutive_failures: u32,
) -> bool {
    if had_error {
        *consecutive_failures += 1;
        warn!(
            cycle,
            consecutive = *consecutive_failures,
            "cycle completed with errors"
        );
        if *consecutive_failures >= max_consecutive_failures {
            bot.kill_switch
                .engage("repeated consecutive cycle failures");
            error!("failure threshold reached; kill switch engaged");
            return true;
        }
    } else {
        *consecutive_failures = 0;
        debug!(cycle, "cycle clean");
    }
    false
}

impl Bot {
    /// Whether this WebSocket-driven cycle should also refetch every tracked
    /// account over HTTP. Keeps idle accounts from drifting behind
    /// WebSocket-updated ones when a period is configured.
    fn account_refresh_due(&mut self) -> bool {
        match self.account_refresh_period {
            Some(period) if self.last_account_refresh.elapsed() >= period => {
                self.last_account_refresh = Instant::now();
                true
            }
            _ => false,
        }
    }

    /// Refetch accounts in one same-context HTTP round so their slots
    /// realign, then the caller can retry a bundle that failed only because
    /// WebSocket-updated accounts ran ahead of HTTP-fetched ones.
    fn refresh_loop_keys(&self, keys: &[Pubkey]) -> ArbResult<()> {
        let fresh_version = self.write_version_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let started = Instant::now();
        let result = apply_fetch_round(&self.fetcher, &self.store, keys, fresh_version);
        Metrics::observe(&self.metrics.account_fetch_latency, started.elapsed());
        result.map(|_| ())
    }

    /// One engine cycle: clock, account fetch, key discovery, account
    /// derivation, blockhash, and one `run_once` per configured loop.
    /// Returns whether any loop errored. Transport failures are soft (counted
    /// by the caller against the failure threshold); state uncertainty and
    /// fork regressions are fatal and propagate as `Err`.
    fn run_cycle(
        &mut self,
        blockhash_source: &dyn BlockhashSource,
        wallet: &Pubkey,
        refresh_accounts: bool,
    ) -> ArbResult<bool> {
        Metrics::inc(&self.metrics.cycles);
        if !self.feed.is_healthy() {
            self.store
                .mark_uncertain_external("WebSocket feed unhealthy before engine cycle");
            return Ok(true);
        }

        // Clock/account reads and blockhash reads are independent network I/O.
        // Run them concurrently; keep all state mutation on this coordinator
        // thread after both results have been collected. Each task reports its
        // own duration so the pipeline latency histograms stay accurate.
        let (clock_result, clock_elapsed, blockhash_result) = std::thread::scope(|scope| {
            let clock_task = scope.spawn(|| {
                let started = Instant::now();
                let result = if refresh_accounts {
                    self.fetcher
                        .fetch_clock_and_accounts(&self.tracked_keys)
                        .map(|(clock, snapshots)| (clock, Some(snapshots)))
                } else {
                    self.fetcher.fetch_clock().map(|clock| (clock, None))
                };
                (result, started.elapsed())
            });
            let blockhash_task = scope.spawn(|| {
                let started = Instant::now();
                let blockhash = blockhash_source.latest_blockhash()?;
                let block_height = blockhash_source.block_height()?;
                Ok::<_, ArbError>((blockhash, block_height, started.elapsed()))
            });

            let (clock_result, clock_elapsed) = clock_task.join().unwrap_or_else(|_| {
                (
                    Err(ArbError::Provider(ProviderError::Transport(
                        "clock/account fetch worker panicked".into(),
                    ))),
                    Duration::ZERO,
                )
            });
            let blockhash_result = blockhash_task.join().unwrap_or_else(|_| {
                Err(ArbError::Provider(ProviderError::Transport(
                    "blockhash fetch worker panicked".into(),
                )))
            });
            (clock_result, clock_elapsed, blockhash_result)
        });

        let (clock, snapshots) = match clock_result {
            Ok(result) => result,
            Err(err) => return self.classify_cycle_error(err),
        };
        self.engine.observe_clock(clock);
        Metrics::observe(&self.metrics.rpc_bootstrap_latency, clock_elapsed);
        let (blockhash, block_height, blockhash_elapsed) = match blockhash_result {
            Ok(result) => result,
            Err(err) => return self.classify_cycle_error(err),
        };
        Metrics::observe(&self.metrics.blockhash_latency, blockhash_elapsed);

        if let Some(snapshots) = snapshots {
            let round_version = self.write_version_counter.fetch_add(1, Ordering::SeqCst) + 1;
            let missing = match apply_snapshots_round(
                snapshots,
                &self.store,
                &self.tracked_keys,
                round_version,
            ) {
                Ok(missing) => missing,
                Err(err) => return self.classify_cycle_error(err),
            };
            if !missing.is_empty() {
                debug!(count = missing.len(), "tracked accounts not present yet");
            }
        }

        let mut cycle_had_error = false;

        // Clone the small loop list so the cycle can update pending/metrics
        // state while iterating (no long-lived immutable borrow of `self`).
        let loops = self.loops.clone();
        for loop_def in &loops {
            if self.kill_switch.is_engaged() {
                break;
            }
            if !self.feed.is_healthy() {
                self.store
                    .mark_uncertain_external("WebSocket feed disconnected during engine cycle");
                return Ok(true);
            }
            let bootstrap_keys = [
                loop_def.flash_reserve,
                loop_def.loan_mint,
                loop_def.pool_a,
                loop_def.pool_b,
            ];
            let bootstrap = match self.store.bundle(
                &bootstrap_keys,
                clock,
                self.risk.max_slot_skew,
                self.risk.max_staleness_slots,
            ) {
                Err(err) if is_incoherent_snapshot_error(&err) => {
                    if self.refresh_loop_keys(&bootstrap_keys).is_ok() {
                        self.store.bundle(
                            &bootstrap_keys,
                            clock,
                            self.risk.max_slot_skew,
                            self.risk.max_staleness_slots,
                        )
                    } else {
                        Err(err)
                    }
                }
                result => result,
            };
            let bootstrap = match bootstrap {
                Ok(bootstrap) => bootstrap,
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        self.kill_switch
                            .engage("state uncertainty or fork detected");
                        return Err(err);
                    }
                    warn!(error = %err, "loop bootstrap incomplete");
                    cycle_had_error = true;
                    continue;
                }
            };

            let discovery_started = Instant::now();
            let discovery_result = self.engine.discover_keys(loop_def, &bootstrap);
            Metrics::observe(&self.metrics.discovery_latency, discovery_started.elapsed());
            let discovered = match discovery_result {
                Ok(discovered) => discovered,
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        self.kill_switch
                            .engage("state uncertainty or fork detected");
                        return Err(err);
                    }
                    warn!(error = %err, "loop key discovery failed");
                    cycle_had_error = true;
                    continue;
                }
            };
            let fresh: Vec<Pubkey> = discovered
                .required
                .iter()
                .chain(discovered.optional.iter())
                .filter(|key| !self.tracked_keys.contains(key))
                .copied()
                .collect();
            if !fresh.is_empty() {
                let fresh_version = self.write_version_counter.fetch_add(1, Ordering::SeqCst) + 1;
                let fetch_started = Instant::now();
                let fetch_result =
                    apply_fetch_round(&self.fetcher, &self.store, &fresh, fresh_version);
                Metrics::observe(&self.metrics.account_fetch_latency, fetch_started.elapsed());
                match fetch_result {
                    Ok(fresh_missing) => {
                        if !fresh_missing.is_empty() {
                            debug!(
                                count = fresh_missing.len(),
                                "discovered accounts not present yet"
                            );
                        }
                    }
                    Err(err) => {
                        if is_fatal_state_error(&err) {
                            self.kill_switch
                                .engage("state uncertainty or fork detected");
                            return Err(err);
                        }
                        warn!(error = %err, "fresh-key fetch failed");
                        cycle_had_error = true;
                        continue;
                    }
                }
                if let Err(err) = self.feed.subscribe(&fresh) {
                    warn!(error = %err, "failed to subscribe to newly discovered accounts");
                    cycle_had_error = true;
                    continue;
                }
                for key in fresh {
                    self.tracked_keys.push(key);
                }
            }

            let account_derivation_started = Instant::now();
            let account_derivation_result = self.build_loop_accounts(loop_def, clock, wallet);
            Metrics::observe(
                &self.metrics.account_derivation_latency,
                account_derivation_started.elapsed(),
            );
            let accounts = match account_derivation_result {
                Ok(accounts) => Ok(accounts),
                Err(err) if is_incoherent_snapshot_error(&err) => {
                    let mut refresh: Vec<Pubkey> = bootstrap_keys.to_vec();
                    refresh.extend(discovered.required.iter().copied());
                    refresh.extend(discovered.optional.iter().copied());
                    if self.refresh_loop_keys(&refresh).is_ok() {
                        self.build_loop_accounts(loop_def, clock, wallet)
                    } else {
                        Err(err)
                    }
                }
                Err(err) => Err(err),
            };
            let accounts = match accounts {
                Ok(accounts) => accounts,
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        self.kill_switch
                            .engage("state uncertainty or fork detected");
                        return Err(err);
                    }
                    warn!(error = %err, "loop account derivation failed");
                    cycle_had_error = true;
                    continue;
                }
            };

            if !self.feed.is_healthy() {
                self.store
                    .mark_uncertain_external("WebSocket feed disconnected before evaluation");
                return Ok(true);
            }

            let evaluation_started = Instant::now();
            let evaluation_result =
                self.engine
                    .run_once(loop_def, clock, &accounts, &blockhash, block_height);
            Metrics::observe(
                &self.metrics.evaluation_execution_latency,
                evaluation_started.elapsed(),
            );
            match evaluation_result {
                Ok(Some(report)) => {
                    log_cycle_report(&report);
                    Metrics::inc(&self.metrics.opportunities);
                    Metrics::inc(&self.metrics.simulations_ok);
                    Metrics::set(
                        &self.metrics.priority_fee_lamports,
                        report
                            .priority_fee_lamports
                            .saturating_add(report.tip_lamports),
                    );
                    Metrics::set_i64(
                        &self.metrics.net_profit_raw,
                        i64::try_from(report.net_profit_raw).unwrap_or(
                            if report.net_profit_raw < 0 {
                                i64::MIN
                            } else {
                                i64::MAX
                            },
                        ),
                    );
                    self.queue_pending(&report)?;
                }
                Ok(None) => {
                    debug!(
                        pool_a = %loop_def.pool_a,
                        pool_b = %loop_def.pool_b,
                        "no profitable size this cycle"
                    );
                }
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        self.kill_switch
                            .engage("state uncertainty or fork detected");
                        return Err(err);
                    }
                    match &err {
                        ArbError::Risk(_) => Metrics::inc(&self.metrics.risk_rejections),
                        ArbError::Simulation(_) => Metrics::inc(&self.metrics.simulations_failed),
                        _ => Metrics::inc(&self.metrics.plans_rejected),
                    }
                    warn!(error = %err, "loop cycle rejected");
                    cycle_had_error = true;
                }
            }
        }

        if self.engine.strategy.reconcile_every_n_cycles > 0 {
            self.cycles_since_reconcile = self.cycles_since_reconcile.saturating_add(1);
            if self.cycles_since_reconcile >= self.engine.strategy.reconcile_every_n_cycles {
                self.cycles_since_reconcile = 0;
                let reconciliation_started = Instant::now();
                let reconciliation_result = self.reconcile_once();
                Metrics::observe(
                    &self.metrics.reconciliation_latency,
                    reconciliation_started.elapsed(),
                );
                match reconciliation_result {
                    Ok(_) => {}
                    Err(err) => {
                        if is_fatal_state_error(&err) {
                            self.kill_switch.engage("finalized reconciliation failed");
                            return Err(err);
                        }
                        warn!(error = %err, "finalized reconciliation fetch failed");
                        cycle_had_error = true;
                    }
                }
            }
        }

        Ok(cycle_had_error)
    }

    /// Fetches every retained subscription through confirmed HTTP RPC and
    /// atomically replaces the store before live quoting resumes.
    fn rebuild_snapshot(&mut self) -> ArbResult<()> {
        // Keep clock and all recovery accounts on one selected HTTP provider;
        // the registry fails over the whole bundle rather than mixing providers.
        let (_clock, snapshots) = self.fetcher.fetch_clock_and_accounts(&self.tracked_keys)?;
        let returned: std::collections::HashSet<Pubkey> =
            snapshots.iter().map(|snapshot| snapshot.pubkey).collect();
        let missing: Vec<Pubkey> = self
            .tracked_keys
            .iter()
            .filter(|key| !returned.contains(key))
            .copied()
            .collect();
        if !missing.is_empty() {
            return Err(ArbError::Provider(ProviderError::Transport(format!(
                "recovery snapshot missing {} tracked account(s): {}",
                missing.len(),
                missing
                    .iter()
                    .take(8)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ))));
        }

        let updates = snapshots
            .into_iter()
            .map(|snapshot| AccountUpdate {
                pubkey: snapshot.pubkey,
                owner: snapshot.owner,
                data: snapshot.data,
                slot: snapshot.slot.0,
                write_version: self.write_version_counter.fetch_add(1, Ordering::SeqCst) + 1,
                provider: snapshot.provider,
                received_at_ns: snapshot.received_at_ns,
            })
            .collect();
        self.store.replace_all(updates)?;
        Ok(())
    }

    /// Soft errors return `Ok(true)` for the failure counter; state
    /// uncertainty and fork regressions engage the kill switch and abort.
    fn classify_cycle_error(&self, err: ArbError) -> ArbResult<bool> {
        if is_fatal_state_error(&err) {
            self.kill_switch
                .engage("state uncertainty or fork detected");
            return Err(err);
        }
        warn!(error = %err, "cycle step failed (soft)");
        Ok(true)
    }

    /// Builds the transaction-level account set for one loop from the stored
    /// view: the wallet plus its associated token accounts for the loan and
    /// mid mints, each derived under the mint's owning token program.
    fn build_loop_accounts(
        &self,
        loop_def: &ArbLoop,
        clock: ClockContext,
        wallet: &Pubkey,
    ) -> ArbResult<FlashArbAccounts> {
        let view = self.engine.build_view(loop_def, clock)?;
        let pair_a = self.engine.dex.pool_mints(&loop_def.pool_a, &view)?;
        let mid_mint = pair_a.other(&loop_def.loan_mint).ok_or_else(|| {
            ArbError::Routing(format!(
                "pool {}: loan mint {} is not a pool side",
                loop_def.pool_a, loop_def.loan_mint
            ))
        })?;
        let loan_program = view
            .get(&loop_def.loan_mint)
            .map(|snapshot| snapshot.owner)
            .ok_or_else(|| {
                ArbError::State(StateError::MissingSnapshot(loop_def.loan_mint.to_string()))
            })?;
        let mid_program = view
            .get(&mid_mint)
            .map(|snapshot| snapshot.owner)
            .ok_or_else(|| ArbError::State(StateError::MissingSnapshot(mid_mint.to_string())))?;
        Ok(FlashArbAccounts {
            user: *wallet,
            user_loan_ata: derive_ata(wallet, &loop_def.loan_mint, &loan_program),
            user_mid_ata: derive_ata(wallet, &mid_mint, &mid_program),
        })
    }

    /// Enriches the signature intent that the executor persisted before dispatch.
    /// The expected quote PnL is diagnostic only and is never booked as realized.
    fn queue_pending(&mut self, report: &CycleReport) -> ArbResult<()> {
        let signature = match &report.outcome {
            ExecutionOutcome::Submitted { signature, .. } => {
                Metrics::inc(&self.metrics.submissions);
                signature.clone()
            }
            ExecutionOutcome::BundleSubmitted { signature, .. } => {
                Metrics::inc(&self.metrics.bundles);
                signature.clone()
            }
            ExecutionOutcome::SimulatedOnly { .. } => return Ok(()),
        };
        let reference = PendingRef::Signature(signature.clone());
        let expected_net_profit_lamports = raw_to_lamports(
            report.net_profit_raw,
            self.engine.strategy.loan_mint_raw_per_lamport,
        )
        .unwrap_or(0);
        let loan_program = self
            .store
            .get(&report.loop_def.loan_mint)
            .map(|snapshot| snapshot.owner)
            .ok_or_else(|| {
                ArbError::State(StateError::MissingSnapshot(
                    report.loop_def.loan_mint.to_string(),
                ))
            })?;
        let loan_ata = derive_ata(&self.wallet, &report.loop_def.loan_mint, &loan_program);
        let key = reference.key();
        let mut journal = self
            .submission_journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        journal
            .update_context(
                &key,
                report
                    .priority_fee_lamports
                    .saturating_add(report.tip_lamports),
                report.cost_lamports,
                expected_net_profit_lamports,
                &self.wallet.to_string(),
                &loan_ata.to_string(),
                &report.loop_def.loan_mint.to_string(),
                self.engine.strategy.loan_mint_raw_per_lamport,
                &self.jito_tip_accounts,
            )
            .map_err(ArbError::Executor)?;
        let pending = journal
            .pending()
            .into_iter()
            .find(|item| item.reference.key() == key)
            .ok_or_else(|| {
                ArbError::Executor("pre-dispatch submission intent disappeared from journal".into())
            })?;
        drop(journal);
        if let Some(existing) = self
            .pending
            .iter_mut()
            .find(|item| item.reference.key() == key)
        {
            *existing = pending;
        } else {
            self.pending.push(pending);
        }
        Ok(())
    }

    fn reconcile_pending_transaction(
        &mut self,
        pending: &PendingSubmission,
    ) -> Result<bool, String> {
        let Some(signature) = pending.transaction_signature.as_deref() else {
            return Ok(false);
        };
        let response = rpc_call(&self.landing_source.rpc_url, "getTransaction", json!([
            signature,
            {"commitment":"finalized", "encoding":"jsonParsed", "maxSupportedTransactionVersion":arb_tx::MAX_SUPPORTED_TRANSACTION_VERSION}
        ])).map_err(|e| e.to_string())?;
        if response.is_null() {
            return Ok(false);
        }

        // If the process died after the pre-dispatch intent was synced but
        // before the cycle report enriched it, recover the wallet/loan ATA by
        // matching configured loop ATAs against the finalized message keys.
        let wallet = if pending.wallet.is_empty() {
            self.wallet.to_string()
        } else {
            pending.wallet.clone()
        };
        let mut loan_mint = pending.loan_mint.clone();
        let mut loan_ata = pending.loan_ata.clone();
        let raw_per_lamport = pending
            .raw_per_lamport
            .or(self.engine.strategy.loan_mint_raw_per_lamport)
            .ok_or_else(|| {
                "missing configured loan-mint-to-lamports valuation; cannot book realized PnL"
                    .to_string()
            })?;
        if loan_ata.is_empty() || loan_mint.is_empty() {
            let keys = response
                .get("transaction")
                .and_then(|t| t.get("message"))
                .and_then(|m| m.get("accountKeys"))
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    "finalized transaction accountKeys missing during context recovery".to_string()
                })?;
            let key_strings: Vec<&str> = keys
                .iter()
                .filter_map(|v| {
                    v.as_str()
                        .or_else(|| v.get("pubkey").and_then(Value::as_str))
                })
                .collect();
            let wallet_pubkey = wallet
                .parse::<Pubkey>()
                .map_err(|e| format!("invalid journaled wallet pubkey: {e}"))?;
            let mut candidates = std::collections::BTreeMap::<String, String>::new();
            for loop_def in &self.loops {
                if let Some(snapshot) = self.store.get(&loop_def.loan_mint) {
                    let ata = derive_ata(&wallet_pubkey, &loop_def.loan_mint, &snapshot.owner)
                        .to_string();
                    if key_strings.contains(&ata.as_str()) {
                        candidates.insert(loop_def.loan_mint.to_string(), ata);
                    }
                }
            }
            if candidates.len() != 1 {
                return Err(format!("cannot uniquely infer loan mint/ATA from finalized transaction: {} candidate mints", candidates.len()));
            }
            let (mint, ata) = candidates
                .into_iter()
                .next()
                .expect("one candidate checked");
            loan_mint = mint;
            loan_ata = ata;
        }
        let (num, den) = raw_per_lamport;
        if num == 0 || den == 0 {
            return Err("invalid configured raw_per_lamport valuation".into());
        }
        if pending.wallet.is_empty()
            || pending.loan_ata.is_empty()
            || pending.loan_mint.is_empty()
            || pending.raw_per_lamport.is_none()
            || !pending.tip_accounts_captured
        {
            self.submission_journal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .update_context(
                    &pending.reference.key(),
                    pending.fee_lamports,
                    pending.cost_lamports,
                    pending.expected_net_profit_lamports,
                    &wallet,
                    &loan_ata,
                    &loan_mint,
                    Some((num, den)),
                    if pending.tip_accounts_captured {
                        &pending.tip_accounts
                    } else {
                        &self.jito_tip_accounts
                    },
                )
                .map_err(|e| format!("persist recovered transaction context: {e}"))?;
        }
        let reconciled = reconcile_finalized_transaction(
            &response,
            signature,
            &wallet,
            &loan_ata,
            &loan_mint,
            (num, den),
            if pending.tip_accounts_captured {
                &pending.tip_accounts
            } else {
                &self.jito_tip_accounts
            },
        )?;
        if reconciled.block_time_ms > now_ms().saturating_add(60_000) {
            return Err("finalized transaction blockTime is unexpectedly in the future".into());
        }
        let record = RealizedPnlRecord {
            signature: reconciled.signature.clone(),
            slot: reconciled.slot,
            block_time_ms: reconciled.block_time_ms,
            realized_pnl_lamports: reconciled.realized_pnl_lamports,
            loan_token_delta_raw: reconciled.loan_token_delta_raw,
            fee_lamports: reconciled.meta_fee_lamports,
            tip_lamports: reconciled.tip_lamports,
        };
        let inserted = self.realized_pnl_ledger.insert(record.clone())?;
        if inserted {
            self.risk_ledger
                .record_realized_pnl(record.block_time_ms, record.realized_pnl_lamports);
        }
        self.submission_journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .mark_reconciled(&pending.reference.key(), record.realized_pnl_lamports)
            .map_err(|e| format!("persist journal reconciliation: {e}"))?;
        info!(signature = %signature, slot = reconciled.slot,
            loan_token_delta_raw = %reconciled.loan_token_delta_raw,
            fee_lamports = reconciled.meta_fee_lamports,
            tip_lamports = reconciled.tip_lamports,
            realized_pnl_lamports = reconciled.realized_pnl_lamports,
            execution_succeeded = reconciled.execution_succeeded,
            "finalized transaction reconciled and realized PnL durably recorded");
        Ok(true)
    }

    /// Polls landing state. Only finalized transaction status is terminal.
    /// A quote is not realized PnL; balance/fee reconciliation is a separate gate.
    fn poll_pending(&mut self) {
        // Pick up pre-dispatch intents even when a send/response error caused
        // the engine cycle to return before queue_pending could run.
        let durable = self
            .submission_journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pending();
        for item in durable.into_iter().filter(|item| !item.reconciled) {
            if let Some(current) = self
                .pending
                .iter_mut()
                .find(|current| current.reference.key() == item.reference.key())
            {
                *current = item;
            } else {
                self.pending.push(item);
            }
        }
        if self.pending.is_empty() {
            return;
        }
        let now = now_ms();
        if now.saturating_sub(self.last_pending_poll_ms) < LANDING_POLL_INTERVAL_MS {
            return;
        }
        self.last_pending_poll_ms = now;
        let mut remaining = Vec::with_capacity(self.pending.len());
        let mut polls = 0usize;
        let mut jito_bundle_polls = 0usize;
        for mut pending in std::mem::take(&mut self.pending) {
            if pending.reconciled {
                continue;
            }
            if pending.outcome != JournalOutcome::AwaitingFinality {
                match self.reconcile_pending_transaction(&pending) {
                    Ok(true) => continue,
                    Ok(false) => remaining.push(pending),
                    Err(err) => {
                        warn!(error = %err, "finalized transaction reconciliation deferred; record retained");
                        remaining.push(pending);
                    }
                }
                continue;
            }
            if polls >= MAX_LANDING_POLLS_PER_TICK {
                remaining.push(pending);
                continue;
            }
            polls += 1;
            if pending.transaction_signature.is_none() {
                if let PendingRef::Signature(signature) = &pending.reference {
                    pending.transaction_signature = Some(signature.clone());
                    if let Err(err) = self
                        .submission_journal
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .set_transaction_signature(&pending.reference.key(), signature)
                    {
                        error!(error = %err, "legacy signature journal migration failed");
                        remaining.push(pending);
                        continue;
                    }
                }
            }
            let bundle_id_for_poll =
                pending
                    .bundle_id
                    .clone()
                    .or_else(|| match &pending.reference {
                        PendingRef::Bundle(id) => Some(id.clone()),
                        _ => None,
                    });
            if let Some(bundle_id) =
                bundle_id_for_poll.filter(|_| !pending.bundle_correlation_checked)
            {
                if jito_bundle_polls < 1 {
                    jito_bundle_polls += 1;
                    match self.landing_source.bundle_signatures(&bundle_id) {
                        Ok(Some(signatures)) => {
                            if signatures.len() != 1 {
                                error!(count = signatures.len(), bundle_id = %bundle_id,
                                "bundle contains unexpected transaction count; refusing ambiguous PnL attribution");
                                remaining.push(pending);
                                continue;
                            }
                            let signature = signatures[0].clone();
                            if pending
                                .transaction_signature
                                .as_deref()
                                .is_some_and(|expected| expected != signature)
                            {
                                error!(bundle_id = %bundle_id, "Jito bundle signature does not match locally signed V1 payload");
                                remaining.push(pending);
                                continue;
                            }
                            if let Err(err) = self
                                .submission_journal
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .set_transaction_signature(&pending.reference.key(), &signature)
                            {
                                error!(error = %err, "bundle signature correlation persistence failed");
                                remaining.push(pending);
                                continue;
                            }
                            pending.transaction_signature = Some(signature);
                            if let Err(err) = self
                                .submission_journal
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .mark_bundle_correlation_checked(&pending.reference.key())
                            {
                                error!(error = %err, "could not persist bundle-correlation completion");
                                remaining.push(pending);
                                continue;
                            }
                            pending.bundle_correlation_checked = true;
                        }
                        Ok(None) => {
                            // The local signature was extracted from the exact signed wire before dispatch;
                            // a missing/aged-out Jito status does not block direct finalized-signature polling.
                            if let Err(err) = self
                                .submission_journal
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .mark_bundle_correlation_checked(&pending.reference.key())
                            {
                                error!(error = %err, "could not persist unavailable bundle-status observation");
                                remaining.push(pending);
                                continue;
                            }
                            pending.bundle_correlation_checked = true;
                        }
                        Err(err) => {
                            warn!(error = %err, "Jito bundle correlation lookup failed; direct signature finality remains authoritative");
                            if let Err(persist_err) = self
                                .submission_journal
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .mark_bundle_correlation_checked(&pending.reference.key())
                            {
                                error!(error = %persist_err, "could not persist bundle-correlation attempt");
                                remaining.push(pending);
                                continue;
                            }
                            pending.bundle_correlation_checked = true;
                        }
                    }
                }
            }
            let Some(signature) = pending.transaction_signature.as_deref() else {
                remaining.push(pending);
                continue;
            };
            match self
                .landing_source
                .status(SubmissionRef::Signature(signature))
            {
                Ok(LandingStatus::Landed) => {
                    let key = pending.reference.key();
                    let mark_res = self
                        .submission_journal
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .mark_outcome(&key, JournalOutcome::FinalizedSuccessAwaitingReconciliation);
                    match mark_res {
                        Ok(_) => {
                            pending.outcome =
                                JournalOutcome::FinalizedSuccessAwaitingReconciliation;
                            self.landing_tracker.record(pending.fee_lamports, true);
                            Metrics::inc(&self.metrics.landed);
                            match self.reconcile_pending_transaction(&pending) {
                                Ok(true) => {}
                                Ok(false) => remaining.push(pending),
                                Err(err) => {
                                    warn!(error = %err, "landed transaction awaits exact balance reconciliation");
                                    remaining.push(pending);
                                }
                            }
                        }
                        Err(err) => {
                            error!(error = %err, "could not persist finalized success");
                            remaining.push(pending);
                        }
                    }
                }
                Ok(LandingStatus::Failed) => {
                    let key = pending.reference.key();
                    let mark_res = self
                        .submission_journal
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .mark_outcome(&key, JournalOutcome::FinalizedFailureAwaitingReconciliation);
                    match mark_res {
                        Ok(_) => {
                            pending.outcome =
                                JournalOutcome::FinalizedFailureAwaitingReconciliation;
                            self.landing_tracker.record(pending.fee_lamports, false);
                            Metrics::inc(&self.metrics.failed);
                            match self.reconcile_pending_transaction(&pending) {
                                Ok(true) => {}
                                Ok(false) => remaining.push(pending),
                                Err(err) => {
                                    warn!(error = %err, "failed transaction awaits exact fee reconciliation");
                                    remaining.push(pending);
                                }
                            }
                        }
                        Err(err) => {
                            error!(error = %err, "could not persist finalized failure");
                            remaining.push(pending);
                        }
                    }
                }
                Ok(LandingStatus::Pending) | Ok(LandingStatus::NotFound) => {
                    if now.saturating_sub(pending.submitted_at_ms) >= 90_000 {
                        warn!(age_ms = now.saturating_sub(pending.submitted_at_ms),
                            "submission unresolved; retaining durable record (not classifying as loss)");
                    }
                    remaining.push(pending);
                }
                Err(err) => {
                    warn!(error = %err, "signature finality poll failed");
                    remaining.push(pending);
                }
            }
        }
        self.pending = remaining;
    }

    /// Compares the local store against finalized RPC state. A divergence
    /// invalidates the local view and rebuilds it from confirmed HTTP; the
    /// caller counts the event and may engage the kill switch on repetition.
    fn reconcile_once(&mut self) -> ArbResult<bool> {
        let remote = self.finalized_fetcher.fetch_accounts(&self.tracked_keys)?;
        let report = reconcile(
            &self.store,
            &remote,
            self.engine.strategy.max_reconcile_slot_delta,
        );
        if report.is_clean() {
            return Ok(true);
        }
        Metrics::inc(&self.metrics.reconcile_mismatches);
        let reason = format!("finalized reconciliation: {}", report.summary());
        self.store.mark_uncertain_external(reason.clone());
        warn!(reason = %reason, "finalized state divergence detected; rebuilding");
        self.rebuild_snapshot()?;
        self.store.set_live_feed_active(true);
        Ok(false)
    }
}

/// Mutex-backed adapter for the health-aware registry. It is used only by
/// bootstrap/recovery/new-account HTTP reads; WebSocket capture remains
/// independent and is never blocked behind an HTTP provider health probe.
struct FailoverRpcFetcher {
    registry: Mutex<ProviderRegistry>,
    provider: ProviderId,
}

impl FailoverRpcFetcher {
    fn new(fetchers: Vec<Box<dyn AccountFetcher>>) -> ArbResult<Self> {
        Ok(Self {
            registry: Mutex::new(ProviderRegistry::new(fetchers)?),
            provider: ProviderId::new("http-rpc-failover"),
        })
    }

    fn lock_registry(&self) -> ArbResult<std::sync::MutexGuard<'_, ProviderRegistry>> {
        self.registry.lock().map_err(|_| {
            ArbError::Provider(ProviderError::Transport(
                "HTTP RPC provider registry lock poisoned".into(),
            ))
        })
    }
}

impl AccountFetcher for FailoverRpcFetcher {
    fn provider_id(&self) -> &ProviderId {
        &self.provider
    }

    fn fetch_accounts(&self, keys: &[Pubkey]) -> ArbResult<Vec<AccountSnapshot>> {
        self.lock_registry()?.fetch_accounts(keys)
    }

    fn fetch_clock(&self) -> ArbResult<ClockContext> {
        self.lock_registry()?.fetch_clock()
    }

    fn fetch_clock_and_accounts(
        &self,
        keys: &[Pubkey],
    ) -> ArbResult<(ClockContext, Vec<AccountSnapshot>)> {
        self.lock_registry()?.fetch_clock_and_accounts(keys)
    }
}

fn provider_transport_error(url: &str, error: impl std::fmt::Display) -> ArbError {
    let message = error.to_string().replace(url, &redacted_url(url));
    ArbError::Provider(ProviderError::Transport(message))
}

fn rpc_provider_id(url: &str) -> ProviderId {
    let without_query = url
        .split('?')
        .next()
        .unwrap_or(url)
        .split('#')
        .next()
        .unwrap_or(url);
    let authority = without_query
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(without_query)
        .split('/')
        .next()
        .unwrap_or("unknown");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    ProviderId::new(&format!("http:{host}"))
}

struct RpcFetcher {
    rpc: RpcClient,
    provider: ProviderId,
    commitment: CommitmentConfig,
}

impl AccountFetcher for RpcFetcher {
    fn provider_id(&self) -> &ProviderId {
        &self.provider
    }

    /// Fetches accounts at the configured commitment. Snapshots share the RPC
    /// context slot; write versions are supplied by the caller per fetch
    /// round, because the JSON-RPC account payload carries none.
    fn fetch_accounts(&self, keys: &[Pubkey]) -> ArbResult<Vec<AccountSnapshot>> {
        let (_, snapshots) = self.get_multiple(keys)?;
        Ok(snapshots.into_iter().flatten().collect())
    }

    /// Reads the clock sysvar in its own context call. Callers must fetch the
    /// clock BEFORE accounts so the account context slot is never older than
    /// the head slot used for staleness accounting.
    fn fetch_clock(&self) -> ArbResult<ClockContext> {
        let response = self
            .rpc
            .get_account_with_commitment(&solana_sdk::sysvar::clock::ID, self.commitment)
            .map_err(|e| provider_transport_error(&self.rpc.url(), e))?;

        let slot = Slot(response.context.slot);
        let account = response.value.ok_or_else(|| {
            ArbError::Decode(DecodeError::Malformed {
                field: "clock sysvar",
                reason: "missing on this cluster".into(),
            })
        })?;
        parse_clock_payload(&account.data, slot)
    }
}

impl RpcFetcher {
    /// Returns the raw per-key results plus the RPC context slot.
    fn get_multiple(&self, keys: &[Pubkey]) -> ArbResult<(Slot, Vec<Option<AccountSnapshot>>)> {
        if keys.is_empty() {
            return Ok((Slot(0), Vec::new()));
        }
        let response = self
            .rpc
            .get_multiple_accounts_with_commitment(keys, self.commitment)
            .map_err(|e| provider_transport_error(&self.rpc.url(), e))?;

        let slot = Slot(response.context.slot);
        if response.value.len() != keys.len() {
            return Err(ArbError::Provider(ProviderError::Transport(format!(
                "getMultipleAccounts returned {} values for {} requested keys",
                response.value.len(),
                keys.len()
            ))));
        }
        let received_at_ns = arb_types::now_unix_ns();
        let snapshots = response
            .value
            .into_iter()
            .zip(keys.iter())
            .map(|(account, key)| {
                account.map(|account| AccountSnapshot {
                    pubkey: *key,
                    owner: account.owner,
                    data: Arc::from(account.data.as_slice()),
                    slot,
                    write_version: WriteVersion(0),
                    provider: self.provider.clone(),
                    received_at_ns,
                })
            })
            .collect();
        Ok((slot, snapshots))
    }
}

/// Live priority-fee source: `getRecentPrioritizationFees` returns
/// micro-lamports per compute unit. The engine converts the percentile to a
/// v1 total and caps it. Samples are cached for `refresh_ms` so a busy
/// WebSocket loop does not issue one RPC per account update.
struct RpcPriorityFeeSource {
    rpc_url: String,
    refresh_ms: u64,
    cache: std::sync::Mutex<Option<PriorityFeeCache>>,
}

/// Cached samples plus the exact account set they were sampled for. Fee
/// markets are per-account, so a cache entry is only valid for the same
/// writable set; otherwise a hot pool pair would silently reuse another
/// pair's fee distribution.
struct PriorityFeeCache {
    accounts: Vec<Pubkey>,
    fetched_at_ms: u64,
    samples: Vec<u64>,
}

impl PriorityFeeSource for RpcPriorityFeeSource {
    fn recent_priority_fees(&self, writable_accounts: &[Pubkey]) -> ArbResult<Vec<u64>> {
        let now = now_ms();
        if let Ok(guard) = self.cache.lock() {
            if let Some(cached) = guard.as_ref() {
                if cached.accounts == writable_accounts
                    && now.saturating_sub(cached.fetched_at_ms) < self.refresh_ms
                {
                    return Ok(cached.samples.clone());
                }
            }
        }

        let accounts: Vec<String> = writable_accounts.iter().map(ToString::to_string).collect();
        let result = rpc_call(
            &self.rpc_url,
            "getRecentPrioritizationFees",
            json!([accounts]),
        )?;
        let samples = result.as_array().ok_or_else(|| {
            ArbError::Provider(ProviderError::Transport(
                "getRecentPrioritizationFees: result is not an array".to_string(),
            ))
        })?;
        let samples: Vec<u64> = samples
            .iter()
            .filter_map(|entry| entry.get("prioritizationFee").and_then(|fee| fee.as_u64()))
            .collect();
        if let Ok(mut guard) = self.cache.lock() {
            *guard = Some(PriorityFeeCache {
                accounts: writable_accounts.to_vec(),
                fetched_at_ms: now,
                samples: samples.clone(),
            });
        }
        Ok(samples)
    }
}

/// Persists the transaction signature synchronously before the signed bytes
/// leave the process. A failed dispatch still leaves a recoverable intent.
struct DurableSubmissionObserver {
    journal: Arc<Mutex<SubmissionJournal>>,
    risk_ledger: Arc<RiskLedger>,
    wallet: String,
    raw_per_lamport: Option<(u64, u64)>,
    tip_accounts: Vec<String>,
}
impl SubmissionIntentSink for DurableSubmissionObserver {
    fn before_dispatch(&self, signature: &str) -> ArbResult<()> {
        let intent = PendingSubmission {
            reference: PendingRef::Signature(signature.to_owned()),
            fee_lamports: 0,
            cost_lamports: 0,
            expected_net_profit_lamports: 0,
            submitted_at_ms: now_ms(),
            outcome: JournalOutcome::AwaitingFinality,
            transaction_signature: Some(signature.to_owned()),
            bundle_id: None,
            bundle_correlation_checked: false,
            wallet: self.wallet.clone(),
            loan_ata: String::new(),
            loan_mint: String::new(),
            raw_per_lamport: self.raw_per_lamport,
            tip_accounts: self.tip_accounts.clone(),
            tip_accounts_captured: true,
            reconciled: false,
            realized_pnl_lamports: None,
        };
        let inserted = self
            .journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(intent)
            .map_err(ArbError::Executor)?;
        if !inserted {
            return Err(ArbError::Executor("transaction signature already exists in durable journal; refusing duplicate dispatch".into()));
        }
        self.risk_ledger.record_trade(now_ms());
        Ok(())
    }

    fn after_bundle_dispatch(&self, signature: &str, bundle_id: &str) -> ArbResult<()> {
        let updated = self
            .journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_bundle_id(&format!("sig:{signature}"), bundle_id)
            .map_err(ArbError::Executor)?;
        if !updated {
            return Err(ArbError::Executor(
                "pre-dispatch intent missing while persisting Jito bundle id".into(),
            ));
        }
        Ok(())
    }
}

/// Landing status over direct RPC signatures and Jito bundle ids.
struct RpcLandingStatusSource {
    rpc_url: String,
    bundle_engine_url: Option<String>,
}

impl LandingStatusSource for RpcLandingStatusSource {
    fn status(&self, submission: SubmissionRef<'_>) -> ArbResult<LandingStatus> {
        match submission {
            SubmissionRef::Signature(signature) => signature_status(&self.rpc_url, signature),
            SubmissionRef::Bundle(bundle_id) => self.bundle_status(bundle_id),
        }
    }
}

impl RpcLandingStatusSource {
    /// Maps a Jito bundle status to a landing state. Finality for PnL is
    /// always tracked through the bundle's transaction signature; this
    /// mapping only reports what the block-engine endpoint actually asserts.
    fn bundle_status(&self, bundle_id: &str) -> ArbResult<LandingStatus> {
        let url = self.bundle_engine_url.as_deref().ok_or_else(|| {
            ArbError::Executor("Jito bundle status endpoint is not configured".into())
        })?;
        let result = rpc_call(url, "getBundleStatuses", json!([[bundle_id]]))?;
        let Some(entry) = result
            .get("value")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
        else {
            return Ok(LandingStatus::NotFound);
        };
        if entry.is_null() {
            return Ok(LandingStatus::NotFound);
        }
        if entry.get("err").is_some_and(|err| !err.is_null()) {
            return Ok(LandingStatus::Failed);
        }
        Ok(LandingStatus::Pending)
    }

    fn bundle_signatures(&self, bundle_id: &str) -> ArbResult<Option<Vec<String>>> {
        let url = self.bundle_engine_url.as_deref().ok_or_else(|| {
            ArbError::Executor("Jito bundle status endpoint is not configured".into())
        })?;
        let result = rpc_call(url, "getBundleStatuses", json!([[bundle_id]]))?;
        let Some(entry) = result
            .get("value")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
        else {
            return Ok(None);
        };
        if entry.is_null() || entry.get("err").is_some_and(|err| !err.is_null()) {
            return Ok(None);
        }
        let Some(items) = entry.get("transactions").and_then(Value::as_array) else {
            return Ok(None);
        };
        let signatures = items
            .iter()
            .map(|item| {
                item.as_str().map(str::to_owned).ok_or_else(|| {
                    ArbError::Executor(
                        "Jito returned a non-string bundle transaction signature".into(),
                    )
                })
            })
            .collect::<ArbResult<Vec<_>>>()?;
        if signatures.is_empty() {
            return Ok(None);
        }
        Ok(Some(signatures))
    }
}

fn signature_status(rpc_url: &str, signature: &str) -> ArbResult<LandingStatus> {
    let result = rpc_call(
        rpc_url,
        "getSignatureStatuses",
        json!([[signature], {"searchTransactionHistory": true, "commitment": "finalized"}]),
    )?;
    let Some(entry) = result
        .get("value")
        .and_then(|value| value.as_array())
        .and_then(|entries| entries.first())
    else {
        return Ok(LandingStatus::NotFound);
    };
    if entry.is_null() {
        return Ok(LandingStatus::NotFound);
    }
    let confirmation = entry.get("confirmationStatus").and_then(|s| s.as_str());
    let has_error = entry.get("err").is_some_and(|err| !err.is_null());
    if confirmation == Some("finalized") && has_error {
        return Ok(LandingStatus::Failed);
    }
    match confirmation {
        Some("finalized") => Ok(LandingStatus::Landed),
        // Confirmed is not final: wait for finalized before closing the journal.
        Some("confirmed") | Some("processed") => Ok(LandingStatus::Pending),
        _ => Ok(LandingStatus::Pending),
    }
}

/// Serves the Prometheus text exposition on `bind`. The endpoint is intended
/// for an internal interface; bind it to loopback unless the network is
/// trusted.
///
/// Each connection is handled inside `catch_unwind` with read/write timeouts
/// so one misbehaving client cannot panic the thread or stall the accept loop
/// and take observability down with it.
fn spawn_metrics_server(bind: &str, metrics: Arc<Metrics>) -> ArbResult<()> {
    let listener = TcpListener::bind(bind).map_err(|e| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "strategy.metrics_bind",
            reason: format!("cannot bind {bind}: {e}"),
        })
    })?;
    std::thread::Builder::new()
        .name("metrics-endpoint".to_string())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    serve_metrics_connection(&mut stream, &metrics);
                }));
                if handled.is_err() {
                    warn!("metrics connection handler panicked; continuing to serve");
                }
            }
        })
        .map_err(|e| {
            ArbError::Config(ConfigError::InvalidValue {
                field: "strategy.metrics_bind",
                reason: format!("cannot spawn metrics thread: {e}"),
            })
        })?;
    Ok(())
}

fn serve_metrics_connection(stream: &mut std::net::TcpStream, metrics: &Metrics) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    // Drain (a bounded prefix of) the request so the client sees a clean
    // response instead of a reset on close.
    let mut request = [0u8; 1024];
    let _ = stream.read(&mut request);
    let body = metrics.render_prometheus();
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/plain; version=0.0.4\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn now_ms() -> u64 {
    arb_types::now_unix_ns().0 / 1_000_000
}

/// Converts a raw loan-mint profit into lamports using the configured
/// `raw_per_lamport = num / den` valuation. `None` when no valuation exists.
fn raw_to_lamports(raw: i128, raw_per_lamport: Option<(u64, u64)>) -> Option<i64> {
    let (num, den) = raw_per_lamport?;
    if num == 0 || den == 0 {
        return None;
    }
    let magnitude = raw.unsigned_abs();
    let lamports = arb_math::mul_div_floor(magnitude, u128::from(den), u128::from(num)).ok()?;
    let lamports = i64::try_from(lamports).ok()?;
    Some(if raw < 0 { -lamports } else { lamports })
}

fn new_rpc_with_commitment(url: &str, commitment: CommitmentConfig) -> RpcClient {
    RpcClient::new_with_commitment(url.to_string(), commitment)
}

/// Build the production DEX registry once, so route registration is shared
/// by the bot and its owner-dispatch integration tests.
fn build_dex_router(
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

/// Parses `unix_timestamp` and `epoch` from the raw clock sysvar bytes.
fn parse_clock_payload(data: &[u8], slot: Slot) -> ArbResult<ClockContext> {
    if data.len() < CLOCK_SYSVAR_MIN_LEN {
        return Err(ArbError::Decode(DecodeError::TooShort {
            need: CLOCK_SYSVAR_MIN_LEN,
            got: data.len(),
        }));
    }
    let read_i64 = |offset: usize| -> ArbResult<i64> {
        let bytes: [u8; 8] = data[offset..offset + 8].try_into().map_err(|_| {
            ArbError::Decode(DecodeError::Malformed {
                field: "clock sysvar",
                reason: "field extraction failed".into(),
            })
        })?;
        Ok(i64::from_le_bytes(bytes))
    };
    let unix_timestamp = read_i64(32)?;
    let epoch_i64 = read_i64(16)?;
    let epoch = u64::try_from(epoch_i64).map_err(|_| {
        ArbError::Decode(DecodeError::Malformed {
            field: "clock.epoch",
            reason: "negative epoch".into(),
        })
    })?;
    Ok(ClockContext {
        slot,
        epoch,
        unix_timestamp,
    })
}

/// One JSON-RPC round trip over ureq. The 2.x `solana-client` cannot build or
/// serialize Transaction v1 envelopes, so v1 simulate/send calls use this raw
/// transport with the base64 wire envelope. `maxSupportedTransactionVersion`
/// is only a read-response option for methods such as getTransaction/getBlock;
/// it is not part of simulateTransaction or sendTransaction config.
fn rpc_call(url: &str, method: &str, params: serde_json::Value) -> ArbResult<serde_json::Value> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let response = ureq::post(url)
        .header("content-type", "application/json")
        .send_json(&body)
        .map_err(|e| provider_transport_error(url, format!("{method}: {e}")))?;
    if !response.status().is_success() {
        return Err(ArbError::Provider(ProviderError::Transport(format!(
            "{method}: http status {}",
            response.status()
        ))));
    }
    let value: serde_json::Value = response
        .into_body()
        .read_json()
        .map_err(|e| provider_transport_error(url, format!("{method}: {e}")))?;
    if let Some(err) = value.get("error") {
        return Err(ArbError::Provider(ProviderError::Transport(format!(
            "{method}: rpc error {err}"
        ))));
    }
    value.get("result").cloned().ok_or_else(|| {
        ArbError::Provider(ProviderError::Transport(format!(
            "{method}: response missing result"
        )))
    })
}

/// RPC `simulateTransaction` transport for the unsigned v1 wire envelope:
/// stub signature slots, `sigVerify: false` and `replaceRecentBlockhash: true`,
/// so the sealed message is never modified and no signing material is needed
/// for simulation.
struct RpcSimulator {
    rpc_url: String,
}

impl Simulator for RpcSimulator {
    fn simulate(&self, sealed: &SealedV1) -> ArbResult<SimulationReport> {
        let result = rpc_call(
            &self.rpc_url,
            "simulateTransaction",
            json!([
                sealed.unsigned_wire_base64(),
                {
                    "sigVerify": false,
                    "replaceRecentBlockhash": true,
                    "encoding": "base64",
                    "commitment": "confirmed",
                }
            ]),
        )?;
        let value = result.get("value").ok_or_else(|| {
            ArbError::Provider(ProviderError::Transport(
                "simulateTransaction: response missing value".to_string(),
            ))
        })?;
        if let Some(err) = value.get("err") {
            if !err.is_null() {
                return Err(ArbError::Simulation(arb_errors::SimulationError::Failed(
                    format!("{err}"),
                )));
            }
        }
        let logs = value
            .get("logs")
            .and_then(|l| l.as_array())
            .map(|l| {
                l.iter()
                    .filter_map(|entry| entry.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Ok(SimulationReport {
            units_consumed: value
                .get("unitsConsumed")
                .and_then(|u| u.as_u64())
                .unwrap_or(0),
            logs,
        })
    }
}

/// RPC blockhash transport.
struct RpcBlockhashSource {
    rpc: RpcClient,
}

impl BlockhashSource for RpcBlockhashSource {
    fn latest_blockhash(&self) -> ArbResult<BlockhashContext> {
        let (hash, last_valid_block_height) = self
            .rpc
            .get_latest_blockhash_with_commitment(CommitmentConfig::confirmed())
            .map_err(|e| provider_transport_error(&self.rpc.url(), e))?;
        Ok(BlockhashContext {
            hash,
            last_valid_block_height,
        })
    }

    fn block_height(&self) -> ArbResult<u64> {
        self.rpc
            .get_block_height()
            .map_err(|e| provider_transport_error(&self.rpc.url(), e))
    }
}

/// Signs the sealed v1 envelope locally and submits the base64 wire form with
/// preflight skipped; the executor has already simulated and risk-gated the
/// transaction.
struct KeypairSubmitter {
    rpc_url: String,
    keypair: KeypairV1,
}

impl Submitter for KeypairSubmitter {
    fn signed_wire(&self, sealed: &SealedV1) -> ArbResult<String> {
        sealed.signed_wire_base64(&self.keypair)
    }

    fn submit(&self, sealed: &SealedV1) -> ArbResult<Signature> {
        let wire = self.signed_wire(sealed)?;
        self.submit_signed_wire(sealed, &wire)
    }

    fn submit_signed_wire(&self, _sealed: &SealedV1, wire_b64: &str) -> ArbResult<Signature> {
        let result = rpc_call(
            &self.rpc_url,
            "sendTransaction",
            json!([
                wire_b64,
                { "encoding": "base64", "skipPreflight": true }
            ]),
        )?;
        result
            .as_str()
            .ok_or_else(|| {
                ArbError::Executor("sendTransaction: result is not a signature string".to_string())
            })?
            .parse::<Signature>()
            .map_err(|e| ArbError::Executor(format!("sendTransaction: bad signature: {e}")))
    }
}

/// SPL Associated Token Account program (verified against the SPL
/// program-registry; same address on every cluster).
const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    solana_sdk::pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

/// Derives the associated token account for `mint` under `token_program`
/// (canonical ATA derivation seeds: wallet, token program, mint).
fn derive_ata(wallet: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[wallet.as_ref(), token_program.as_ref(), mint.as_ref()],
        &ASSOCIATED_TOKEN_PROGRAM_ID,
    )
    .0
}

/// Applies one fetch round into the store with a monotonic write version.
/// Returns the set of requested keys the provider did not return.
fn apply_fetch_round(
    fetcher: &dyn AccountFetcher,
    store: &AccountStore,
    keys: &[Pubkey],
    write_version: u64,
) -> ArbResult<Vec<Pubkey>> {
    let snapshots = fetcher.fetch_accounts(keys)?;
    apply_snapshots_round(snapshots, store, keys, write_version)
}

fn apply_snapshots_round(
    snapshots: Vec<AccountSnapshot>,
    store: &AccountStore,
    keys: &[Pubkey],
    write_version: u64,
) -> ArbResult<Vec<Pubkey>> {
    let returned: Vec<Pubkey> = snapshots.iter().map(|s| s.pubkey).collect();
    for snapshot in snapshots {
        store.apply(AccountUpdate {
            pubkey: snapshot.pubkey,
            owner: snapshot.owner,
            data: snapshot.data,
            slot: snapshot.slot.0,
            write_version,
            provider: snapshot.provider,
            received_at_ns: snapshot.received_at_ns,
        })?;
    }
    Ok(keys
        .iter()
        .filter(|key| !returned.contains(key))
        .copied()
        .collect())
}

fn is_fatal_state_error(err: &ArbError) -> bool {
    matches!(
        err,
        ArbError::State(StateError::Uncertain) | ArbError::State(StateError::ForkDetected { .. })
    )
}

fn is_incoherent_snapshot_error(err: &ArbError) -> bool {
    matches!(
        err,
        ArbError::Snapshot(SnapshotRejection::Incoherent { .. })
    )
}

fn log_cycle_report(report: &CycleReport) {
    match &report.outcome {
        ExecutionOutcome::Submitted {
            signature,
            units_consumed,
        } => {
            info!(
                signature = %signature,
                units = units_consumed,
                loan_amount = report.loan_amount,
                gross_profit_raw = report.gross_profit_raw,
                net_profit_raw = report.net_profit_raw,
                cost_lamports = report.cost_lamports,
                priority_fee_lamports = report.priority_fee_lamports,
                tip_lamports = report.tip_lamports,
                optimization_elapsed_ns = report.optimization_elapsed_ns,
                candidates_evaluated = report.candidates_evaluated,
                candidates_infeasible = report.candidates_infeasible,
                pool_a = %report.loop_def.pool_a,
                pool_b = %report.loop_def.pool_b,
                "transaction submitted"
            );
        }
        ExecutionOutcome::BundleSubmitted {
            bundle_id,
            signature,
            units_consumed,
        } => {
            info!(
                bundle_id = %bundle_id,
                signature = %signature,
                units = units_consumed,
                loan_amount = report.loan_amount,
                gross_profit_raw = report.gross_profit_raw,
                net_profit_raw = report.net_profit_raw,
                cost_lamports = report.cost_lamports,
                priority_fee_lamports = report.priority_fee_lamports,
                tip_lamports = report.tip_lamports,
                optimization_elapsed_ns = report.optimization_elapsed_ns,
                candidates_evaluated = report.candidates_evaluated,
                candidates_infeasible = report.candidates_infeasible,
                pool_a = %report.loop_def.pool_a,
                pool_b = %report.loop_def.pool_b,
                "bundle dispatched with locally extracted V1 signature; verify Jito correlation and finalized signature"
            );
        }
        ExecutionOutcome::SimulatedOnly {
            units_consumed,
            reason,
        } => {
            info!(
                units = units_consumed,
                reason = %reason,
                loan_amount = report.loan_amount,
                gross_profit_raw = report.gross_profit_raw,
                net_profit_raw = report.net_profit_raw,
                cost_lamports = report.cost_lamports,
                priority_fee_lamports = report.priority_fee_lamports,
                tip_lamports = report.tip_lamports,
                optimization_elapsed_ns = report.optimization_elapsed_ns,
                candidates_evaluated = report.candidates_evaluated,
                candidates_infeasible = report.candidates_infeasible,
                pool_a = %report.loop_def.pool_a,
                pool_b = %report.loop_def.pool_b,
                "profitable plan simulated (no submission)"
            );
        }
    }
}

/// Loads a signing keypair from a JSON file (solana-keygen format: a JSON
/// array of 64 bytes) as a v1-line `KeypairV1`.
fn load_keypair(path: &str) -> ArbResult<KeypairV1> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "keypair_path",
            reason: format!("failed to read keypair file: {e}"),
        })
    })?;
    let bytes: Vec<u8> = serde_json::from_str(&raw).map_err(|e| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "keypair_path",
            reason: format!("keypair file is not a JSON byte array: {e}"),
        })
    })?;
    keypair_v1_from_bytes(&bytes)
}

/// Strips any query string (which may carry provider API keys) before logging.
fn redacted_url(url: &str) -> String {
    arb_provider::probe::redact_url(url)
}

/// Primary HTTP endpoint plus ordered, de-duplicated failovers from config.
fn rpc_pool(config: &arb_config::Config) -> ArbResult<Vec<String>> {
    let primary = config.rpc_http_url.clone().ok_or_else(|| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "rpc_http_url",
            reason: "required: the engine needs an RPC endpoint".into(),
        })
    })?;
    let mut urls = vec![primary];
    for url in &config.rpc_http_fallback_urls {
        if !urls.contains(url) {
            urls.push(url.clone());
        }
    }
    Ok(urls)
}

/// Ceiling for the single primary-endpoint probe at startup. Bounded so a dead
/// endpoint cannot stall boot; the whole pool is checked on demand with
/// `--probe-rpc`.
const STARTUP_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// `RPC_PROBE_TIMEOUT_MS` (default 10s, clamped to 0.5-30s) bounds each
/// `--probe-rpc` request; slow links need more than the startup budget.
fn probe_timeout_from_env() -> Duration {
    let ms = std::env::var("RPC_PROBE_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(10_000)
        .clamp(500, 30_000);
    Duration::from_millis(ms)
}

/// Read-only check over the configured HTTP pool: confirms each endpoint
/// answers `getEpochInfo` and reports the cluster clock it observed, so a
/// stalled or stale node is visible before it is trusted for quotes. Failures
/// are warnings, not fatal errors: the provider registry already fails over per
/// fetch, and offline/simulate-only mode must remain usable.
fn probe_rpc_endpoints(urls: &[String], timeout: Duration) {
    for (index, url) in urls.iter().enumerate() {
        let started = Instant::now();
        match arb_provider::probe::RpcProbe::new(url.clone())
            .with_timeout(timeout)
            .epoch_info()
        {
            Ok(info) => info!(
                provider = index + 1,
                endpoint = %redacted_url(url),
                slot = info.absolute_slot,
                block_height = info.block_height,
                epoch = info.epoch,
                slot_index = info.slot_index,
                slots_in_epoch = info.slots_in_epoch,
                slots_remaining = info.slots_remaining(),
                epoch_progress_bps = info.epoch_progress_bps(),
                latency_ms = started.elapsed().as_millis() as u64,
                "RPC endpoint healthy (getEpochInfo)"
            ),
            Err(error) => warn!(
                provider = index + 1,
                endpoint = %redacted_url(url),
                latency_ms = started.elapsed().as_millis() as u64,
                error = %error,
                "RPC endpoint probe failed; continuing with the failover pool"
            ),
        }
    }
}

fn new_rpc(url: &str) -> RpcClient {
    RpcClient::new_with_commitment(url.to_string(), CommitmentConfig::confirmed())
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

#[cfg(test)]
mod rpc_provider_tests {
    use super::*;

    #[test]
    fn provider_ids_never_include_query_or_userinfo_credentials() {
        for url in [
            "https://rpc.example/path?api-key=secret",
            "https://rpc.example?api-key=secret",
            "https://user:password@rpc.example/path",
        ] {
            let id = rpc_provider_id(url);
            assert_eq!(id.to_string(), "http:rpc.example");
            assert!(!id.to_string().contains("secret"));
            assert!(!id.to_string().contains("password"));
        }
    }
}
