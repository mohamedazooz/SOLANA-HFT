//! Process bootstrap: config resolution, CONFIG_DUMP, auto-discovery,
//! pooled RPC/transport wiring, EnvKeypair/FileKeypair loading, SignerPolicy,
//! durable-ledger recovery, and `Bot` assembly.

use crate::submission_journal::SubmissionJournal;
use arb_config::{Cluster, Config, SignerBackend};
use arb_errors::{ArbError, ArbResult, ConfigError};
use arb_executor::engine::Engine;
use arb_executor::landing::LandingTracker;
use arb_executor::metrics::Metrics;
use arb_executor::priority_fee::PriorityFeeSource;
use arb_executor::LandingDecision;
use arb_executor::{
    ExecutionPolicy, Executor, JitoBundleDispatcher, SubmissionIntentSink, Submitter,
};
use arb_ingestion::{DedupTracker, IngestionPipeline};
use arb_kamino_klend::KaminoKlendAdapter;
use arb_provider::AccountFetcher;
use arb_state::AccountStore;
use arb_strategy::costs::WSOL_MINT;
use arb_strategy::risk::{KillSwitch, PoolExposureLedger, RiskLedger, TRADE_WINDOW_MS};
use arb_strategy::ArbLoop;
use arb_tx::{KeypairSignerTrait, SignerPolicy};
use solana_pubkey::Pubkey;
use solana_sdk::commitment_config::CommitmentConfig;
use std::collections::HashSet;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};

use crate::bot::Bot;
use crate::metrics_server::spawn_metrics_server;
use crate::realized_pnl_ledger::RealizedPnlLedger;
use crate::router::build_dex_router_from_config;
use crate::rpc::{
    build_pooled_transport, load_keypair, load_keypair_from_env, new_rpc, new_rpc_with_commitment,
    probe_rpc_endpoints, probe_timeout_from_env, redacted_url, rpc_pool, rpc_provider_id,
    FailoverRpcFetcher, JitoTipFloorSource, RpcFetcher, RpcLandingStatusSource,
    RpcPriorityFeeSource,
};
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
    pub(crate) _grpc_worker: Option<std::thread::JoinHandle<()>>,
}

fn inventory_has_pools(path: &str) -> ArbResult<bool> {
    let raw = std::fs::read_to_string(path).map_err(|err| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: format!("failed to read {path}: {err}"),
        })
    })?;
    let val: serde_json::Value = serde_json::from_str(&raw).map_err(|err| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: format!("inventory is not JSON: {err}"),
        })
    })?;
    Ok(val
        .get("pools")
        .and_then(serde_json::Value::as_array)
        .is_some())
}

fn load_discovered_loops(
    path: &str,
    _max_pools_per_dex: usize,
) -> ArbResult<Vec<arb_config::ArbLoopSpec>> {
    let raw = std::fs::read_to_string(path)?;
    let val: serde_json::Value = serde_json::from_str(&raw)?;
    // The scanner already kept the top pools per DEX. A second prefix cut
    // here would drop later venues, so every scanned route is loaded.
    if let Ok(loops) = serde_json::from_value::<Vec<arb_config::ArbLoopSpec>>(val.clone()) {
        return Ok(loops);
    }
    if let Some(arr) = val
        .pointer("/strategy/loops")
        .and_then(serde_json::Value::as_array)
    {
        let mut out = Vec::new();
        for item in arr {
            let spec: arb_config::ArbLoopSpec = serde_json::from_value(item.clone())?;
            out.push(spec);
        }
        return Ok(out);
    }
    if let Some(arr) = val
        .get("candidate_routes")
        .and_then(serde_json::Value::as_array)
    {
        let parse_pk = |v: &serde_json::Value| -> ArbResult<Pubkey> {
            if let Some(s) = v.as_str() {
                Pubkey::from_str(s).map_err(|e| {
                    ArbError::Config(ConfigError::InvalidValue {
                        field: "DISCOVERY_INVENTORY_FILE",
                        reason: format!("invalid pubkey {s}: {e}"),
                    })
                })
            } else if let Some(bytes) = v.as_array() {
                let raw: Vec<u8> = bytes
                    .iter()
                    .filter_map(|x| x.as_u64().and_then(|n| u8::try_from(n).ok()))
                    .collect();
                Pubkey::try_from(raw.as_slice()).map_err(|_| {
                    ArbError::Config(ConfigError::InvalidValue {
                        field: "DISCOVERY_INVENTORY_FILE",
                        reason: "invalid pubkey byte array".into(),
                    })
                })
            } else {
                Err(ArbError::Config(ConfigError::InvalidValue {
                    field: "DISCOVERY_INVENTORY_FILE",
                    reason: "unsupported pubkey encoding".into(),
                }))
            }
        };
        let mut out = Vec::new();
        for route in arr {
            out.push(arb_config::ArbLoopSpec {
                flash_reserve: parse_pk(&route["flash_reserve"])?,
                loan_mint: parse_pk(&route["loan_mint"])?,
                pool_a: parse_pk(&route["pool_a"])?,
                pool_b: parse_pk(&route["pool_b"])?,
            });
        }
        return Ok(out);
    }
    Err(ArbError::Config(ConfigError::InvalidValue {
        field: "DISCOVERY_INVENTORY_FILE",
        reason: "expected loop array, config.strategy.loops, or scan_multi candidate_routes".into(),
    }))
}

