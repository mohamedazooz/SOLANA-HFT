#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Production entry point: config-driven arbitrage engine over blocking RPC
//! transports. The binary owns only I/O and process lifecycle; every protocol,
//! math, risk, and execution decision lives in the library crates (AGENTS.md).
//!
//! Safety posture (docs/09): the process starts in the configured app mode,
//! loads signing material only when the policy explicitly allows live
//! submission, simulates before every submission, and engages the kill switch
//! after repeated consecutive failures instead of retrying blindly.

mod ata_inventory;
mod audit;
mod bootstrap;
mod bot;
mod clock;
mod cycle;
mod feed;
mod lifecycle;
mod live_submit;
mod metrics_server;
mod oracle;
mod pending;
mod pool_bundle;
mod realized_pnl_ledger;
mod route_identity;
mod router;
pub(crate) mod rpc;
mod submission_journal;
mod telegram;
mod telegram_format;
mod transaction_reconciliation;
mod transports;
mod universe;
mod util;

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

    /// Sign at most this many live submissions (`Submitted` or `BundleSubmitted`),
    /// then engage the kill switch and exit after landing confirmation.
    /// Omit the flag to keep the historical unbounded submit behavior.
    #[arg(long, value_name = "N")]
    max_live_submits: Option<u64>,

    /// Exit after this many seconds when no live submit has been sent.
    /// A submit already in flight still waits for landing confirmation.
    #[arg(long, value_name = "SECS")]
    max_runtime_secs: Option<u64>,

    /// Probe every configured HTTP RPC endpoint with a read-only
    /// `getEpochInfo` call, print the result, and exit without starting the
    /// engine. Loads no signing material and submits nothing.
    #[arg(long)]
    probe_rpc: bool,

    /// Query Jito getTipAccounts from the isolated Testnet Block Engine and exit.
    /// Testnet config forces read-only mode and disables all signing/submission.
    #[arg(long)]
    probe_jito: bool,

    /// Engage the kill switch and exit after this many consecutive cycles
    /// that failed at the process level.
    #[arg(long, default_value_t = 10)]
    max_consecutive_failures: u32,
}

/// Dependency log targets capped below the level requested via `RUST_LOG`.
///
/// `ureq` logs the full request URI (method + `DebugUri`) at DEBUG, and
/// provider endpoints carry API keys in the path (Alchemy) or query string
/// (Solami `api_key=`, Helius `api-key=`), so a bare `RUST_LOG=debug` would
/// otherwise write credential-bearing URLs to stdout and `bot.log`. `rustls`
/// is capped alongside it (handshake DEBUG output). App/workspace targets
/// keep the requested level; only these dependency targets are capped
/// (D1). `warn` keeps ureq's sole URL-free `warn!` usable while dropping
/// every DEBUG/TRACE line that can embed a URI.
const CAPPED_DEPENDENCY_LOG_TARGETS: &[&str] = &["ureq", "rustls"];
const CAPPED_DEPENDENCY_LOG_LEVEL: &str = "warn";

/// Whether one comma-separated `RUST_LOG` directive targets a capped
/// dependency (bare target, or `target=level` / `target[span]=level` /
/// `target::sub=level` forms).
fn is_capped_dependency_directive(directive: &str) -> bool {
    let target = directive
        .split(['=', '[', '/'])
        .next()
        .unwrap_or(directive)
        .trim();
    CAPPED_DEPENDENCY_LOG_TARGETS.iter().any(|capped| {
        target == *capped
            || target
                .strip_prefix(capped)
                .is_some_and(|rest| rest.starts_with("::"))
    })
}

/// Append the dependency caps to a `RUST_LOG` directive spec, dropping any
/// operator directive that would re-enable a capped target above the cap
/// (e.g. `ureq=trace`). Blank segments are dropped; the remaining spec is
/// parsed by [`tracing_subscriber::EnvFilter`] and falls back to `info`
/// (plus caps) when it does not parse.
fn capped_log_directives(raw: &str) -> String {
    let mut directives: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|directive| !directive.is_empty() && !is_capped_dependency_directive(directive))
        .map(ToString::to_string)
        .collect();
    for target in CAPPED_DEPENDENCY_LOG_TARGETS {
        directives.push(format!("{target}={CAPPED_DEPENDENCY_LOG_LEVEL}"));
    }
    directives.join(",")
}

/// Build the log filter from the raw `RUST_LOG` value (`None` when unset,
/// matching the historical `info` default). Capped dependency targets never
/// exceed `warn`, regardless of the requested level.
fn build_log_filter(raw_rust_log: Option<&str>) -> tracing_subscriber::EnvFilter {
    let fallback = || tracing_subscriber::EnvFilter::new(capped_log_directives("info"));
    match raw_rust_log
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(value) => tracing_subscriber::EnvFilter::try_new(capped_log_directives(value))
            .unwrap_or_else(|_| fallback()),
        None => fallback(),
    }
}

/// Mirrors the tracing stream to stdout and a rotating `bot.log` file. The
/// file layer shares the audit directory and never propagates write errors.
fn init_logging(config: &AuditConfig) -> anyhow::Result<FileLogWriter> {
    let filter = build_log_filter(std::env::var("RUST_LOG").ok().as_deref());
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

    let process_env =
        |key: &str| std::env::var_os(key).map(|value| value.to_string_lossy().into_owned());
    for (key, value) in select_dotenv_assignments(dotenv_assignments(&raw)?, process_env) {
        std::env::set_var(key, value);
    }
    Ok(())
}

