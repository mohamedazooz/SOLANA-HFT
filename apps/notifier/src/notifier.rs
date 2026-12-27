//! Bounded, non-blocking outbound Telegram delivery.
//!
//! Extracted from the bot hot path (`apps/bot/src/telegram.rs`): callers
//! hand a [`NotifyEvent`] to [`Notifier::try_notify`] and return immediately.
//! A single detached worker thread drains the channel sequentially, so
//! Telegram rate limits (including the 429 retry below) are preserved by
//! construction and no HTTP/formatting work runs on the caller's thread.
//!
//! Channel capacity: [`DEFAULT_CHANNEL_CAPACITY`] (256). At the default
//! 1.5s global throttle this is ~6.4 minutes of backlog — far beyond any
//! real alert burst — while still bounding memory if Telegram is down for
//! a long stretch. Overflow is never awaited: the event is dropped, the
//! dropped counter (see [`Notifier::dropped_count`]) is incremented, and a
//! `debug!` line is emitted, exactly the best-effort posture the old
//! in-bot `try_send` had.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc::{Receiver, SyncSender},
    Arc,
};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{debug, warn};

use crate::format::{
    escape_html, format_opportunity_alert, format_settlement_alert, truncate_telegram_message,
    OpportunitySummary, SettlementSummary,
};

/// Default outbound channel capacity. See the module docs for justification.
pub const DEFAULT_CHANNEL_CAPACITY: usize = 256;

const DEFAULT_GLOBAL_THROTTLE_MS: u64 = 1500;
const DEFAULT_HTTP_TIMEOUT_SECS: u64 = 8;

/// One outbound Telegram notification, mirroring every former
/// `TelegramReporter` enqueue call site in the bot:
///
/// - opportunity alert (`record`) -> [`NotifyEvent::Opportunity`]
/// - settlement alert (`record_settlement`) -> [`NotifyEvent::Settlement`]
/// - system event (`notify_system_event`) -> [`NotifyEvent::System`]
/// - periodic report (`maybe_flush`) -> [`NotifyEvent::PeriodicReport`]
///
/// `Opportunity`/`Settlement` payloads are rendered by the worker with the
/// same pure formatters the bot used inline, so message bytes are unchanged;
/// rendering simply no longer happens on the trading-loop thread.
/// `PeriodicReport` carries the already-rendered report text because the
/// periodic aggregation window still lives in the reporter this round.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NotifyEvent {
    /// Opportunity alert; rendered with `format_opportunity_alert`.
    Opportunity(Box<OpportunitySummary>),
    /// Settlement (finalized trade) alert; rendered with
    /// `format_settlement_alert`.
    Settlement(SettlementSummary),
    /// System event, rendered as `🔔 <b>{title}</b>\n{body}` (HTML-escaped).
    System {
        /// Short system-event title.
        title: String,
        /// System-event body.
        body: String,
    },
    /// Periodic report with pre-rendered HTML text; sent with the dashboard
    /// inline keyboard, as before.
    PeriodicReport {
        /// Pre-rendered periodic report HTML.
        html_text: String,
    },
}

impl NotifyEvent {
    /// Render to `(html_text, with_dashboard_keyboard)` — the exact pair the
    /// old in-bot `OutboundAlert` carried.
    pub fn render(&self) -> (String, bool) {
        match self {
            NotifyEvent::Opportunity(summary) => (format_opportunity_alert(summary), false),
            NotifyEvent::Settlement(settlement) => (format_settlement_alert(settlement), false),
            NotifyEvent::System { title, body } => (
                truncate_telegram_message(&format!(
                    "🔔 <b>{}</b>\n{}",
                    escape_html(title),
                    escape_html(body)
                )),
                false,
            ),
            NotifyEvent::PeriodicReport { html_text } => (html_text.clone(), true),
        }
    }
}

/// Telegram credentials/throttle configuration. Field defaults and env var
/// names are identical to the former bot-side parsing
/// (`TELEGRAM_GLOBAL_THROTTLE_SEC` default 1.5, `TELEGRAM_HTTP_TIMEOUT_SEC`
/// default 8.0, ceiled, minimum 1).
#[derive(Debug, Clone)]
pub struct NotifierConfig {
    /// Telegram bot token (`TELEGRAM_BOT_TOKEN`).
    pub bot_token: String,
    /// Primary chat id (`TELEGRAM_CHAT_ID`); numeric ids serialize as JSON
    /// numbers, as before.
    pub chat_id: String,
    /// Minimum gap between sends, milliseconds.
    pub throttle_ms: u64,
    /// Per-request HTTP timeout, seconds.
    pub http_timeout_secs: u64,
    /// Bounded outbound channel capacity.
    pub channel_capacity: usize,
}