pub(crate) fn bootstrap(
    args: &Args,
    audit: Arc<crate::audit::AuditLogger>,
) -> ArbResult<Option<Runtime>> {
    if let Some(reason) = &args.kill_switch_engage {
        let cfg = Config::load_or_default(args.config.as_deref())?;
        let path = cfg
            .runtime
            .kill_switch_file
            .as_deref()
            .unwrap_or("data/kill-switch.flag");
        if let Some(parent) = std::path::Path::new(path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, format!("{reason}\n"))?;
        println!("kill switch marker written to {path}: {reason}");
        return Ok(None);
    }
    if let Some(reason) = &args.kill_switch_reset {
        let cfg = Config::load_or_default(args.config.as_deref())?;
        let path = cfg
            .runtime
            .kill_switch_file
            .as_deref()
            .unwrap_or("data/kill-switch.flag");
        if std::path::Path::new(path).exists() {
            std::fs::remove_file(path)?;
        }
        println!("kill switch marker cleared at {path}: {reason}");
        return Ok(None);
    }

    let mut config = Config::load_or_default(args.config.as_deref())?;
    if Config::should_dump_from_env() {
        println!(
            "{}",
            serde_json::to_string_pretty(&config.dump_redacted_summary())?
        );
        return Ok(None);
    }

    let mut read_only_probe_ran = false;
    if args.probe_rpc {
        probe_rpc_endpoints(&rpc_pool(&config)?, probe_timeout_from_env());
        read_only_probe_ran = true;
    }
    if args.probe_jito {
        if config.cluster != Cluster::Testnet {
            return Err(ArbError::Config(ConfigError::InvalidValue {
                field: "--probe-jito",
                reason: "Jito probe is restricted to SOLANA_CLUSTER=testnet; Mainnet and Devnet endpoints are never selected by this flag".into(),
            }));
        }
        let dispatcher = JitoBundleDispatcher::new(config.jito.block_engine_url.clone())
            .with_fallback_urls(config.jito.block_engine_fallback_urls.clone());
        let tip_accounts = dispatcher.get_tip_accounts()?;
        if tip_accounts.is_empty() {
            return Err(ArbError::Executor(
                "Jito Testnet getTipAccounts returned an empty account list".into(),
            ));
        }
        info!(
            cluster = ?config.cluster,
            endpoint = %redacted_url(&config.jito.block_engine_url),
            fallback_endpoints = config.jito.block_engine_fallback_urls.len(),
            tip_accounts = tip_accounts.len(),
            "read-only Jito Testnet Block Engine probe passed"
        );
        read_only_probe_ran = true;
    }
    if read_only_probe_ran {
        return Ok(None);
    }

    let inv_path = config
        .discovery
        .inventory_file
        .clone()
        .or_else(|| std::env::var("SCAN_INVENTORY_FILE").ok())
        .filter(|path| !path.trim().is_empty())
        .unwrap_or_else(|| "data/discovery-inventory.json".to_string());
    if config.strategy.loops.is_empty() && !std::path::Path::new(&inv_path).exists() {
        info!(path = %inv_path, pages = config.discovery.max_pages, "fetching discovery inventory");
        crate::universe::fetch_and_write(&inv_path, config.discovery.max_pages, config.cluster)?;
    }
    if std::path::Path::new(&inv_path).exists() {
        crate::universe::validate_inventory_cluster_file(&inv_path, config.cluster)?;
    }
    if config.strategy.loops.is_empty() {
        config.strategy.loops = if inventory_has_pools(&inv_path)? {
            crate::universe::loops_from_inventory_file(
                &inv_path,
                config.discovery.max_pools_per_dex,
            )?
        } else {
            load_discovered_loops(&inv_path, config.discovery.max_pools_per_dex)?
        };
        config = config.validate()?;
        info!(
            count = config.strategy.loops.len(),
            source = %inv_path,
            "built two-leg loops from discovery inventory"
        );
    }

    // Load the broader route graph even when two-leg loops were configured by
    // hand. A pool does not need a duplicate pair to be a valid middle hop.
    let route_universe_limit = std::env::var("SCAN_MAX_POOLS_PER_DEX")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(config.discovery.max_pools_per_dex);
    let (pool_universe, flash_reserves) = if std::path::Path::new(&inv_path).exists() {
        match std::fs::read_to_string(&inv_path)
            .map_err(ArbError::from)
            .and_then(|raw| crate::universe::parse_inventory(&raw))
        {
            Ok((pools, reserves)) => {
                let pool_universe =
                    crate::universe::select_route_universe(pools, route_universe_limit);
                let flash_reserves =
                    crate::universe::select_route_starts(&pool_universe, &reserves);
                info!(
                    source = %inv_path,
                    inventory_pools = pool_universe.len(),
                    flash_reserve_starts = flash_reserves.len(),
                    per_dex_limit = route_universe_limit,
                    "loaded full multi-hop pool universe and Kamino starts"
                );
                (pool_universe, flash_reserves)
            }
            Err(err) => {
                warn!(error = %err, source = %inv_path, "full route universe unavailable; falling back to configured loop pools");
                (Vec::new(), Vec::new())
            }
        }
    } else {
        (Vec::new(), Vec::new())
    };
    let risk = config.risk.clone();
    let strategy = config.strategy.clone();
    let app_mode = config.app_mode;
    let policy = ExecutionPolicy {
        app_mode,
        enable_live_submit: config.enable_live_submit,
    };

    if strategy.loops.is_empty() {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "strategy.loops",
            reason: "no arbitrage loops configured (set LOOPS_FILE, LOOPS_JSON, or DISCOVERY_MODE=auto with DISCOVERY_INVENTORY_FILE)".into(),
        }));
    }

    let rpc_urls = rpc_pool(&config)?;
    let rpc_url = rpc_urls[0].clone();
    let landing = policy.decide();
    if landing == LandingDecision::LiveSubmit {
        warn!(
            cluster = ?config.cluster,
            app_mode = ?app_mode,
            signer = ?config.signer_backend,
            "LIVE SUBMISSION ENABLED BY CONFIGURATION: real funds are at risk; every submission remains gated by the kill switch, risk admission, signer policy, and the submission journal"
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
    let transport = build_pooled_transport(rpc_urls.clone(), &config.runtime)?;
    let rpc_timeout = Duration::from_millis(config.runtime.rpc_request_timeout_ms);
    let account_fetchers: Vec<Box<dyn AccountFetcher>> = rpc_urls
        .iter()
        .map(|url| {
            Box::new(RpcFetcher {
                rpc: new_rpc(url, rpc_timeout),
                provider: rpc_provider_id(url),
                commitment: CommitmentConfig::confirmed(),
            }) as Box<dyn AccountFetcher>
        })
        .collect();
    let fetcher = FailoverRpcFetcher::new(
        account_fetchers,
        config.runtime.rpc_max_failures_before_cooldown,
        config.runtime.rpc_cooldown_ms,
    )?;
    info!(
        account_rpc_providers = rpc_urls.len(),
        execution_rpc = %redacted_url(&rpc_url),
        "pooled HTTP RPC transport configured (WebSocket capture remains independent)"
    );
    probe_rpc_endpoints(
        &rpc_urls[..1],
        Duration::from_millis(config.runtime.startup_probe_timeout_ms),
    );
    let finalized_fetcher = RpcFetcher {
        rpc: new_rpc_with_commitment(&rpc_url, CommitmentConfig::finalized(), rpc_timeout),
        provider: ProviderId::new("rpc-finalized"),
        commitment: CommitmentConfig::finalized(),
    };
    let metrics = Arc::new(Metrics::new());
    let risk_ledger = Arc::new(RiskLedger::new(now_ms()));
    let pool_exposure = Arc::new(PoolExposureLedger::new());

    let mut ws_endpoints: Vec<String> = config.ws_url.clone().into_iter().collect();
    ws_endpoints.extend(config.ws_fallback_urls.iter().cloned());
    if ws_endpoints.is_empty() {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "WS_URL",
            reason: "required: configure one primary WebSocket endpoint".into(),
        }));
    }
    let Some(primary_ws_endpoint) = ws_endpoints.first() else {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "WS_URL",
            reason: "required: configure one primary WebSocket endpoint".into(),
        }));
    };
    info!(
        websocket_providers = ws_endpoints.len(),
        websocket_primary = %redacted_url(primary_ws_endpoint),
        pipeline_capacity = config.runtime.pipeline_capacity,
        "WebSocket pubsub endpoints configured (HTTP RPC pool remains separate)"
    );
    let mut feed =
        crate::feed::ShardedAccountFeed::connect(ws_endpoints, config.runtime.pipeline_capacity)?
            .with_grpc_feed_budget(
                config.runtime.grpc_event_reserve_min,
                config.runtime.grpc_event_reserve_bps,
            );
    let mut grpc_worker = None;
    let mut grpc_tx = None;
    let mut grpc_tracked_keys = None;
    if config.runtime.grpc_endpoint.is_some() {
        let (tx, grpc_rx) = crossbeam_channel::bounded(config.runtime.pipeline_capacity.max(64));
        feed = feed.with_grpc_updates(grpc_rx);
        grpc_tx = Some(tx);
        grpc_tracked_keys = Some(Arc::new(std::sync::RwLock::new(
            std::collections::BTreeSet::new(),
        )));
    }

    let keypair = match config.signer_backend {
        SignerBackend::FileKeypair => {
            let path = config
                .keypair_path
                .as_deref()
                .ok_or(ArbError::Config(ConfigError::LiveModeIncomplete))?;
            Some(load_keypair(path)?)
        }
        SignerBackend::EnvKeypair => {
            let var_name = config
                .signer_keypair_env
                .as_deref()
                .unwrap_or("SIGNER_KEYPAIR_JSON");
            Some(load_keypair_from_env(var_name)?)
        }
        SignerBackend::Disabled => {
            info!("signer backend disabled; quotes continue and submission waits for a configured signer");
            None
        }
    };
    if let Some(loaded) = &keypair {
        let keypair_pubkey = Pubkey::new_from_array(loaded.pubkey().to_bytes());
        if let Some(wallet) = config.wallet_pubkey {
            if wallet != keypair_pubkey {
                return Err(ArbError::Config(ConfigError::InvalidValue {
                    field: "wallet_pubkey",
                    reason: format!("does not match loaded keypair {keypair_pubkey}"),
                }));
            }
        }
        info!(wallet = %keypair_pubkey, backend = ?config.signer_backend, "signing material loaded");
    }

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
            transport: Arc::clone(&transport),
            rpc_url: rpc_url.clone(),
            keypair,
            skip_preflight: config.runtime.skip_preflight_on_send,
        }) as Box<dyn Submitter>
    });
    let simulator = Box::new(RpcSimulator {
        transport: Arc::clone(&transport),
    });
    let blockhash_source = RpcBlockhashSource::new(Arc::clone(&transport));

    let kill_switch = KillSwitch::new();
    let mut executor = Executor::new(policy, simulator, submitter, kill_switch.clone_handle())
        .with_submission_intent_sink(submission_intent_sink)
        .with_min_blockhash_margin(config.runtime.min_blockhash_margin);

    let mut allowed_programs = config.signer_allowed_programs.clone();
    if allowed_programs.is_empty() && landing == LandingDecision::LiveSubmit {
        allowed_programs = vec![
            config.kamino.program_id,
            config.meteora.program_id,
            config.damm.program_id,
            config.raydium.cpmm_program_id,
            config.raydium.clmm_program_id,
        ];
    }
    if landing == LandingDecision::LiveSubmit {
        // Token-account lifecycle instructions are part of the atomic route:
        // ATA create before borrow, classic SPL close after repay. Keep these
        // protocol-owned programs allowlisted even when venue programs came
        // from an explicit config list; user-supplied programs remain gated.
        let required_lifecycle_programs = [
            Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL"),
            spl_token::ID,
        ];
        for program in required_lifecycle_programs {
            if !allowed_programs.contains(&program) {
                allowed_programs.push(program);
            }
        }
    }
    if !allowed_programs.is_empty() || landing == LandingDecision::LiveSubmit {
        executor = executor.with_signer_policy(SignerPolicy {
            allowed_programs,
            allowed_tip_accounts: config.jito.tip_accounts.clone(),
            max_tx_value_lamports: config.signer_max_tx_value_lamports,
            max_priority_fee_lamports: risk.max_priority_fee_lamports,
            max_tip_lamports: risk.max_tip_lamports,
        });
    }

    if config.jito.bundle_enabled {
        info!(
            block_engine = %config.jito.block_engine_url,
            fallbacks = config.jito.block_engine_fallback_urls.len(),
            tip_accounts = config.jito.tip_accounts.len(),
            "jito bundle dispatch enabled"
        );
        let mut dispatcher = JitoBundleDispatcher::new(config.jito.block_engine_url.clone())
            .with_fallback_urls(config.jito.block_engine_fallback_urls.clone());
        if let (Some(url), Some(uuid)) = (&config.jito.dbi_url, &config.jito.dbi_auth_uuid) {
            info!(dbi_endpoint = %redacted_url(url), "BAM DBI large-v1 bundle route configured");
            dispatcher = dispatcher.with_dbi(url.clone(), uuid.expose_secret().to_owned());
        }
        executor = executor.with_bundle_dispatcher(Box::new(dispatcher));
    }

    let dex_router = build_dex_router_from_config(&config)?;
    let feed_programs: Vec<Pubkey> = dex_router
        .adapters()
        .iter()
        .map(|adapter| adapter.program_id())
        .collect();
    let dex: Arc<dyn arb_protocol_interface::DexAdapter> = Arc::new(dex_router);
    let kamino_adapter = KaminoKlendAdapter::new(config.kamino.program_id, risk.max_slot_skew)
        .with_minimum_flash_loan_fee_sf(config.kamino.minimum_flash_loan_fee_sf)?;
    let flash: Arc<dyn arb_protocol_interface::FlashLoanSource> = Arc::new(kamino_adapter.clone());
    let store = Arc::new(AccountStore::new());
    let mut engine_strategy = strategy.clone();
    let engine_tip_accounts = if config.jito.bundle_enabled {
        config.jito.tip_accounts.clone()
    } else {
        engine_strategy.jito_tip_profit_bps = None;
        Vec::new()
    };
    let landing_tracker = Arc::new(LandingTracker::with_fee_bucket_lamports(
        config.strategy.landing_ewma_alpha_bps,
        config.strategy.landing_min_samples,
        config.strategy.landing_fee_bucket_lamports,
    ));
    let mut engine = Engine::new(
        Arc::clone(&dex),
        Arc::clone(&flash),
        Arc::clone(&store),
        risk.clone(),
        engine_strategy,
        executor,
        engine_tip_accounts,
    )
    .with_priority_fee_source(Arc::new(RpcPriorityFeeSource {
        transport: Arc::clone(&transport),
        refresh_ms: config.strategy.priority_fee_refresh_ms,
        cache: std::sync::Mutex::new(None),
    }) as Arc<dyn PriorityFeeSource>)
    .with_risk_ledger(Arc::clone(&risk_ledger))
    .with_pool_exposure(pool_exposure)
    .with_landing_tracker(Arc::clone(&landing_tracker))
    .with_signature_fee_policy(
        config.runtime.lamports_per_signature,
        config.runtime.max_lamports_per_signature,
    )
    .with_dont_front_account(config.jito.dont_front_account);

    if config.jito.bundle_enabled {
        engine = engine.with_tip_floor_source(Arc::new(JitoTipFloorSource::new()));
    }

    let landing_source = RpcLandingStatusSource::new(
        Arc::clone(&transport),
        if config.jito.bundle_enabled {
            Some(config.jito.block_engine_url.clone())
        } else {
            None
        },
    );
    if let Some(bind) = &config.strategy.metrics_bind {
        spawn_metrics_server(
            bind,
            Arc::clone(&metrics),
            config.runtime.metrics_read_timeout_ms,
            config.runtime.metrics_write_timeout_ms,
        )?;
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
    engine = engine.with_price_oracle(Arc::new(crate::oracle::KaminoSnapshotOracle::new(
        Arc::clone(&store),
        kamino_adapter,
        &loops,
        &flash_reserves,
        strategy.max_price_age_ms,
    )));

    let mut tracked_keys: Vec<Pubkey> = vec![solana_sdk::sysvar::clock::ID];
    let mut tracked_key_set: HashSet<Pubkey> = HashSet::from([solana_sdk::sysvar::clock::ID]);
    for loop_def in &loops {
        for key in [
            loop_def.flash_reserve,
            loop_def.loan_mint,
            loop_def.pool_a,
            loop_def.pool_b,
        ] {
            if tracked_key_set.insert(key) {
                tracked_keys.push(key);
            }
        }
    }
    // Keep all Kamino reserve-price candidates hot so the oracle can select the
    // freshest consensus-time price for WSOL and any loan mint.
    let mut wsol_price_reserves = 0usize;
    for reserve in &flash_reserves {
        if reserve.mint == WSOL_MINT {
            wsol_price_reserves += 1;
        }
        if tracked_key_set.insert(reserve.key) {
            tracked_keys.push(reserve.key);
        }
    }
    info!(
        initial_tracked_accounts = tracked_keys.len(),
        wsol_price_reserves,
        all_kamino_route_starts = flash_reserves.len(),
        inventory_pools = pool_universe.len(),
        "initial WebSocket working set prepared; all Kamino oracle candidates and route dependencies are tracked"
    );

    let pnl_path = std::env::var("HFT_REALIZED_PNL_LEDGER")
        .unwrap_or_else(|_| "data/realized-pnl-ledger.json".to_string());
    let realized_pnl_ledger = RealizedPnlLedger::open(&pnl_path).map_err(ArbError::Executor)?;
    let now = now_ms();
    let mut realized_records = realized_pnl_ledger.records();
    realized_records.sort_by_key(|record| record.block_time_ms);
    // Anchor the restored UTC-day ledger to the newer of the local clock and
    // the latest finalized on-chain settlement. If the host clock moved back
    // across midnight, future-to-host PnL records still belong to the active
    // risk day and must not disappear after a process restart.
    let risk_ledger_reference_ms = realized_records
        .last()
        .map(|record| record.block_time_ms)
        .unwrap_or(now)
        .max(now);
    let risk_ledger_day = risk_ledger_reference_ms / 86_400_000;
    for record in realized_records
        .into_iter()
        .filter(|record| record.block_time_ms / 86_400_000 == risk_ledger_day)
    {
        risk_ledger.record_realized_pnl(record.block_time_ms, record.realized_pnl_lamports);
    }
    let all_journal_records = submission_journal
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .pending();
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

    let jito_tip_accounts: Vec<String> = config
        .jito
        .tip_accounts
        .iter()
        .map(ToString::to_string)
        .collect();
    let jito_tip_allowlist: HashSet<String> = jito_tip_accounts.iter().cloned().collect();

    if let Some(keys) = grpc_tracked_keys.as_ref() {
        if let Ok(mut guard) = keys.write() {
            guard.extend(tracked_keys.iter().copied());
        }
    }
    if let (Some(tx), Some(keys)) = (grpc_tx, grpc_tracked_keys.clone()) {
        grpc_worker = crate::yellowstone_grpc::spawn_grpc_worker(&config, tx, keys);
    }

    let protected_subscription_keys = tracked_keys.iter().copied().collect();
    let mut loop_account_index: std::collections::HashMap<Pubkey, Vec<usize>> =
        std::collections::HashMap::new();
    for (idx, loop_def) in loops.iter().enumerate() {
        for key in [
            loop_def.flash_reserve,
            loop_def.loan_mint,
            loop_def.pool_a,
            loop_def.pool_b,
        ] {
            let entry = loop_account_index.entry(key).or_default();
            if !entry.contains(&idx) {
                entry.push(idx);
            }
        }
    }
    let pool_dex_map: std::collections::HashMap<Pubkey, String> = pool_universe
        .iter()
        .map(|pool| (pool.key, pool.dex.clone()))
        .collect();
    let kill_switch_file_for_tg = config.runtime.kill_switch_file.as_ref().map(PathBuf::from);
    let kill_switch_for_tg = kill_switch.clone_handle();
    let bot = Bot {
        transport,
        fetcher,
        finalized_fetcher,
        feed,
        store,
        engine,
        dedup: DedupTracker::new(),
        normalizer: arb_ingestion::MultiSourceNormalizer::new(),
        pipeline: IngestionPipeline::new(config.runtime.pipeline_capacity),
        risk,
        loops: loops.into(),
        pool_universe,
        flash_reserves,
        multi_hop_route_cursor: 0,
        protected_subscription_keys,
        subscription_last_used_cycle: std::collections::HashMap::new(),
        multi_hop_cycle_count: 0,
        tracked_keys,
        tracked_key_set,
        optional_keys: HashSet::new(),
        dirty_keys: HashSet::new(),
        all_loops_dirty: true,
        loop_account_index,
        cycle_sweep_counter: 0,
        grpc_tracked_keys,
        write_version_counter: AtomicU64::new(0),
        kill_switch,
        kill_switch_file: config.runtime.kill_switch_file.map(PathBuf::from),
        kill_switch_auto_reset_after_secs: config.runtime.kill_switch_auto_reset_after_secs,
        max_data_loss_secs: config.runtime.max_data_loss_secs,
        poll: Duration::from_millis(args.poll_ms.unwrap_or(config.runtime.poll_ms)),
        max_feed_events_per_tick: config.runtime.max_feed_events_per_tick,
        max_consecutive_failures: args.max_consecutive_failures,
        landing_source,
        landing_tracker,
        landing_poll_interval_ms: config.runtime.landing_poll_interval_ms,
        max_landing_polls_per_tick: config.runtime.max_landing_polls_per_tick,
        metrics,
        pending: recovered_pending,
        submission_journal,
        realized_pnl_ledger,
        risk_ledger,
        wallet,
        jito_bundle_enabled: config.jito.bundle_enabled,
        jito_block_engine_url: config.jito.block_engine_url.clone(),
        jito_tip_accounts,
        jito_tip_allowlist,
        telegram: std::sync::Mutex::new(crate::telegram::TelegramReporter::from_env()),
        live_prices: std::sync::Mutex::new(Vec::new()),
        last_live_prices_slot: None,
        jito_tip_refresh_secs: config.jito.tip_accounts_refresh_secs,
        last_jito_tip_refresh: Instant::now()
            .checked_sub(Duration::from_secs(config.jito.tip_accounts_refresh_secs))
            .unwrap_or_else(Instant::now),
        last_pending_poll_ms: 0,
        cycles_since_reconcile: 0,
        audit,
        pool_bundle_cache: Default::default(),
        eval_parallelism: config.strategy.eval_parallelism,
        pending_exposures: std::collections::HashMap::new(),
        consecutive_reconcile_divergences: 0,
        started_at: Instant::now(),
        app_mode: format!("{:?}", app_mode),
        cluster: format!("{:?}", config.cluster),
        live_submit_enabled: landing == LandingDecision::LiveSubmit,
        pool_dex_map,
        live_submit_budget: match args.max_live_submits {
            Some(max) => crate::live_submit::LiveSubmitBudget::limited(max),
            None => crate::live_submit::LiveSubmitBudget::unlimited(),
        },
        max_runtime: args.max_runtime_secs.map(Duration::from_secs),
        search_started_at: Instant::now(),
        budget_exhausted_at: None,
    };
    let initial_snapshot = bot.dashboard_snapshot(0);
    if let Ok(mut tg) = bot.telegram.lock() {
        tg.start_dashboard(
            initial_snapshot,
            kill_switch_for_tg,
            kill_switch_file_for_tg,
        );
    }

    let cycle_limit = if args.once { Some(1) } else { args.max_cycles };
    Ok(Some(Runtime {
        bot,
        blockhash_source,
        wallet,
        feed_programs,
        cycle_limit,
        _grpc_worker: grpc_worker,
    }))
}
