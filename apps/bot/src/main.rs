//! Production entry point: config-driven arbitrage engine over blocking RPC
//! transports. The binary owns only I/O and process lifecycle; every protocol,
//! math, risk, and execution decision lives in the library crates (AGENTS.md).
//!
//! Safety posture (docs/09): the process starts in the configured app mode,
//! loads signing material only when the policy explicitly allows live
//! submission, simulates before every submission, and engages the kill switch
//! after repeated consecutive failures instead of retrying blindly.

use arb_config::{Config, SignerBackend};
use arb_damm_v2::DammV2Adapter;
use arb_errors::{ArbError, ArbResult, ConfigError, DecodeError, ProviderError, StateError};
use arb_executor::engine::{CycleReport, Engine};
use arb_executor::{
    BlockhashContext, BlockhashSource, ExecutionOutcome, ExecutionPolicy, Executor,
    JitoBundleDispatcher, LandingDecision, SimulationReport, Simulator, Submitter,
};
use arb_ingestion::{AccountUpdate, DataFeedProvider, FeedEvent, SolanaWebSocketProvider};
use arb_kamino_klend::KaminoKlendAdapter;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_protocol_interface::MultiDexRouter;
use arb_provider::{AccountFetcher, ProviderRegistry};
use arb_raydium::{RaydiumClmmAdapter, RaydiumCpmmAdapter};
use arb_state::AccountStore;
use arb_strategy::risk::KillSwitch;
use arb_strategy::ArbLoop;
use arb_tx::{keypair_v1_from_bytes, FlashArbAccounts, KeypairSignerTrait, KeypairV1, SealedV1};
use arb_types::{AccountSnapshot, ClockContext, ProviderId, Slot, WriteVersion};
use clap::Parser;
use serde_json::json;
use solana_client::rpc_client::RpcClient;
use solana_pubkey::Pubkey;
use solana_sdk::commitment_config::CommitmentConfig;
use solana_sdk::signature::Signature;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{debug, error, info, warn};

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

struct Bot {
    fetcher: FailoverRpcFetcher,
    feed: SolanaWebSocketProvider,
    store: Arc<AccountStore>,
    engine: Engine,
    risk: arb_config::RiskConfig,
    loops: Vec<ArbLoop>,
    tracked_keys: Vec<Pubkey>,
    write_version_counter: AtomicU64,
    kill_switch: KillSwitch,
    poll: Duration,
    max_consecutive_failures: u32,
}