impl NotifierConfig {
    /// Build from explicit credentials plus the legacy throttle/timeout
    /// env parsing (`TELEGRAM_GLOBAL_THROTTLE_SEC`, `TELEGRAM_HTTP_TIMEOUT_SEC`).
    pub fn new(
        bot_token: String,
        chat_id: String,
        throttle_ms: u64,
        http_timeout_secs: u64,
    ) -> Self {
        Self {
            bot_token,
            chat_id,
            throttle_ms,
            http_timeout_secs,
            channel_capacity: DEFAULT_CHANNEL_CAPACITY,
        }
    }

    /// Build from the environment. Returns `None` exactly when
    /// `TELEGRAM_BOT_TOKEN` or `TELEGRAM_CHAT_ID` is unset/blank — the same
    /// condition under which the old reporter considered itself disabled.
    pub fn from_env() -> Option<Self> {
        let bot_token = std::env::var("TELEGRAM_BOT_TOKEN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())?;
        let chat_id = std::env::var("TELEGRAM_CHAT_ID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())?;
        let throttle_ms = std::env::var("TELEGRAM_GLOBAL_THROTTLE_SEC")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| *v >= 0.0 && v.is_finite())
            .map_or(DEFAULT_GLOBAL_THROTTLE_MS, |s| (s * 1000.0) as u64);
        let http_timeout_secs = std::env::var("TELEGRAM_HTTP_TIMEOUT_SEC")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| *v >= 1.0 && v.is_finite())
            .map_or(DEFAULT_HTTP_TIMEOUT_SECS, |s| s.ceil() as u64);
        Some(Self::new(
            bot_token,
            chat_id,
            throttle_ms,
            http_timeout_secs,
        ))
    }

    /// Whether both credentials are present.
    pub fn is_enabled(&self) -> bool {
        !self.bot_token.is_empty() && !self.chat_id.is_empty()
    }
}

/// Transport seam for the outbound worker. The production implementation is
/// [`UreqTransport`]; tests inject a fake so the channel-full drop path is
/// exercisable without network. Errors are the retry delay in seconds
/// (`5` on HTTP 429, `0` otherwise), mirroring the former worker.
pub trait TelegramTransport: Send + Sync + 'static {
    /// Send one message. `reply_markup`, when present, is attached verbatim.
    fn send_message(
        &self,
        token: &str,
        chat_id: &str,
        html_text: &str,
        reply_markup: Option<Value>,
    ) -> Result<(), u64>;
}

/// Production [`TelegramTransport`] over a `ureq` agent (same client, JSON
/// feature, and timeout handling the bot used inline).
pub struct UreqTransport {
    agent: ureq::Agent,
}

impl UreqTransport {
    /// Build with a global per-request timeout of `timeout_secs`.
    pub fn new(timeout_secs: u64) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(timeout_secs)))
            .build()
            .into();
        Self { agent }
    }

    /// Build around an existing agent.
    pub fn from_agent(agent: ureq::Agent) -> Self {
        Self { agent }
    }
}

impl TelegramTransport for UreqTransport {
    fn send_message(
        &self,
        token: &str,
        chat_id: &str,
        html_text: &str,
        reply_markup: Option<Value>,
    ) -> Result<(), u64> {
        send_telegram_message(&self.agent, token, chat_id, html_text, reply_markup)
    }
}

/// Non-blocking handle to the detached outbound worker. Cheap to hold by
/// value; `try_notify` never awaits, never panics, and never fails the
/// caller — Telegram being down at worst drops events (counted).
pub struct Notifier {
    tx: Option<SyncSender<NotifyEvent>>,
    dropped: Arc<AtomicU64>,
    enabled: bool,
}

impl Notifier {
    /// Start the worker with the production `ureq` transport. When the
    /// config has no credentials this is a disabled handle (no thread).
    pub fn from_config(config: NotifierConfig) -> Self {
        let transport: Arc<dyn TelegramTransport> =
            Arc::new(UreqTransport::new(config.http_timeout_secs));
        Self::with_transport(config, transport)
    }

    /// Start from the environment (`TELEGRAM_BOT_TOKEN`/`TELEGRAM_CHAT_ID`
    /// plus throttle/timeout vars). Missing credentials yield a disabled
    /// handle — events are dropped (and counted), never an error.
    pub fn from_env() -> Self {
        match NotifierConfig::from_env() {
            Some(config) => Self::from_config(config),
            None => Self::disabled(),
        }
    }

    /// A handle with no worker. `try_notify` drops (and counts) every event.
    pub fn disabled() -> Self {
        Self {
            tx: None,
            dropped: Arc::new(AtomicU64::new(0)),
            enabled: false,
        }
    }

