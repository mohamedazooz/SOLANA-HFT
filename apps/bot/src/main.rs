//! Production entry point: config-driven arbitrage engine over blocking RPC
//! transports. The binary owns only I/O and process lifecycle; every protocol,
//! math, risk, and execution decision lives in the library crates (AGENTS.md).
//!
//! Safety posture (docs/09): the process starts in the configured app mode,
//! loads signing material only when the policy explicitly allows live
//! submission, simulates before every submission, and engages the kill switch
//! after repeated consecutive failures instead of retrying blindly.

use arb_config::{Config, SignerBackend};
use arb_errors::{ArbError, ArbResult, ConfigError, DecodeError, ProviderError, StateError};
use arb_executor::engine::{CycleReport, Engine};
use arb_executor::{
    BlockhashContext, BlockhashSource, ExecutionOutcome, ExecutionPolicy, Executor,
    LandingDecision, SimulationReport, Simulator, Submitter,
};
use arb_ingestion::AccountUpdate;
use arb_kamino_klend::KaminoKlendAdapter;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_protocol_interface::MultiDexRouter;
use arb_provider::AccountFetcher;
use arb_raydium::{RaydiumClmmAdapter, RaydiumCpmmAdapter};
use arb_state::AccountStore;
use arb_strategy::risk::KillSwitch;
use arb_strategy::ArbLoop;
use arb_tx::FlashArbAccounts;
use arb_types::{AccountSnapshot, ClockContext, ProviderId, Slot, WriteVersion};
use clap::Parser;
use solana_client::rpc_client::RpcClient;
use solana_client::rpc_config::{RpcSendTransactionConfig, RpcSimulateTransactionConfig};
use solana_pubkey::Pubkey;
use solana_sdk::commitment_config::CommitmentConfig;
use solana_sdk::message::VersionedMessage;
use solana_sdk::signature::{Keypair, Signature};
use solana_sdk::signer::Signer;
use solana_sdk::transaction::VersionedTransaction;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, error, info, warn};

#[derive(Debug, Parser)]
#[command(name = "bot", about = "Solana HFT flash-loan arbitrage engine")]
struct Args {
    /// Path to the JSON configuration file. Defaults to the built-in safe
    /// read-only configuration; environment overrides apply on top.
    #[arg(long, value_name = "PATH")]
    config: Option<String>,

    /// Polling interval between engine cycles, in milliseconds.
    #[arg(long, default_value_t = 400)]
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
    fetcher: RpcFetcher,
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

    let fetcher = RpcFetcher {
        rpc: new_rpc(&rpc_url),
        provider: ProviderId::new("rpc"),
    };

    let keypair = if landing == LandingDecision::LiveSubmit {
        let path = config
            .keypair_path
            .as_deref()
            .ok_or(ArbError::Config(ConfigError::LiveModeIncomplete))?;
        let keypair = load_keypair(path)?;
        if let Some(wallet) = config.wallet_pubkey {
            if wallet != keypair.pubkey() {
                return Err(ArbError::Config(ConfigError::InvalidValue {
                    field: "wallet_pubkey",
                    reason: format!("does not match loaded keypair {}", keypair.pubkey()),
                }));
            }
        }
        info!(wallet = %keypair.pubkey(), "signing material loaded");
        Some(keypair)
    } else {
        if matches!(config.signer_backend, SignerBackend::FileKeypair) {
            warn!("signer backend configured but policy is simulate-only; keys stay unloaded");
        }
        None
    };

    let wallet = keypair
        .as_ref()
        .map(|k| k.pubkey())
        .or(config.wallet_pubkey)
        .ok_or_else(|| {
            ArbError::Config(ConfigError::InvalidValue {
                field: "wallet_pubkey",
                reason: "required: simulation exercises real token accounts".into(),
            })
        })?;

    let submitter: Option<Box<dyn Submitter>> = keypair.map(|keypair| {
        Box::new(KeypairSubmitter {
            rpc: new_rpc(&rpc_url),
            keypair,
        }) as Box<dyn Submitter>
    });
    let simulator = Box::new(RpcSimulator {
        rpc: new_rpc(&rpc_url),
    });
    let blockhash_source = RpcBlockhashSource {
        rpc: new_rpc(&rpc_url),
    };

    let kill_switch = KillSwitch::new();
    let executor = Executor::new(policy, simulator, submitter, kill_switch.clone_handle());