fn main() {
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

    if strategy.loops.is_empty() {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "strategy.loops",
            reason: "no arbitrage loops configured".into(),
        }));
    }

    let rpc_url = config.rpc_http_url.clone().ok_or_else(|| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "rpc_http_url",
            reason: "required: the engine needs an RPC endpoint".into(),
        })
    })?;
    let landing = policy.decide();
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
            }) as Box<dyn AccountFetcher>
        })
        .collect();
    let fetcher = FailoverRpcFetcher::new(account_fetchers)?;
    info!(
        account_rpc_providers = rpc_urls.len(),
        execution_rpc = %redacted_url(&rpc_url),
        "HTTP RPC provider pool configured (WebSocket capture remains independent)"
    );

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
    let mut executor = Executor::new(policy, simulator, submitter, kill_switch.clone_handle());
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

    let dex: Arc<dyn arb_protocol_interface::DexAdapter> =
        Arc::new(build_dex_router(risk.max_slot_skew)?);
    let flash: Arc<dyn arb_protocol_interface::FlashLoanSource> =
        Arc::new(KaminoKlendAdapter::mainnet(risk.max_slot_skew));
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
    let engine = Engine::new(
        Arc::clone(&dex),
        Arc::clone(&flash),
        Arc::clone(&store),
        risk.clone(),
        engine_strategy,
        executor,
        engine_tip_accounts,
    );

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

    let mut bot = Bot {
        fetcher,
        feed,
        store,
        engine,
        risk,
        loops,
        tracked_keys,
        write_version_counter: AtomicU64::new(0),
        kill_switch,
        poll: Duration::from_millis(args.poll_ms),
        max_consecutive_failures: args.max_consecutive_failures,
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

        let event = match bot.feed.next_event(bot.poll) {
            Ok(event) => event,
            Err(err) => {
                bot.store
                    .mark_uncertain_external(format!("feed event channel failed: {err}"));
                bot.kill_switch.engage("WebSocket event channel failed");
                error!(error = %err, "cannot safely continue without feed events");
                return Ok(1);
            }
        };

        match event {
            Some(FeedEvent::Disconnected { provider, reason }) => {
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
            Some(FeedEvent::Connected { provider }) => {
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
            Some(FeedEvent::Account(update)) => {
                if !bot.feed.is_healthy() {
                    bot.store
                        .mark_uncertain_external("WebSocket health flag is down");
                    has_current_snapshot = false;
                    continue;
                }
                if !has_current_snapshot || bot.store.is_uncertain() {
                    continue;
                }
                // Slot ordering is per account, not global: one pool can
                // legitimately update at a lower slot than another pool.
                // A regression for the same account is different: invalidate
                // the local view and rebuild it from one confirmed HTTP read.
                if let Some(existing) = bot.store.get(&update.pubkey) {
                    if update.slot < existing.slot.0 {
                        let reason = format!(
                            "account {} regressed from slot {} to {}",
                            update.pubkey, existing.slot.0, update.slot
                        );
                        bot.store.mark_uncertain_external(reason.clone());
                        has_current_snapshot = false;
                        warn!(reason = %reason, "account slot regression; rebuilding tracked state");
                        match bot.rebuild_snapshot() {
                            Ok(()) => {
                                bot.store.set_live_feed_active(true);
                                has_current_snapshot = true;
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
                                        bot.kill_switch
                                            .engage("post-regression recovery cycle failed");
                                        error!(cycle = cycles, error = %err, "post-regression recovery cycle failed");
                                        return Ok(1);
                                    }
                                }
                            }
                            Err(err) => {
                                consecutive_failures += 1;
                                error!(
                                    error = %err,
                                    consecutive = consecutive_failures,
                                    "account regression recovery failed; state remains uncertain"
                                );
                                if consecutive_failures >= bot.max_consecutive_failures {
                                    bot.kill_switch
                                        .engage("repeated account regression recovery failures");
                                    return Ok(1);
                                }
                            }
                        }
                        continue;
                    }
                }
                if let Err(err) = bot.store.apply(update) {
                    if is_fatal_state_error(&err) {
                        bot.kill_switch
                            .engage("account feed state integrity failure");
                        error!(error = %err, "account feed state became unsafe");
                        return Ok(1);
                    }
                    warn!(error = %err, "account update rejected");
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
                        bot.kill_switch
                            .engage("WebSocket-triggered engine cycle failed");
                        error!(cycle = cycles, error = %err, "WebSocket-triggered cycle failed");
                        return Ok(1);
                    }
                }
            }
            Some(FeedEvent::Slot { slot }) => {
                debug!(slot, "WebSocket slot heartbeat");
            }
            None => {
                if !bot.feed.is_healthy() && has_current_snapshot {
                    bot.store.mark_uncertain_external(
                        "WebSocket disconnected without a queued notification",
                    );
                    has_current_snapshot = false;
                }
            }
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
        if !self.feed.is_healthy() {
            self.store
                .mark_uncertain_external("WebSocket feed unhealthy before engine cycle");
            return Ok(true);
        }

        let clock = if refresh_accounts {
            // Keep clock and bootstrap account reads on one selected HTTP provider.
            let (clock, snapshots) = match self.fetcher.fetch_clock_and_accounts(&self.tracked_keys)
            {
                Ok(bundle) => bundle,
                Err(err) => return self.classify_cycle_error(err),
            };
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
            clock
        } else {
            match self.fetcher.fetch_clock() {
                Ok(clock) => clock,
                Err(err) => return self.classify_cycle_error(err),
            }
        };

        let blockhash = match blockhash_source.latest_blockhash() {
            Ok(blockhash) => blockhash,
            Err(err) => return self.classify_cycle_error(err),
        };
        let block_height = match blockhash_source.block_height() {
            Ok(height) => height,
            Err(err) => return self.classify_cycle_error(err),
        };

        let mut cycle_had_error = false;

        for loop_def in &self.loops {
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

            let discovered = match self.engine.discover_keys(loop_def, &bootstrap) {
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
                match apply_fetch_round(&self.fetcher, &self.store, &fresh, fresh_version) {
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

            let accounts = match self.build_loop_accounts(loop_def, clock, wallet) {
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

            match self
                .engine
                .run_once(loop_def, clock, &accounts, &blockhash, block_height)
            {
                Ok(Some(report)) => {
                    log_cycle_report(&report);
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
                    warn!(error = %err, "loop cycle rejected");
                    cycle_had_error = true;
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
}

impl AccountFetcher for RpcFetcher {
    fn provider_id(&self) -> &ProviderId {
        &self.provider
    }

    /// Fetches accounts at confirmed commitment. Snapshots share the RPC
    /// context slot; write versions are supplied by the caller per fetch
    /// round, because the JSON-RPC account payload carries none.
    fn fetch_accounts(&self, keys: &[Pubkey]) -> ArbResult<Vec<AccountSnapshot>> {
        let (_, snapshots) = self.get_multiple(keys)?;
        Ok(snapshots.into_iter().flatten().collect())
    }

    /// Reads the clock sysvar in its own confirmed-context call. Callers must
    /// fetch the clock BEFORE accounts so the account context slot is never
    /// older than the head slot used for staleness accounting.
    fn fetch_clock(&self) -> ArbResult<ClockContext> {
        let response = self
            .rpc
            .get_account_with_commitment(
                &solana_sdk::sysvar::clock::ID,
                CommitmentConfig::confirmed(),
            )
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
            .get_multiple_accounts_with_commitment(keys, CommitmentConfig::confirmed())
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

/// Build the production DEX registry once, so route registration is shared
/// by the bot and its owner-dispatch integration tests.
fn build_dex_router(max_slot_skew: u64) -> ArbResult<MultiDexRouter> {
    MultiDexRouter::new(vec![
        Arc::new(MeteoraDlmmAdapter::mainnet(max_slot_skew)?),
        Arc::new(DammV2Adapter::mainnet(max_slot_skew)?),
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
        let wire = sealed.signed_wire_base64(&self.keypair)?;
        let result = rpc_call(
            &self.rpc_url,
            "sendTransaction",
            json!([
                wire,
                {
                    "encoding": "base64",
                    "skipPreflight": true,
                }
            ]),
        )?;
        let signature = result
            .as_str()
            .ok_or_else(|| {
                ArbError::Executor("sendTransaction: result is not a signature string".to_string())
            })?
            .parse::<Signature>()
            .map_err(|e| ArbError::Executor(format!("sendTransaction: bad signature: {e}")))?;
        Ok(signature)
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
                net_profit_raw = report.net_profit_raw,
                pool_a = %report.loop_def.pool_a,
                pool_b = %report.loop_def.pool_b,
                "transaction submitted"
            );
        }
        ExecutionOutcome::BundleSubmitted {
            bundle_id,
            units_consumed,
        } => {
            info!(
                bundle_id = %bundle_id,
                units = units_consumed,
                loan_amount = report.loan_amount,
                net_profit_raw = report.net_profit_raw,
                pool_a = %report.loop_def.pool_a,
                pool_b = %report.loop_def.pool_b,
                "bundle dispatched (received does not imply landed; poll getBundleStatuses)"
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
                net_profit_raw = report.net_profit_raw,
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
    let without_query = url
        .split('?')
        .next()
        .unwrap_or(url)
        .split('#')
        .next()
        .unwrap_or(url);
    let (scheme, rest) = without_query
        .split_once("://")
        .unwrap_or(("https", without_query));
    let authority = rest.split('/').next().unwrap_or("unknown");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    format!("{scheme}://{host}")
}

fn new_rpc(url: &str) -> RpcClient {
    RpcClient::new_with_commitment(url.to_string(), CommitmentConfig::confirmed())
}

#[cfg(test)]
mod dex_registry_tests {
    use super::{build_dex_router, MeteoraDlmmAdapter, RaydiumCpmmAdapter};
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
        let router = build_dex_router(0).expect("production DEX registry");
        assert_eq!(router.adapters().len(), 4);

        let dlmm_program = MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID;
        let cpmm_program = RaydiumCpmmAdapter::DEFAULT_PROGRAM_ID;
        assert!(router
            .adapters()
            .iter()
            .any(|adapter| adapter.program_id() == dlmm_program));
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