    /// Start the worker around an arbitrary [`TelegramTransport`] (the test
    /// seam; production code uses [`Notifier::from_config`]).
    pub fn with_transport(config: NotifierConfig, transport: Arc<dyn TelegramTransport>) -> Self {
        if !config.is_enabled() {
            return Self::disabled();
        }
        let (tx, rx) = std::sync::mpsc::sync_channel::<NotifyEvent>(config.channel_capacity.max(1));
        spawn_sender_worker(
            config.bot_token.clone(),
            config.chat_id.clone(),
            config.throttle_ms,
            rx,
            transport,
        );
        Self {
            tx: Some(tx),
            dropped: Arc::new(AtomicU64::new(0)),
            enabled: true,
        }
    }

    /// Whether a worker is running.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Events presented but not queued (channel full, worker gone, or
    /// disabled). This is the extraction's drop counter; it replaces the
    /// old silent `debug!`-only drop in the bot.
    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Queue one event without ever blocking. Returns `true` iff queued.
    /// On a full/disconnected channel (or a disabled notifier) the event is
    /// dropped, counted, and `false` is returned — the trading loop is
    /// never delayed by Telegram.
    pub fn try_notify(&self, event: NotifyEvent) -> bool {
        let Some(tx) = &self.tx else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        match tx.try_send(event) {
            Ok(()) => true,
            Err(err) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                debug!(
                    error = %err,
                    dropped_total = self.dropped.load(Ordering::Relaxed),
                    "telegram alert channel full or disconnected; dropping alert"
                );
                false
            }
        }
    }
}

fn spawn_sender_worker(
    token: String,
    chat_id: String,
    throttle_ms: u64,
    rx: Receiver<NotifyEvent>,
    transport: Arc<dyn TelegramTransport>,
) {
    if let Err(err) = std::thread::Builder::new()
        .name("tg-alert-worker".to_string())
        .spawn(move || {
            let min_gap = Duration::from_millis(throttle_ms);
            let mut last_send: Option<Instant> = None;
            while let Ok(event) = rx.recv() {
                let (html_text, with_dashboard_keyboard) = event.render();
                if let Some(prev) = last_send {
                    let elapsed = prev.elapsed();
                    if elapsed < min_gap {
                        std::thread::sleep(min_gap - elapsed);
                    }
                }
                let kb = if with_dashboard_keyboard {
                    Some(dashboard_inline_keyboard(false))
                } else {
                    None
                };
                if let Err(retry_secs) =
                    transport.send_message(&token, &chat_id, &html_text, kb.clone())
                {
                    if retry_secs > 0 {
                        std::thread::sleep(Duration::from_secs(retry_secs));
                        if let Err(retry_err) =
                            transport.send_message(&token, &chat_id, &html_text, kb)
                        {
                            warn!(
                                retry_secs = retry_err,
                                "telegram alert delivery failed again after retry; dropping alert"
                            );
                        }
                    }
                }
                last_send = Some(Instant::now());
            }
        })
    {
        // The receiver is dropped with the failed closure, so later
        // `try_notify` calls fail as disconnected and are counted; log the
        // spawn failure itself instead of discarding it silently.
        warn!(
            error = %err,
            "failed to spawn telegram alert worker thread; alerts will be counted as dropped"
        );
    }
}

/// Numeric chat ids serialize as JSON numbers, as before.
pub(crate) fn chat_id_json_value(chat_id: &str) -> Value {
    chat_id
        .trim()
        .parse::<i64>()
        .map(Value::from)
        .unwrap_or_else(|_| Value::String(chat_id.to_string()))
}

/// Dashboard inline keyboard markup (moved verbatim from the bot reporter).
pub(crate) fn dashboard_inline_keyboard(kill_engaged: bool) -> Value {
    let kill_btn = if kill_engaged {
        json!({ "text": "✅ إزالة Kill Switch", "callback_data": "kill:clear" })
    } else {
        json!({ "text": "🛑 إيقاف طارئ (Kill Switch)", "callback_data": "kill:engage" })
    };
    json!({
        "inline_keyboard": [
            [
                { "text": "🔄 تحديث الداش بورد", "callback_data": "dash:overview" },
                { "text": "💹 الأسعار الحية", "callback_data": "dash:prices" }
            ],
            [
                { "text": "📊 قمع الفرص", "callback_data": "dash:funnel" },
                { "text": "💎 آخر الفرص", "callback_data": "dash:opps" }
            ],
            [
                { "text": "🚫 أسباب الرفض", "callback_data": "dash:rejections" },
                { "text": "⚙️ الصحة والحدود", "callback_data": "dash:health" }
            ],
            [
                kill_btn
            ]
        ]
    })
}