    let dex: Arc<dyn arb_protocol_interface::DexAdapter> = Arc::new(MultiDexRouter::new(vec![
        Arc::new(MeteoraDlmmAdapter::mainnet(risk.max_slot_skew)?),
        Arc::new(RaydiumCpmmAdapter::mainnet(risk.max_slot_skew)?),
        Arc::new(RaydiumClmmAdapter::mainnet(risk.max_slot_skew)?),
    ])?);
    let flash: Arc<dyn arb_protocol_interface::FlashLoanSource> =
        Arc::new(KaminoKlendAdapter::mainnet(risk.max_slot_skew));
    let store = Arc::new(AccountStore::new());
    let engine = Engine::new(
        Arc::clone(&dex),
        Arc::clone(&flash),
        Arc::clone(&store),
        risk.clone(),
        strategy.clone(),
        executor,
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
    let mut consecutive_failures: u32 = 0;
    let mut cycles: u64 = 0;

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

        cycles += 1;
        match bot.run_cycle(&blockhash_source, &wallet) {
            Ok(had_error) => {
                if had_error {
                    consecutive_failures += 1;
                    warn!(
                        cycle = cycles,
                        consecutive = consecutive_failures,
                        "cycle completed with errors"
                    );
                    if consecutive_failures >= bot.max_consecutive_failures {
                        bot.kill_switch
                            .engage("repeated consecutive cycle failures");
                        error!("failure threshold reached; kill switch engaged");
                        return Ok(1);
                    }
                } else {
                    consecutive_failures = 0;
                    debug!(cycle = cycles, "cycle clean");
                }
            }
            Err(err) => {
                error!(cycle = cycles, error = %err, "cycle failed fatally");
                bot.kill_switch.engage("fatal cycle failure");
                return Ok(1);
            }
        }

        if bot.kill_switch.is_engaged() {
            error!("kill switch engaged; exiting");
            return Ok(1);
        }
        std::thread::sleep(bot.poll);
    }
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
    ) -> ArbResult<bool> {
        let clock = match self.fetcher.fetch_clock() {
            Ok(clock) => clock,
            Err(err) => return self.classify_cycle_error(err),
        };

        let round_version = self.write_version_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let missing = match apply_fetch_round(
            &self.fetcher,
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

            match self
                .engine
                .run_once(loop_def, &accounts, &blockhash, block_height)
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
            .map_err(|e| ArbError::Provider(ProviderError::Transport(e.to_string())))?;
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
            .map_err(|e| ArbError::Provider(ProviderError::Transport(e.to_string())))?;
        let slot = Slot(response.context.slot);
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

/// RPC `simulateTransaction` transport with stubbed signatures and
/// `replace_recent_blockhash`, so the sealed message is never modified and no
/// signing material is needed for simulation.
struct RpcSimulator {
    rpc: RpcClient,
}

impl Simulator for RpcSimulator {
    fn simulate(&self, message: &VersionedMessage) -> ArbResult<SimulationReport> {
        let stub_signatures =
            vec![Signature::default(); usize::from(message.header().num_required_signatures)];
        let transaction = VersionedTransaction {
            signatures: stub_signatures,
            message: message.clone(),
        };
        let response = self
            .rpc
            .simulate_transaction_with_config(
                &transaction,
                RpcSimulateTransactionConfig {
                    sig_verify: false,
                    replace_recent_blockhash: true,
                    commitment: Some(CommitmentConfig::confirmed()),
                    ..Default::default()
                },
            )
            .map_err(|e| ArbError::Provider(ProviderError::Transport(e.to_string())))?;
        if let Some(err) = response.value.err {
            return Err(ArbError::Simulation(arb_errors::SimulationError::Failed(
                format!("{err:?}"),
            )));
        }
        Ok(SimulationReport {
            units_consumed: response.value.units_consumed.unwrap_or(0),
            logs: response.value.logs.unwrap_or_default(),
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
            .map_err(|e| ArbError::Provider(ProviderError::Transport(e.to_string())))?;
        Ok(BlockhashContext {
            hash,
            last_valid_block_height,
        })
    }

    fn block_height(&self) -> ArbResult<u64> {
        self.rpc
            .get_block_height()
            .map_err(|e| ArbError::Provider(ProviderError::Transport(e.to_string())))
    }
}

/// Signs the sealed message locally and submits with preflight skipped; the
/// executor has already simulated and risk-gated the transaction.
struct KeypairSubmitter {
    rpc: RpcClient,
    keypair: Keypair,
}

impl Submitter for KeypairSubmitter {
    fn submit(&self, message: &VersionedMessage) -> ArbResult<Signature> {
        let transaction = VersionedTransaction::try_new(message.clone(), &[&self.keypair])
            .map_err(|e| ArbError::Executor(format!("signing failed: {e}")))?;
        self.rpc
            .send_transaction_with_config(
                &transaction,
                RpcSendTransactionConfig {
                    skip_preflight: true,
                    ..Default::default()
                },
            )
            .map_err(|e| ArbError::Executor(format!("send failed: {e}")))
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
    let returned: Vec<Pubkey> = snapshots.iter().map(|s| s.pubkey).collect();
    for snapshot in snapshots {
        let update = AccountUpdate {
            pubkey: snapshot.pubkey,
            owner: snapshot.owner,
            data: snapshot.data,
            slot: snapshot.slot.0,
            write_version,
            provider: snapshot.provider,
            received_at_ns: snapshot.received_at_ns,
        };
        store.apply(update)?;
    }
    let missing: Vec<Pubkey> = keys
        .iter()
        .filter(|key| !returned.contains(key))
        .copied()
        .collect();
    Ok(missing)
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

/// Loads a signing keypair from a JSON file (solana-keygen format).
fn load_keypair(path: &str) -> ArbResult<Keypair> {
    solana_sdk::signature::read_keypair_file(path).map_err(|e| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "keypair_path",
            reason: format!("failed to load keypair: {e}"),
        })
    })
}

/// Strips any query string (which may carry provider API keys) before logging.
fn redacted_url(url: &str) -> String {
    match url.split_once('?') {
        Some((base, _)) => format!("{base}?<redacted>"),
        None => url.to_string(),
    }
}

fn new_rpc(url: &str) -> RpcClient {
    RpcClient::new_with_commitment(url.to_string(), CommitmentConfig::confirmed())
}
