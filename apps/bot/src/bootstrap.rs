//! Process bootstrap: config resolution, CONFIG_DUMP, auto-discovery,
//! pooled RPC/transport wiring, EnvKeypair/FileKeypair loading, SignerPolicy,
//! durable-ledger recovery, and `Bot` assembly.

use crate::submission_journal::SubmissionJournal;
use arb_config::{Cluster, Config, SignerBackend};
use arb_errors::{ArbError, ArbResult, ConfigError};
use arb_executor::engine::Engine;
use arb_executor::landing::LandingTracker;
use arb_executor::metrics::Metrics;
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
    build_pooled_transport, load_keypair, load_keypair_from_env, probe_rpc_endpoints,
    probe_timeout_from_env, redacted_url, rpc_pool, rpc_provider_id, shared_jito_tip_floor_source,
    start_shared_jito_tip_floor_refresh, FailoverRpcFetcher, RpcFetcher, RpcLandingStatusSource,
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
    let warmup_started_at = Instant::now();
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

    let mut rpc_urls = rpc_pool(&config)?;
    let configured_primary_rpc = rpc_urls[0].clone();
    if rpc_urls.len() > 1 {
        rpc_urls = rank_rpc_urls_by_health_and_latency(&rpc_urls, Duration::from_secs(3));
    }
    let rpc_url = rpc_urls[0].clone();
    let transport = build_pooled_transport(rpc_urls.clone(), &config.runtime)?;
    let mut account_fetchers: Vec<Box<dyn AccountFetcher>> = Vec::with_capacity(rpc_urls.len());
    for url in &rpc_urls {
        let per_provider_transport = build_pooled_transport(vec![url.clone()], &config.runtime)?;
        account_fetchers.push(Box::new(RpcFetcher::new(
            per_provider_transport,
            rpc_provider_id(url),
            CommitmentConfig::processed(),
        )) as Box<dyn AccountFetcher>);
    }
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
    let finalized_fetcher = RpcFetcher::new(
        Arc::clone(&transport),
        ProviderId::new("rpc-finalized"),
        CommitmentConfig::finalized(),
    );
    let kamino_adapter =
        KaminoKlendAdapter::new(config.kamino.program_id, config.risk.max_slot_skew)
            .with_minimum_flash_loan_fee_sf(config.kamino.minimum_flash_loan_fee_sf)?;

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
    let parsed_inventory = if std::path::Path::new(&inv_path).exists()
        && inventory_has_pools(&inv_path)?
    {
        match std::fs::read_to_string(&inv_path)
            .map_err(ArbError::from)
            .and_then(|raw| crate::universe::parse_inventory(&raw))
        {
            Ok((pools, reserves)) => {
                let ranked_reserves =
                    rank_inventory_reserves_onchain(&fetcher, &kamino_adapter, &config, &reserves);
                Some((pools, ranked_reserves))
            }
            Err(err) => {
                warn!(error = %err, source = %inv_path, "inventory pool/reserve parse failed");
                None
            }
        }
    } else {
        None
    };

    if config.strategy.loops.is_empty() {
        let initial_loop_cap = match std::env::var("BOT_MAX_INITIAL_LOOPS") {
            Ok(raw) => raw.trim().parse::<usize>().map_err(|err| {
                ArbError::Config(ConfigError::InvalidValue {
                    field: "BOT_MAX_INITIAL_LOOPS",
                    reason: format!("invalid integer: {err}"),
                })
            })?,
            Err(_) if config.discovery.max_pools_per_dex == 0 => 512,
            Err(_) => 0,
        };
        config.strategy.loops = if let Some((ref pools, ref reserves)) = parsed_inventory {
            let effective_max_loops = if initial_loop_cap == 0 {
                usize::MAX
            } else {
                initial_loop_cap
            };
            let selected = crate::universe::select_routable(
                pools.clone(),
                reserves,
                config.discovery.max_pools_per_dex,
            );
            crate::universe::two_leg_loops_bounded(&selected, reserves, effective_max_loops)
                .into_iter()
                .map(|loop_def| arb_config::ArbLoopSpec {
                    flash_reserve: loop_def.flash_reserve,
                    loan_mint: loop_def.loan_mint,
                    pool_a: loop_def.pool_a,
                    pool_b: loop_def.pool_b,
                })
                .collect()
        } else if inventory_has_pools(&inv_path)? {
            crate::universe::bounded_loops_from_inventory_file(
                &inv_path,
                config.discovery.max_pools_per_dex,
                initial_loop_cap,
            )?
        } else {
            load_discovered_loops(&inv_path, config.discovery.max_pools_per_dex)?
        };
        config = config.validate()?;
        info!(
            count = config.strategy.loops.len(),
            initial_loop_cap,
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
    let (pool_universe, flash_reserves) = if let Some((pools, reserves)) = parsed_inventory {
        let pool_universe = crate::universe::select_route_universe(pools, route_universe_limit);
        let flash_reserves = crate::universe::select_route_starts(&pool_universe, &reserves);
        info!(
            source = %inv_path,
            inventory_pools = pool_universe.len(),
            flash_reserve_starts = flash_reserves.len(),
            per_dex_limit = route_universe_limit,
            "loaded full multi-hop pool universe and Kamino starts"
        );
        (pool_universe, flash_reserves)
    } else if std::path::Path::new(&inv_path).exists() {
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
        // Executor-boundary guard: mainnet live is always refused here even
        // if a config somehow reaches bootstrap (config validation also
        // rejects it). SimulateOnly on mainnet; devnet unaffected.
        cluster_is_mainnet_beta: config.cluster == arb_config::Cluster::MainnetBeta,
    };

    if strategy.loops.is_empty() {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "strategy.loops",
            reason: "no arbitrage loops configured (set LOOPS_FILE, LOOPS_JSON, or DISCOVERY_MODE=auto with DISCOVERY_INVENTORY_FILE)".into(),
        }));
    }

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
        rpc = %redacted_url(&configured_primary_rpc),
        execution_rpc = %redacted_url(&rpc_url),
        loops = strategy.loops.len(),
        landing = ?landing,
        "starting bot"
    );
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
    let ws_commitment = match config.runtime.ws_commitment {
        arb_config::WsCommitment::Confirmed => CommitmentConfig::confirmed(),
        arb_config::WsCommitment::Processed => CommitmentConfig::processed(),
    };
    info!(
        websocket_providers = ws_endpoints.len(),
        websocket_primary = %redacted_url(primary_ws_endpoint),
        pipeline_capacity = config.runtime.pipeline_capacity,
        ws_commitment = ?config.runtime.ws_commitment,
        "WebSocket pubsub endpoints configured (HTTP RPC pool remains separate)"
    );
    // The scanner is WebSocket-only: no Yellowstone/gRPC worker or reserved
    // gRPC queue capacity is started in this runtime.
    let feed = crate::feed::ShardedAccountFeed::connect_with_commitment(
        ws_endpoints,
        config.runtime.pipeline_capacity,
        ws_commitment,
    )?;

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

    let dex_router = Arc::new(build_dex_router_from_config(&config)?);
    let feed_programs: Vec<Pubkey> = dex_router
        .adapters()
        .iter()
        .map(|adapter| adapter.program_id())
        .collect();
    let dex: Arc<dyn arb_protocol_interface::DexAdapter> =
        Arc::clone(&dex_router) as Arc<dyn arb_protocol_interface::DexAdapter>;
    let flash: Arc<dyn arb_protocol_interface::FlashLoanSource> = Arc::new(kamino_adapter.clone());
    let store = Arc::new(AccountStore::new());
    let mut engine_strategy = strategy.clone();
    let engine_tip_accounts = if config.jito.bundle_enabled {
        config.jito.tip_accounts.clone()
    } else {
        engine_strategy.jito_tip_profit_bps = None;
        Vec::new()
    };
    let landing_tracker = Arc::new(match config.strategy.landing_bucket_scheme {
        arb_config::LandingBucketScheme::Fixed => LandingTracker::with_fee_bucket_lamports(
            config.strategy.landing_ewma_alpha_bps,
            config.strategy.landing_min_samples,
            config.strategy.landing_fee_bucket_lamports,
        ),
        arb_config::LandingBucketScheme::Logarithmic => LandingTracker::with_scheme(
            config.strategy.landing_ewma_alpha_bps,
            config.strategy.landing_min_samples,
            arb_executor::landing::BucketScheme::default_logarithmic(),
        ),
        arb_config::LandingBucketScheme::Hybrid => LandingTracker::with_scheme(
            config.strategy.landing_ewma_alpha_bps,
            config.strategy.landing_min_samples,
            arb_executor::landing::BucketScheme::default_hybrid(),
        ),
    });
    let confirmed_live_keys = Arc::new(std::sync::RwLock::new(HashSet::new()));
    let mut engine = Engine::new(
        Arc::clone(&dex),
        Arc::clone(&flash),
        Arc::clone(&store),
        risk.clone(),
        engine_strategy,
        executor,
        engine_tip_accounts,
    )
    .with_dex_router(Arc::clone(&dex_router))
    .with_confirmed_live_keys(Arc::clone(&confirmed_live_keys))
    .with_risk_ledger(Arc::clone(&risk_ledger))
    .with_pool_exposure(pool_exposure)
    .with_landing_tracker(Arc::clone(&landing_tracker))
    .with_signature_fee_policy(
        config.runtime.lamports_per_signature,
        config.runtime.max_lamports_per_signature,
    )
    .with_dont_front_account(config.jito.dont_front_account);

    if config.jito.bundle_enabled {
        start_shared_jito_tip_floor_refresh();
        engine = engine.with_tip_floor_source(shared_jito_tip_floor_source());
    }
    let v1_priority_estimator = Arc::new(
        arb_executor::v1_priority::V1PriorityEstimator::with_configured_caps(
            config.strategy.priority_fee_percentile_bps,
            config.strategy.v1_priority_fallback_lamports,
            config.strategy.v1_priority_min_lamports,
            config.strategy.v1_priority_min_samples,
            config.risk.max_priority_fee_lamports,
        )
        .with_max_age_slots(config.strategy.v1_priority_max_age_slots),
    );
    engine = engine.with_v1_priority_estimator(Arc::clone(&v1_priority_estimator));

    let landing_source = Arc::new(RpcLandingStatusSource::new(
        Arc::clone(&transport),
        if config.jito.bundle_enabled {
            Some(config.jito.block_engine_url.clone())
        } else {
            None
        },
    ));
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
    // Keep all WSOL Kamino reserve candidates hot so the oracle always has a
    // fresh lamport anchor, while leaving unused non-WSOL multi-hop reserves
    // to lazy multi-hop subscription instead of saturating Shard 0 at startup.
    let mut wsol_price_reserves = 0usize;
    for reserve in &flash_reserves {
        if reserve.mint == WSOL_MINT {
            wsol_price_reserves += 1;
            if tracked_key_set.insert(reserve.key) {
                tracked_keys.push(reserve.key);
            }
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
    let mut ws_pool_key_set: HashSet<Pubkey> = pool_universe.iter().map(|pool| pool.key).collect();
    for loop_def in &loops {
        ws_pool_key_set.insert(loop_def.pool_a);
        ws_pool_key_set.insert(loop_def.pool_b);
    }
    let mut ws_reserve_key_set: HashSet<Pubkey> =
        flash_reserves.iter().map(|reserve| reserve.key).collect();
    for loop_def in &loops {
        ws_reserve_key_set.insert(loop_def.flash_reserve);
    }
    let pool_dex_map: std::collections::HashMap<Pubkey, String> = pool_universe
        .iter()
        .map(|pool| (pool.key, pool.dex.clone()))
        .collect();
    let kill_switch_file_for_tg = config.runtime.kill_switch_file.as_ref().map(PathBuf::from);
    let kill_switch_for_tg = kill_switch.clone_handle();

    // Wallet ATA inventory: fetch existing SPL/Token-2022 accounts and
    // identify missing ATAs for the configured universe (loop loan mints,
    // flash-reserve mints, pool mints). Best-effort at startup: a fetch
    // failure logs a warning and the per-cycle fresh snapshot validation
    // in `cycle.rs` remains authoritative for execution. Rent tracked
    // here is never deducted from route profitability.
    let ata_universe_mints: Vec<Pubkey> = {
        let mut mints: Vec<Pubkey> = loops.iter().map(|loop_def| loop_def.loan_mint).collect();
        mints.extend(flash_reserves.iter().map(|reserve| reserve.mint));
        for pool in &pool_universe {
            mints.push(pool.mint_x);
            mints.push(pool.mint_y);
        }
        mints
    };
    let ata_universe =
        crate::ata_inventory::resolve_universe_requirements(wallet, &ata_universe_mints, &|keys| {
            fetcher
                .fetch_accounts(keys)
                .map_err(|error| error.to_string())
        });
    let ata_inventory_manager = Arc::new(crate::ata_inventory::AtaInventoryManager::new(
        wallet,
        rpc_urls.clone(),
        ata_universe,
    ));
    match ata_inventory_manager.refresh_from_rpc() {
        Ok(metrics) => {
            info!(
                active_ata_count = metrics.active_ata_count,
                dust_token_accounts = metrics.dust_token_accounts,
                wallet_locked_rent_lamports = metrics.wallet_locked_rent_lamports,
                missing_ata_creation_funding_lamports =
                    metrics.missing_ata_creation_funding_lamports,
                "wallet ATA inventory loaded at startup"
            );
            match ata_inventory_manager
                .dust_cleanup_plan(arb_tx::BASE_FEE_LAMPORTS_PER_SIGNATURE)
            {
                Ok(plan) => info!(
                    closable_empty_accounts = plan.closing.len(),
                    estimated_recoverable_rent_lamports = plan.expected_recovered_lamports,
                    kept_accounts = plan.kept.len(),
                    "dust cleanup plan computed (plan only; nothing submitted or closed automatically)"
                ),
                Err(error) => {
                    warn!(error = %error, "dust cleanup planning failed at startup; continuing without a plan")
                }
            }
        }
        Err(error) => {
            warn!(error = %error, "wallet ATA inventory startup fetch failed; continuing with empty inventory (per-cycle snapshot validation stays authoritative)")
        }
    }

    let bot_loops: Arc<[ArbLoop]> = loops.into();
    let reconciliation =
        crate::pending::ReconciliationWorker::spawn(crate::pending::ReconciliationWorkerConfig {
            transport: Arc::clone(&transport),
            status_client: landing_source,
            submission_journal: Arc::clone(&submission_journal),
            store: Arc::clone(&store),
            loops: Arc::clone(&bot_loops),
            ata_inventory: Arc::clone(&ata_inventory_manager),
            metrics: Arc::clone(&metrics),
            wallet,
            jito_bundle_enabled: config.jito.bundle_enabled,
            jito_block_engine_url: config.jito.block_engine_url.clone(),
            jito_tip_accounts: jito_tip_accounts.clone(),
            jito_tip_allowlist: jito_tip_allowlist.clone(),
            jito_tip_refresh_secs: config.jito.tip_accounts_refresh_secs,
            landing_poll_interval_ms: config.runtime.landing_poll_interval_ms,
            max_landing_polls_per_tick: config.runtime.max_landing_polls_per_tick,
        })?;

    let bot = Bot {
        transport,
        fetcher,
        finalized_fetcher,
        feed,
        store,
        engine,
        dedup: DedupTracker::new(),
        pipeline: IngestionPipeline::new(config.runtime.pipeline_capacity),
        risk,
        loops: bot_loops,
        pool_universe,
        flash_reserves,
        multi_hop_route_cursor: 0,
        cached_multi_hop_routes: None,
        protected_subscription_keys,
        subscription_last_used_cycle: std::collections::HashMap::new(),
        multi_hop_cycle_count: 0,
        ws_pool_key_set,
        ws_reserve_key_set,
        ws_tick_stats: crate::bot::WsTickRoleCounters::default(),
        tracked_keys,
        tracked_key_set,
        confirmed_live_keys,
        optional_keys: HashSet::new(),
        dirty_keys: HashSet::new(),
        all_loops_dirty: true,
        loop_account_index,
        cycle_sweep_counter: 0,
        write_version_counter: AtomicU64::new(0),
        kill_switch,
        kill_switch_file: config.runtime.kill_switch_file.map(PathBuf::from),
        kill_switch_auto_reset_after_secs: config.runtime.kill_switch_auto_reset_after_secs,
        max_data_loss_secs: config.runtime.max_data_loss_secs,
        poll: Duration::from_millis(args.poll_ms.unwrap_or(config.runtime.poll_ms)),
        max_feed_events_per_tick: config.runtime.max_feed_events_per_tick,
        max_consecutive_failures: args.max_consecutive_failures,
        reconciliation,
        landing_tracker,
        v1_priority_estimator: Some(v1_priority_estimator),
        metrics,
        pending: recovered_pending,
        submission_journal,
        realized_pnl_ledger,
        risk_ledger,
        wallet,
        ata_inventory: Arc::clone(&ata_inventory_manager),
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
        max_slot_skew: config.risk.max_slot_skew,
        slot_skew_recovery_enabled: config.runtime.slot_skew_recovery_enabled,
        slot_skew_micro_batch_max: config.runtime.slot_skew_micro_batch_max,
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
    info!(
        warmup_total_ms = warmup_started_at.elapsed().as_millis() as u64,
        loops = bot.loops.len(),
        tracked_accounts = bot.tracked_keys.len(),
        "bot warmup completed"
    );
    Ok(Some(Runtime {
        bot,
        blockhash_source,
        wallet,
        feed_programs,
        cycle_limit,
    }))
}

/// Rank configured HTTP RPC endpoints by `getMultipleAccounts` health and
/// ascending round-trip latency so the fastest working endpoint leads the
/// failover pool instead of a lagging or broken `getMultipleAccounts` node.
#[tracing::instrument(skip_all)]
fn rank_rpc_urls_by_health_and_latency(urls: &[String], timeout: Duration) -> Vec<String> {
    let probes: Vec<(usize, String, bool, u128)> = std::thread::scope(|scope| {
        let handles: Vec<_> = urls
            .iter()
            .enumerate()
            .map(|(idx, url)| {
                scope.spawn(move || {
                    let client = crate::rpc::new_rpc(url, timeout);
                    // Warm TLS/HTTP2 first so cold handshake jitter does not skew ranking.
                    let warmup_ok = client
                        .get_multiple_accounts_with_commitment(
                            &[solana_sdk::sysvar::clock::ID],
                            CommitmentConfig::processed(),
                        )
                        .map(|resp| {
                            resp.value
                                .first()
                                .and_then(|acc| acc.as_ref())
                                .is_some_and(|acc| acc.data.len() >= 40)
                        })
                        .unwrap_or(false);
                    if !warmup_ok {
                        return (idx, url.clone(), false, u128::MAX);
                    }
                    let started = Instant::now();
                    let ok = client
                        .get_multiple_accounts_with_commitment(
                            &[solana_sdk::sysvar::clock::ID],
                            CommitmentConfig::processed(),
                        )
                        .map(|resp| {
                            resp.value
                                .first()
                                .and_then(|acc| acc.as_ref())
                                .is_some_and(|acc| acc.data.len() >= 40)
                        })
                        .unwrap_or(false);
                    (idx, url.clone(), ok, started.elapsed().as_nanos())
                })
            })
            .collect();
        handles
            .into_iter()
            .enumerate()
            .map(|(idx, handle)| {
                handle
                    .join()
                    .unwrap_or_else(|_| (idx, urls[idx].clone(), false, u128::MAX))
            })
            .collect()
    });
    let mut sorted = probes;
    sorted.sort_by_key(|(idx, _url, ok, latency_ns)| (!*ok, *latency_ns, *idx));
    sorted.into_iter().map(|(_, url, _, _)| url).collect()
}

/// Fetch live Kamino reserve snapshots and Clock unix timestamp at startup so
/// `two_leg_loops_bounded` and `select_route_starts` exclude stale isolated
/// reserves (e.g. oracle age > protocol/local bound) and prioritize active
/// high-liquidity reserves.
fn rank_inventory_reserves_onchain(
    fetcher: &FailoverRpcFetcher,
    adapter: &KaminoKlendAdapter,
    config: &Config,
    reserves: &[crate::universe::InventoryReserve],
) -> Vec<crate::universe::InventoryReserve> {
    if reserves.is_empty() {
        return Vec::new();
    }
    let clock_snap = match fetcher.fetch_accounts(&[solana_sdk::sysvar::clock::ID]) {
        Ok(snaps) => {
            match snaps.into_iter().next() {
                Some(snap) => snap,
                None => {
                    warn!("startup reserve ranking skipped: clock sysvar missing; using inventory order");
                    return reserves.to_vec();
                }
            }
        }
        Err(err) => {
            warn!(error = %err, "startup reserve ranking skipped: failed to fetch clock; using inventory order");
            return reserves.to_vec();
        }
    };
    let clock = match crate::clock::parse_clock_payload(&clock_snap.data, clock_snap.slot) {
        Ok(clock) => clock,
        Err(err) => {
            warn!(error = %err, "startup reserve ranking skipped: invalid clock payload; using inventory order");
            return reserves.to_vec();
        }
    };

    let mut keys: Vec<Pubkey> = reserves.iter().map(|r| r.key).collect();
    keys.sort_unstable();
    keys.dedup();

    let mut snapshots = std::collections::HashMap::with_capacity(keys.len());
    for chunk in keys.chunks(80) {
        match fetcher.fetch_accounts(chunk) {
            Ok(batch) => {
                for snap in batch {
                    snapshots.insert(snap.pubkey, snap);
                }
            }
            Err(err) => {
                warn!(error = %err, batch_len = chunk.len(), "Kamino reserve batch fetch failed during startup ranking");
            }
        }
    }

    if snapshots.is_empty() {
        warn!(
            "startup reserve ranking skipped: no reserve snapshots returned; using inventory order"
        );
        return reserves.to_vec();
    }

    let local_max_age_secs = config.strategy.max_price_age_ms / 1_000;
    let (active, summary) = crate::universe::filter_and_sort_active_reserves_from_snapshots(
        reserves,
        &snapshots,
        clock.unix_timestamp,
        local_max_age_secs,
        config.strategy.min_loan_amount,
        adapter,
    );
    info!(
        input_reserves = summary.input_reserves,
        active_reserves = summary.active_reserves,
        stale_or_zero_price_rejected = summary.stale_or_zero_price_rejected,
        inactive_or_disabled = summary.inactive_or_disabled,
        below_minimum_liquidity = summary.below_minimum_liquidity,
        missing_snapshots = summary.missing_snapshots,
        decode_failed = summary.decode_failed,
        local_max_age_secs,
        "filtered and ranked Kamino flash-loan reserves on-chain"
    );
    if active.is_empty() {
        warn!(
            "all Kamino reserves were filtered out at startup; retaining original inventory list"
        );
        reserves.to_vec()
    } else {
        active
    }
}
