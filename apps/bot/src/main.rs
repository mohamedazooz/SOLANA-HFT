//! Production entry point: config-driven arbitrage engine over blocking RPC
//! transports. The binary owns only I/O and process lifecycle; every protocol,
//! math, risk, and execution decision lives in the library crates (AGENTS.md).
//!
//! Safety posture (docs/09): the process starts in the configured app mode,
//! loads signing material only when the policy explicitly allows live
//! submission, simulates before every submission, and engages the kill switch
//! after repeated consecutive failures instead of retrying blindly.

mod audit;
mod bootstrap;
mod bot;
mod clock;
mod cycle;
mod feed;
#[cfg(feature = "geyser")]
mod geyser_impl;
mod lifecycle;
mod metrics_server;
mod oracle;
mod pending;
mod pool_bundle;
mod realized_pnl_ledger;
mod router;
mod rpc;
mod submission_journal;
mod telegram;
mod transaction_reconciliation;
mod transports;
mod universe;
mod util;
mod yellowstone_grpc;

use clap::Parser;
use std::sync::Arc;
use tracing::error;
use tracing_subscriber::layer::Layer as _;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::audit::{AuditConfig, AuditLogger, FileLogWriter};

#[derive(Debug, Parser)]
#[command(name = "bot", about = "Solana HFT flash-loan arbitrage engine")]
struct Args {
    /// Path to the JSON configuration file. Defaults to the built-in safe
    /// read-only configuration; environment overrides apply on top.
    #[arg(long, value_name = "PATH")]
    config: Option<String>,

    /// Maximum time to wait for the next WebSocket event, in milliseconds.
    #[arg(long)]
    poll_ms: Option<u64>,

    /// Engage the external kill switch marker file with the supplied reason and exit.
    #[arg(long, value_name = "REASON")]
    kill_switch_engage: Option<String>,

    /// Clear the external kill switch marker file after operator review and exit.
    #[arg(long, value_name = "REASON")]
    kill_switch_reset: Option<String>,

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

    /// Operator-triggered profit sweep: transfer the supplied amount of
    /// lamports from the hot (signer) wallet to the configured profit wallet
    /// and exit. Requires PROFIT_WALLET_PUBKEY, an enabled signer backend, a
    /// disengaged kill switch, and this explicit command; the trading engine
    /// itself has no transfer path to the profit wallet.
    #[arg(long, value_name = "LAMPORTS")]
    sweep_profits: Option<u64>,

    /// Engage the kill switch and exit after this many consecutive cycles
    /// that failed at the process level.
    #[arg(long, default_value_t = 10)]
    max_consecutive_failures: u32,
}

/// Mirrors the tracing stream to stdout and a rotating `bot.log` file. The
/// file layer shares the audit directory and never propagates write errors.
fn init_logging(config: &AuditConfig) -> anyhow::Result<FileLogWriter> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let file_writer = FileLogWriter::open(&config.dir, "bot.log", config)?;
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(false)
                .with_writer(std::io::stdout)
                .with_filter(filter.clone()),
        )
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_target(false)
                .with_writer(file_writer.clone())
                .with_filter(filter),
        )
        .init();
    Ok(file_writer)
}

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
    let audit_config = AuditConfig::from_env();
    let file_writer = match init_logging(&audit_config) {
        Ok(writer) => writer,
        Err(err) => {
            eprintln!(
                "failed to open log directory {}: {err}",
                audit_config.dir.display()
            );
            std::process::exit(2);
        }
    };
    let audit = match AuditLogger::open(&audit_config.dir, &audit_config) {
        Ok(audit) => audit,
        Err(err) => {
            eprintln!("failed to open audit log: {err}");
            std::process::exit(2);
        }
    };
    audit.emit(
        "startup",
        serde_json::json!({
            "pid": std::process::id(),
            "config_path": args.config.clone(),
            "poll_ms": args.poll_ms,
            "once": args.once,
            "max_cycles": args.max_cycles,
            "probe_rpc": args.probe_rpc,
        }),
    );

    let code = match bootstrap::bootstrap(&args, Arc::clone(&audit)) {
        Ok(None) => 0,
        Ok(Some(runtime)) => match lifecycle::run(runtime) {
            Ok(code) => code,
            Err(err) => {
                error!("fatal: {err:#}");
                1
            }
        },
        Err(err) => {
            error!("fatal: {err:#}");
            1
        }
    };
    audit.emit(
        "shutdown",
        serde_json::json!({
            "exit_code": code,
            "log_write_errors": file_writer.write_errors(),
            "audit_write_errors": audit.write_errors(),
            "audit_dropped": audit.dropped(),
        }),
    );
    audit.flush();
    std::process::exit(code);
}
