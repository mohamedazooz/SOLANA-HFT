# notifier

Telegram notifications extracted from the bot hot path into their own
crate. The bot links this crate as a library this round; the `notifier`
binary is the future sidecar entrypoint and is not spawned by the bot yet.

## Layout

- `src/format.rs` — pure message formatting and the
  `OpportunitySummary` / `SettlementSummary` / `DashboardSnapshot` types
  (moved verbatim from the bot's former `telegram_format.rs`).
- `src/notifier.rs` — `NotifyEvent` + `Notifier`: a bounded
  (default 256) channel handle. `try_notify` never blocks; on a full
  channel the event is dropped and counted (`Notifier::dropped_count`).
  One detached worker thread sends sequentially, preserving the Telegram
  global-throttle and HTTP-429 retry behavior. HTTP sits behind the
  `TelegramTransport` trait (`UreqTransport` in production) so tests can
  inject a fake.
- `src/reporter.rs` — `TelegramReporter`: counters, dedup, periodic
  report aggregation, and the interactive dashboard poller (moved from
  the bot's former `telegram.rs`). Outbound alerts now go through
  `Notifier`; the poller was already on its own thread and is unchanged.
- `src/main.rs` — `notifier` binary: reads JSON-lines `NotifyEvent`s from
  stdin and forwards them into the same `Notifier`.

## Configuration (unchanged env vars)

`TELEGRAM_BOT_TOKEN`, `TELEGRAM_CHAT_ID`, `TELEGRAM_CONTROL_CHAT_IDS`,
`TELEGRAM_REPORT_INTERVAL_SECS` (300), `TELEGRAM_SILENCE_INDIVIDUAL_ALERTS`
(false), `TELEGRAM_ALERT_MARGINAL_REJECTS` (false),
`TELEGRAM_DEDUP_TTL_SEC` (30), `TELEGRAM_GLOBAL_THROTTLE_SEC` (1.5),
`TELEGRAM_HTTP_TIMEOUT_SEC` (8.0), `TELEGRAM_POLLING_ENABLED` (true unless
`0/false/no/off`). Message content and failure tolerance (Telegram down
never fails the trading loop) are preserved byte-for-byte.

## Workspace wiring (root owner)

This crate is ready for the root `Cargo.toml` to gain
`members += "apps/notifier"`. The bot depends on it by path
(`notifier = { path = "../notifier" }`); if the root instead registers a
`[workspace.dependencies]` entry, the bot dep can switch to
`notifier = { workspace = true }`.
