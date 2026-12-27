//! Compatibility shim: the Telegram reporter, dashboard poller, and
//! outbound delivery moved to the `notifier` crate
//! (`apps/notifier/src/reporter.rs` + `notifier.rs`, formerly this file).
//! Existing `crate::telegram::*` call sites keep working unchanged;
//! outbound alerts now flow through `notifier`'s bounded channel and
//! detached worker instead of running on the caller's thread.

pub use notifier::format::{DashboardSnapshot, OpportunitySummary, SettlementSummary};
pub use notifier::TelegramReporter;