pub(crate) fn redact_telegram_error(err: &str, token: &str) -> String {
    err.replace(token, "<REDACTED_TOKEN>")
}

/// `sendMessage` over `ureq` (moved verbatim from the bot reporter).
pub(crate) fn send_telegram_message(
    agent: &ureq::Agent,
    token: &str,
    chat_id: &str,
    html_text: &str,
    reply_markup: Option<Value>,
) -> Result<(), u64> {
    let url = format!("https://api.telegram.org/bot{token}/sendMessage");
    let mut body = json!({
        "chat_id": chat_id_json_value(chat_id),
        "text": truncate_telegram_message(html_text),
        "parse_mode": "HTML",
        "disable_web_page_preview": true,
    });
    if let Some(kb) = reply_markup {
        body["reply_markup"] = kb;
    }
    post_telegram_json(agent, &url, token, &body)
}

/// `editMessageText` over `ureq` (moved verbatim from the bot reporter).
pub(crate) fn edit_telegram_message(
    agent: &ureq::Agent,
    token: &str,
    chat_id: &str,
    message_id: i64,
    html_text: &str,
    reply_markup: Option<Value>,
) {
    let url = format!("https://api.telegram.org/bot{token}/editMessageText");
    let mut body = json!({
        "chat_id": chat_id_json_value(chat_id),
        "message_id": message_id,
        "text": truncate_telegram_message(html_text),
        "parse_mode": "HTML",
        "disable_web_page_preview": true,
    });
    if let Some(kb) = reply_markup {
        body["reply_markup"] = kb;
    }
    let _ = post_telegram_json(agent, &url, token, &body);
}

/// POST a JSON body to a Telegram endpoint (moved verbatim). HTTP 429 maps
/// to a 5-second retry hint; other errors are logged (token-redacted) and
/// map to `0` (no retry), as before.
pub(crate) fn post_telegram_json(
    agent: &ureq::Agent,
    url: &str,
    token: &str,
    body: &Value,
) -> Result<(), u64> {
    match agent.post(url).send_json(body) {
        Ok(_) => Ok(()),
        Err(ureq::Error::StatusCode(429)) => Err(5),
        Err(err) => {
            let sanitized = redact_telegram_error(&err.to_string(), token);
            warn!(error = %sanitized, "telegram api call failed");
            Err(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    /// Fake transport whose first send blocks until the test releases it,
    /// so the bounded channel can be filled deterministically.
    struct BlockingTransport {
        entered: Arc<AtomicUsize>,
        release: Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
    }

    impl TelegramTransport for BlockingTransport {
        fn send_message(
            &self,
            _token: &str,
            _chat_id: &str,
            _html_text: &str,
            _reply_markup: Option<Value>,
        ) -> Result<(), u64> {
            self.entered.fetch_add(1, Ordering::SeqCst);
            // Err (sender dropped) also unblocks: later sends pass through.
            let _ = self.release.lock().expect("release lock").recv();
            Ok(())
        }
    }

    #[test]
    fn try_notify_drops_and_counts_when_channel_full() {
        let entered = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let transport: Arc<dyn TelegramTransport> = Arc::new(BlockingTransport {
            entered: Arc::clone(&entered),
            release: Arc::new(Mutex::new(release_rx)),
        });
        let mut config = NotifierConfig::new("token".to_string(), "123".to_string(), 0, 8);
        config.channel_capacity = 1;
        let notifier = Notifier::with_transport(config, transport);

        let event = || NotifyEvent::System {
            title: "t".to_string(),
            body: "b".to_string(),
        };
        // Worker picks up event 1 and blocks inside the fake transport.
        assert!(notifier.try_notify(event()));
        for _ in 0..200 {
            if entered.load(Ordering::SeqCst) >= 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            entered.load(Ordering::SeqCst),
            1,
            "worker never entered send"
        );
        // Event 2 fills the capacity-1 channel; event 3 must drop, not block.
        assert!(notifier.try_notify(event()));
        assert!(!notifier.try_notify(event()));
        assert_eq!(notifier.dropped_count(), 1);

        drop(release_tx);
    }

    #[test]
    fn notify_event_json_round_trip() {
        let event = NotifyEvent::System {
            title: "t".to_string(),
            body: "b".to_string(),
        };
        let line = serde_json::to_string(&event).expect("serialize");
        let back: NotifyEvent = serde_json::from_str(&line).expect("deserialize");
        let (html, kb) = back.render();
        assert_eq!(html, "🔔 <b>t</b>\nb");
        assert!(!kb);
    }
}
