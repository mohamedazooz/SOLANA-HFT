//! Telegram notification crate, extracted from the bot's hot path.
//!
//! - [`format`]: pure message formatting (moved verbatim from the bot's
//!   `telegram_format.rs`).
//! - [`notifier`]: [`Notifier`] — a bounded-channel handle whose single
//!   detached worker performs all outbound Telegram HTTP sends sequentially.
//!   Callers use `try_notify` (never blocking) and can read
//!   [`Notifier::dropped_count`].
//! - [`reporter`]: [`TelegramReporter`] — periodic aggregation, dedup, and
//!   the interactive dashboard poller, moved from the bot's `telegram.rs`.
//!   Outbound alerts from the reporter now go through [`Notifier`]; the
//!   dashboard poller (already on its own thread, not the hot path) is
//!   unchanged this round.
//!
//! The `notifier` binary in this crate is the future sidecar entrypoint:
//! it reads JSON-lines [`NotifyEvent`]s from stdin and forwards them into
//! the same [`Notifier`]. The bot does not spawn it yet (library mode is
//! the integration this round); see the crate README.

#![forbid(unsafe_code)]

/// Pure Telegram message formatting and summary/dashboard types.
pub mod format;
/// Bounded, non-blocking outbound delivery (`Notifier`, `NotifyEvent`).
pub mod notifier;
/// Periodic reporter, dedup, and interactive dashboard poller.
pub mod reporter;

pub use format::{DashboardSnapshot, LiveLoopPrice, OpportunitySummary, SettlementSummary};
pub use notifier::{
    Notifier, NotifierConfig, NotifyEvent, TelegramTransport, UreqTransport,
    DEFAULT_CHANNEL_CAPACITY,
};
pub use reporter::TelegramReporter;
