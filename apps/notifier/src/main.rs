//! Standalone notifier sidecar entrypoint (future process separation).
//!
//! Reads JSON-lines [`NotifyEvent`] values from stdin — one event per line,
//! exactly as produced by `serde_json::to_string(&event)` — and forwards
//! each into the same bounded [`Notifier`] the library mode uses.
//! Malformed lines are logged and skipped; EOF exits cleanly and the
//! dropped-event count is logged. Configuration comes from the same env
//! vars as the in-bot reporter (`TELEGRAM_BOT_TOKEN`, `TELEGRAM_CHAT_ID`,
//! `TELEGRAM_GLOBAL_THROTTLE_SEC`, `TELEGRAM_HTTP_TIMEOUT_SEC`).
//!
//! The bot does NOT spawn this binary yet: library mode (bot owns a
//! [`Notifier`] handle in-process) is the integration this round. True
//! process separation — bot spawns this sidecar and writes JSON-lines to
//! its stdin — is the follow-up; see the crate README.

#![forbid(unsafe_code)]

use std::io::BufRead as _;

use notifier::{Notifier, NotifyEvent};
use tracing::warn;
use tracing_subscriber::EnvFilter;

fn main() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
    let notifier = Notifier::from_env();
    if !notifier.is_enabled() {
        warn!("notifier sidecar: TELEGRAM_BOT_TOKEN/TELEGRAM_CHAT_ID unset; events will be dropped (counted)");
    }
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<NotifyEvent>(line) {
            Ok(event) => {
                notifier.try_notify(event);
            }
            Err(err) => warn!(error = %err, "notifier sidecar: skipping malformed JSON line"),
        }
    }
    tracing::info!(
        dropped_total = notifier.dropped_count(),
        "notifier sidecar: stdin EOF, exiting"
    );
}
