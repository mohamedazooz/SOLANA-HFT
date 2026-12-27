//! Compatibility shim: formatting moved to the `notifier` crate
//! (`apps/notifier/src/format.rs`, formerly this file verbatim).
//! Existing `crate::telegram_format::*` call sites keep working unchanged.

pub use notifier::format::*;