/// Select the `.env` assignments that may be applied to the process
/// environment: a key already present in the process environment always
/// wins over the file value, including when the process value is the
/// *explicit empty string* (`Some("")`). That is the supported way to
/// disable a `.env`-supplied secret such as `TELEGRAM_BOT_TOKEN` /
/// `TELEGRAM_CHAT_ID` for one launch without editing `.env`: set the
/// variable to empty upstream and the file value is not loaded (D3b).
/// Unset keys take the file value exactly as before; non-empty process
/// values are likewise untouched.
fn select_dotenv_assignments(
    assignments: Vec<(String, String)>,
    process_env: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    assignments
        .into_iter()
        .filter(|(key, _)| process_env(key).is_none())
        .collect()
}

/// Parse `.env` text into assignments. A leading UTF-8 BOM (common when
/// Windows editors save the file) is ignored so a BOM-prefixed comment is
/// not rejected as a malformed assignment. Existing process environment is
/// not consulted here.
fn dotenv_assignments(raw: &str) -> std::io::Result<Vec<(String, String)>> {
    let raw = raw.trim_start_matches('\u{feff}');
    let mut assignments = Vec::new();
    for (index, line) in raw.lines().enumerate() {
        let line = line.trim().trim_start_matches('\u{feff}');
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
        assignments.push((key.to_string(), value));
    }
    Ok(assignments)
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
            "max_live_submits": args.max_live_submits,
            "max_runtime_secs": args.max_runtime_secs,
            "probe_rpc": args.probe_rpc,
            "probe_jito": args.probe_jito,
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

#[cfg(test)]
mod startup_env_tests {
    use super::{
        build_log_filter, capped_log_directives, dotenv_assignments, select_dotenv_assignments,
    };

    #[test]
    fn utf8_bom_does_not_reject_a_leading_comment() {
        let raw =
            "\u{feff}# saved by a Windows editor\nAPP_MODE=shadow\nENABLE_LIVE_SUBMIT=false\n";
        let assignments = dotenv_assignments(raw).expect("BOM-prefixed comment is valid");
        assert_eq!(
            assignments,
            vec![
                ("APP_MODE".to_string(), "shadow".to_string()),
                ("ENABLE_LIVE_SUBMIT".to_string(), "false".to_string()),
            ]
        );
    }

    #[test]
    fn assignment_without_equals_is_still_rejected() {
        let err = dotenv_assignments("NOT_AN_ASSIGNMENT\n").expect_err("missing equals");
        assert!(err.to_string().contains("line 1 is missing '='"));
    }

    #[test]
    fn explicit_empty_process_env_wins_over_dotenv_value() {
        // `TELEGRAM_*` present-but-empty upstream must suppress the `.env`
        // secrets (D3b); a non-empty process value (`APP_MODE`) likewise
        // wins, and only an unset key (`OTHER_KEY`) takes the file value.
        let process_env = |key: &str| match key {
            "TELEGRAM_BOT_TOKEN" | "TELEGRAM_CHAT_ID" => Some(String::new()),
            "APP_MODE" => Some("live".to_string()),
            _ => None,
        };
        let assignments = vec![
            ("TELEGRAM_BOT_TOKEN".to_string(), "file-token".to_string()),
            ("TELEGRAM_CHAT_ID".to_string(), "12345".to_string()),
            ("APP_MODE".to_string(), "shadow".to_string()),
            ("OTHER_KEY".to_string(), "from-file".to_string()),
        ];
        assert_eq!(
            select_dotenv_assignments(assignments, process_env),
            vec![("OTHER_KEY".to_string(), "from-file".to_string())]
        );
    }

    #[test]
    fn rust_log_debug_keeps_app_level_but_caps_credential_bearing_deps() {
        assert_eq!(
            capped_log_directives("debug"),
            "debug,ureq=warn,rustls=warn"
        );
        // Operator directives that would re-enable a capped target (bare,
        // leveled, or submodule forms) are dropped and replaced by the cap;
        // unrelated app directives are preserved verbatim.
        assert_eq!(
            capped_log_directives("debug,ureq=trace,rustls::crypto=debug,bot=debug"),
            "debug,bot=debug,ureq=warn,rustls=warn"
        );
        assert_eq!(capped_log_directives("ureq"), "ureq=warn,rustls=warn");
    }

    #[test]
    fn log_filter_defaults_to_info_with_caps_and_recovers_from_invalid_spec() {
        let unset = build_log_filter(None).to_string();
        assert!(unset.contains("info"), "unset filter: {unset}");
        assert!(unset.contains("ureq=warn"), "unset filter: {unset}");
        assert!(unset.contains("rustls=warn"), "unset filter: {unset}");

        let debug = build_log_filter(Some("debug")).to_string();
        assert!(debug.contains("debug"), "debug filter: {debug}");
        assert!(debug.contains("ureq=warn"), "debug filter: {debug}");

        let invalid = build_log_filter(Some("=oops")).to_string();
        assert!(invalid.contains("info"), "invalid filter: {invalid}");
        assert!(invalid.contains("ureq=warn"), "invalid filter: {invalid}");
    }
}
