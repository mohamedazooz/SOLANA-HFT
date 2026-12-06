//! Process bootstrap: config resolution, transport wiring, engine and
//! executor construction, durable-ledger recovery, and `Bot` assembly.

use crate::submission_journal::SubmissionJournal;
use arb_config::{Config, SignerBackend};
use arb_errors::{ArbError, ArbResult, ConfigError};
use arb_executor::engine::Engine;
use arb_executor::landing::LandingTracker;
use arb_executor::metrics::Metrics;
use arb_executor::priority_fee::PriorityFeeSource;
use arb_executor::LandingDecision;
use arb_executor::{
    ExecutionPolicy, Executor, JitoBundleDispatcher, SubmissionIntentSink, Submitter,
};
use arb_ingestion::{DedupTracker, IngestionPipeline, SolanaWebSocketProvider};
use arb_kamino_klend::KaminoKlendAdapter;
use arb_provider::AccountFetcher;
use arb_state::AccountStore;
use arb_strategy::risk::{KillSwitch, RiskLedger, TRADE_WINDOW_MS};
use arb_strategy::ArbLoop;
use arb_tx::KeypairSignerTrait;
use solana_pubkey::Pubkey;
use solana_sdk::commitment_config::CommitmentConfig;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};

use crate::bot::Bot;
use crate::metrics_server::spawn_metrics_server;
use crate::realized_pnl_ledger::RealizedPnlLedger;
use crate::router::build_dex_router;
use crate::rpc::{
    load_keypair, new_rpc, new_rpc_with_commitment, probe_rpc_endpoints, probe_timeout_from_env,
    rpc_pool, rpc_provider_id, FailoverRpcFetcher, RpcFetcher, RpcLandingStatusSource,
    RpcPriorityFeeSource,
};
use crate::rpc::{redacted_url, STARTUP_PROBE_TIMEOUT};
use crate::transports::{
    DurableSubmissionObserver, KeypairSubmitter, RpcBlockhashSource, RpcSimulator,
};
use crate::util::now_ms;
use crate::Args;
use arb_types::ProviderId;

/// Everything the lifecycle loop needs after bootstrap.
pub(crate) struct Runtime {
    pub(crate) bot: Bot,
    pub(crate) blockhash_source: RpcBlockhashSource,
    pub(crate) wallet: Pubkey,
    pub(crate) feed_programs: Vec<Pubkey>,
    pub(crate) cycle_limit: Option<u64>,
}

pub(crate) fn bootstrap(
    args: &Args,
    audit: Arc<crate::audit::AuditLogger>,
) -> ArbResult<Option<Runtime>> {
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
        return Ok(None);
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

    let bot = Bot {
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
        audit,
    };

    let cycle_limit = if args.once { Some(1) } else { args.max_cycles };
    Ok(Some(Runtime {
        bot,
        blockhash_source,
        wallet,
        feed_programs,
        cycle_limit,
    }))
}
