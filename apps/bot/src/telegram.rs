//! Telegram reporter + interactive dashboard bot (`getUpdates` + inline UI).
//!
//! Reads `TELEGRAM_BOT_TOKEN`, `TELEGRAM_CHAT_ID`, optional
//! `TELEGRAM_CONTROL_CHAT_IDS`, `TELEGRAM_REPORT_INTERVAL_SECS` (default 300),
//! `TELEGRAM_SILENCE_INDIVIDUAL_ALERTS` (default false), `TELEGRAM_DEDUP_TTL_SEC`
//! (default 30), `TELEGRAM_GLOBAL_THROTTLE_SEC` (default 1.5), and
//! `TELEGRAM_HTTP_TIMEOUT_SEC` (default 8.0).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arb_strategy::risk::KillSwitch;
use crossbeam_channel::{bounded, Receiver, Sender};
use serde_json::{json, Value};
use tracing::{debug, info, warn};

use crate::telegram_format::{
    escape_html, explain_rejection_ar, format_dashboard_funnel, format_dashboard_health,
    format_dashboard_overview, format_dashboard_prices, format_opportunity_alert,
    format_price_value, format_recent_opps_view, format_rejections_view, format_settlement_alert,
    format_token_amount_with_decimals, short_key, truncate_telegram_message,
};
pub use crate::telegram_format::{DashboardSnapshot, OpportunitySummary, SettlementSummary};

const DEFAULT_INTERVAL_SECS: u64 = 300;
const DEFAULT_DEDUP_TTL_SECS: u64 = 30;
const DEFAULT_GLOBAL_THROTTLE_MS: u64 = 1500;
const DEFAULT_HTTP_TIMEOUT_SECS: u64 = 8;
const MAX_DETAIL_LINES: usize = 5;
const MAX_RECENT_OPPS: usize = 40;
const MAX_RECENT_REJECTED: usize = 40;
const ALERT_CHANNEL_CAPACITY: usize = 512;

#[derive(Debug, Clone)]
struct OutboundAlert {
    html_text: String,
    with_dashboard_keyboard: bool,
}

#[derive(Debug, Default)]
struct SharedDashboardState {
    snapshot: DashboardSnapshot,
    recent_opps: VecDeque<OpportunitySummary>,
    recent_rejected: VecDeque<OpportunitySummary>,
    lifetime_rejections: BTreeMap<String, u64>,
    kill_switch: Option<KillSwitch>,
    kill_switch_file: Option<PathBuf>,
}

pub struct TelegramReporter {
    bot_token: Option<String>,
    chat_id: Option<String>,
    control_chat_ids: HashSet<String>,
    allowed_chat_ids: HashSet<String>,
    interval: Duration,
    dedup_ttl: Duration,
    silence_individual: bool,
    alert_marginal_rejects: bool,
    last_sent: Instant,
    evaluated_count: u64,
    submitted_count: u64,
    failed_count: u64,
    best_net_profit_raw: Option<i128>,
    failure_reasons: BTreeMap<String, u64>,
    recent_details: Vec<OpportunitySummary>,
    dedup_cache: HashMap<String, Instant>,
    shared: Arc<Mutex<SharedDashboardState>>,
    alert_tx: Option<Sender<OutboundAlert>>,
    workers_started: bool,
}

impl TelegramReporter {
    pub fn from_env() -> Self {
        let bot_token = std::env::var("TELEGRAM_BOT_TOKEN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let chat_id = std::env::var("TELEGRAM_CHAT_ID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let interval_secs = std::env::var("TELEGRAM_REPORT_INTERVAL_SECS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_INTERVAL_SECS);
        let dedup_ttl_secs = std::env::var("TELEGRAM_DEDUP_TTL_SEC")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_DEDUP_TTL_SECS);
        let silence_individual = std::env::var("TELEGRAM_SILENCE_INDIVIDUAL_ALERTS")
            .ok()
            .is_some_and(|v| {
                matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            });
        let alert_marginal_rejects = std::env::var("TELEGRAM_ALERT_MARGINAL_REJECTS")
            .ok()
            .is_some_and(|v| {
                matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            });

        let mut control_chat_ids =
            parse_chat_id_list(std::env::var("TELEGRAM_CONTROL_CHAT_IDS").ok().as_deref());
        if control_chat_ids.is_empty() {
            if let Some(id) = &chat_id {
                control_chat_ids.insert(id.clone());
            }
        }
        let mut allowed_chat_ids = control_chat_ids.clone();
        if let Some(id) = &chat_id {
            allowed_chat_ids.insert(id.clone());
        }

        Self {
            bot_token,
            chat_id,
            control_chat_ids,
            allowed_chat_ids,
            interval: Duration::from_secs(interval_secs),
            dedup_ttl: Duration::from_secs(dedup_ttl_secs),
            silence_individual,
            alert_marginal_rejects,
            last_sent: Instant::now(),
            evaluated_count: 0,
            submitted_count: 0,
            failed_count: 0,
            best_net_profit_raw: None,
            failure_reasons: BTreeMap::new(),
            recent_details: Vec::new(),
            dedup_cache: HashMap::new(),
            shared: Arc::new(Mutex::new(SharedDashboardState::default())),
            alert_tx: None,
            workers_started: false,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.bot_token.is_some() && self.chat_id.is_some()
    }

    pub fn start_dashboard(
        &mut self,
        initial_snapshot: DashboardSnapshot,
        kill_switch: KillSwitch,
        kill_switch_file: Option<PathBuf>,
    ) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.snapshot = initial_snapshot;
            guard.kill_switch = Some(kill_switch);
            guard.kill_switch_file = kill_switch_file;
        }
        if self.workers_started {
            return;
        }
        let (Some(token), Some(chat_id)) = (self.bot_token.clone(), self.chat_id.clone()) else {
            return;
        };
        self.workers_started = true;

        let (tx, rx) = bounded::<OutboundAlert>(ALERT_CHANNEL_CAPACITY);
        self.alert_tx = Some(tx);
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

        spawn_sender_worker(
            token.clone(),
            chat_id.clone(),
            throttle_ms,
            http_timeout_secs,
            rx,
        );
        spawn_dashboard_poller(
            token,
            chat_id,
            self.allowed_chat_ids.clone(),
            self.control_chat_ids.clone(),
            http_timeout_secs,
            Arc::clone(&self.shared),
        );
        info!("telegram dashboard bot and non-blocking alert worker started");
    }

    pub fn update_dashboard_snapshot(&mut self, snapshot: DashboardSnapshot) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.snapshot = snapshot;
        }
    }

    pub fn record(&mut self, summary: OpportunitySummary) {
        self.evaluated_count = self.evaluated_count.saturating_add(1);
        let is_submitted =
            summary.outcome.contains("Submitted") && summary.failure_reason.is_none();
        if let Some(reason) = &summary.failure_reason {
            self.failed_count = self.failed_count.saturating_add(1);
            *self.failure_reasons.entry(reason.clone()).or_insert(0) += 1;
        } else if is_submitted {
            self.submitted_count = self.submitted_count.saturating_add(1);
        }
        if let Some(net_profit_raw) = summary.net_profit_raw {
            self.best_net_profit_raw = Some(
                self.best_net_profit_raw
                    .map_or(net_profit_raw, |best| best.max(net_profit_raw)),
            );
        }
        if self.recent_details.len() < MAX_DETAIL_LINES {
            self.recent_details.push(summary.clone());
        }

        let is_marginal_reject = summary.stage == "MarginalRejected";
        if let Ok(mut guard) = self.shared.lock() {
            if !is_marginal_reject {
                if guard.recent_opps.len() >= MAX_RECENT_OPPS {
                    guard.recent_opps.pop_front();
                }
                guard.recent_opps.push_back(summary.clone());
            }
            if let Some(reason) = &summary.failure_reason {
                *guard.lifetime_rejections.entry(reason.clone()).or_insert(0) += 1;
                if !is_marginal_reject {
                    if guard.recent_rejected.len() >= MAX_RECENT_REJECTED {
                        guard.recent_rejected.pop_front();
                    }
                    guard.recent_rejected.push_back(summary.clone());
                }
            }
        }

        if self.is_enabled() && self.should_emit_individual_alert(&summary) {
            let html_text = format_opportunity_alert(&summary);
            self.enqueue_alert(OutboundAlert {
                html_text,
                with_dashboard_keyboard: false,
            });
        }
    }

    pub fn record_settlement(&self, settlement: &SettlementSummary) {
        if !self.is_enabled() {
            return;
        }
        let html_text = format_settlement_alert(settlement);
        self.enqueue_alert(OutboundAlert {
            html_text,
            with_dashboard_keyboard: false,
        });
    }

    pub fn notify_system_event(&self, title: &str, body: &str) {
        if !self.is_enabled() {
            return;
        }
        let html_text = truncate_telegram_message(&format!(
            "🔔 <b>{}</b>\n{}",
            escape_html(title),
            escape_html(body)
        ));
        self.enqueue_alert(OutboundAlert {
            html_text,
            with_dashboard_keyboard: false,
        });
    }

    fn should_emit_individual_alert(&mut self, summary: &OpportunitySummary) -> bool {
        if self.silence_individual {
            return false;
        }
        let is_submitted =
            summary.outcome.contains("Submitted") && summary.failure_reason.is_none();
        if is_submitted {
            return true;
        }
        if summary.stage == "MarginalRejected" && !self.alert_marginal_rejects {
            return false;
        }
        let dedup_key = format!(
            "{}|{}|{}|{}|{}",
            summary.pool_a,
            summary.pool_b,
            summary.stage,
            summary.outcome,
            summary.failure_reason.as_deref().unwrap_or("")
        );
        let now = Instant::now();
        if self.dedup_cache.len() > 2048 {
            self.dedup_cache
                .retain(|_, seen_at| now.duration_since(*seen_at) < self.dedup_ttl);
        }
        if let Some(prev) = self.dedup_cache.get(&dedup_key) {
            if now.duration_since(*prev) < self.dedup_ttl {
                return false;
            }
        }
        self.dedup_cache.insert(dedup_key, now);
        true
    }

    pub fn maybe_flush(&mut self) {
        if !self.is_enabled() || self.last_sent.elapsed() < self.interval {
            return;
        }
        let text = self.format_message();
        self.enqueue_alert(OutboundAlert {
            html_text: text,
            with_dashboard_keyboard: true,
        });
        self.reset_window();
    }

    pub fn format_message(&self) -> String {
        let best_str = match self.best_net_profit_raw {
            Some(v) => {
                if let Some(d) = self.recent_details.first() {
                    format_token_amount_with_decimals(v, &d.loan_mint, d.loan_decimals)
                } else {
                    v.to_string()
                }
            }
            None => "none".to_string(),
        };
        let mut out = format!(
            "📊 <b>SOLANA-HFT — التقرير الدوري</b>\n\
            ━━━━━━━━━━━━━━━━━━━━\n\
            • تقييمات: <code>{}</code> | إرسال: <code>{}</code> | مرفوض/فاشل: <code>{}</code>\n\
            • أفضل ربح صافي: <code>{}</code>\n",
            self.evaluated_count,
            self.submitted_count,
            self.failed_count,
            escape_html(&best_str),
        );
        if let Ok(guard) = self.shared.lock() {
            if !guard.snapshot.live_prices.is_empty() {
                out.push_str("\n💹 <b>الأسعار الحية للأحواض:</b>\n");
                for lp in guard.snapshot.live_prices.iter().take(4) {
                    out.push_str(&format!(
                        "• <b>{}</b> ({} ⇄ {}): <code>{}</code> / <code>{}</code> {} (<code>{:+.2} bps</code>)\n",
                        escape_html(&lp.pair_label),
                        escape_html(&lp.dex_a),
                        escape_html(&lp.dex_b),
                        escape_html(&format_price_value(lp.price_a)),
                        escape_html(&format_price_value(lp.price_b)),
                        escape_html(&lp.price_unit),
                        lp.spread_bps,
                    ));
                }
            }
        }
        if !self.recent_details.is_empty() {
            out.push_str("\n<b>أمثلة من الفرص:</b>\n");
            for (i, d) in self.recent_details.iter().enumerate() {
                let borrow_fmt = if d.borrow_amount > 0 {
                    format_token_amount_with_decimals(
                        i128::from(d.borrow_amount),
                        &d.loan_mint,
                        d.loan_decimals,
                    )
                } else {
                    "غير محدد".to_string()
                };
                let net_fmt = d.net_profit_raw.map_or_else(
                    || "غير محسوب".to_string(),
                    |value| format_token_amount_with_decimals(value, &d.loan_mint, d.loan_decimals),
                );
                let price_info = match (d.pool_a_price, d.pool_b_price) {
                    (Some(pa), Some(pb)) => {
                        let unit = d.price_unit.as_deref().unwrap_or("");
                        let sp = d
                            .spread_bps
                            .map(|s| format!(" ({s:+.2} bps)"))
                            .unwrap_or_default();
                        format!(
                            " | أسعار: <code>{}</code>/<code>{}</code> {}{}",
                            escape_html(&format_price_value(pa)),
                            escape_html(&format_price_value(pb)),
                            escape_html(unit),
                            escape_html(&sp),
                        )
                    }
                    _ => String::new(),
                };
                let outcome_txt = d.failure_reason.as_deref().unwrap_or(&d.outcome);
                out.push_str(&format!(
                    "{}. <code>{}</code> ⇄ <code>{}</code> | <code>{}</code>/<code>{}</code>{} | اقتراض: <code>{}</code> | صافي: <code>{}</code> | {}\n",
                    i + 1,
                    escape_html(&d.dex_a),
                    escape_html(&d.dex_b),
                    escape_html(&short_key(&d.pool_a)),
                    escape_html(&short_key(&d.pool_b)),
                    price_info,
                    escape_html(&borrow_fmt),
                    escape_html(&net_fmt),
                    escape_html(outcome_txt),
                ));
            }
        }
        if !self.failure_reasons.is_empty() {
            out.push_str("\n<b>ملخص أسباب عدم التنفيذ:</b>\n");
            for (reason, count) in &self.failure_reasons {
                let ar = explain_rejection_ar("", "", Some(reason));
                out.push_str(&format!(
                    "• <code>{count}</code>× {} <i>({})</i>\n",
                    escape_html(&ar),
                    escape_html(reason),
                ));
            }
        }
        truncate_telegram_message(&out)
    }

    fn enqueue_alert(&self, alert: OutboundAlert) {
        if let Some(tx) = &self.alert_tx {
            if tx.try_send(alert).is_err() {
                debug!("telegram alert channel full or disconnected; dropping alert");
            }
            return;
        }
        let (Some(token), Some(chat_id)) = (&self.bot_token, &self.chat_id) else {
            return;
        };
        let token = token.clone();
        let chat_id = chat_id.clone();
        std::thread::spawn(move || {
            let agent: ureq::Agent = ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(DEFAULT_HTTP_TIMEOUT_SECS)))
                .build()
                .into();
            let kb = if alert.with_dashboard_keyboard {
                Some(dashboard_inline_keyboard(false))
            } else {
                None
            };
            let _ = send_telegram_message(&agent, &token, &chat_id, &alert.html_text, kb);
        });
    }

    fn reset_window(&mut self) {
        self.last_sent = Instant::now();
        self.evaluated_count = 0;
        self.submitted_count = 0;
        self.failed_count = 0;
        self.best_net_profit_raw = None;
        self.failure_reasons.clear();
        self.recent_details.clear();
    }
}

fn parse_chat_id_list(raw: Option<&str>) -> HashSet<String> {
    raw.unwrap_or("")
        .split([',', ';', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn chat_id_json_value(chat_id: &str) -> Value {
    chat_id
        .trim()
        .parse::<i64>()
        .map(Value::from)
        .unwrap_or_else(|_| Value::String(chat_id.to_string()))
}

fn dashboard_inline_keyboard(kill_engaged: bool) -> Value {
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

fn redact_telegram_error(err: &str, token: &str) -> String {
    err.replace(token, "<REDACTED_TOKEN>")
}

fn send_telegram_message(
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

fn edit_telegram_message(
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

fn post_telegram_json(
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

fn spawn_sender_worker(
    token: String,
    chat_id: String,
    throttle_ms: u64,
    http_timeout_secs: u64,
    rx: Receiver<OutboundAlert>,
) {
    let _ = std::thread::Builder::new()
        .name("tg-alert-worker".to_string())
        .spawn(move || {
            let agent: ureq::Agent = ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(http_timeout_secs)))
                .build()
                .into();
            let min_gap = Duration::from_millis(throttle_ms);
            let mut last_send: Option<Instant> = None;
            while let Ok(alert) = rx.recv() {
                if let Some(prev) = last_send {
                    let elapsed = prev.elapsed();
                    if elapsed < min_gap {
                        std::thread::sleep(min_gap - elapsed);
                    }
                }
                let kb = if alert.with_dashboard_keyboard {
                    Some(dashboard_inline_keyboard(false))
                } else {
                    None
                };
                if let Err(retry_secs) =
                    send_telegram_message(&agent, &token, &chat_id, &alert.html_text, kb.clone())
                {
                    if retry_secs > 0 {
                        std::thread::sleep(Duration::from_secs(retry_secs));
                        let _ =
                            send_telegram_message(&agent, &token, &chat_id, &alert.html_text, kb);
                    }
                }
                last_send = Some(Instant::now());
            }
        });
}

fn spawn_dashboard_poller(
    token: String,
    primary_chat_id: String,
    allowed_chats: HashSet<String>,
    control_chats: HashSet<String>,
    http_timeout_secs: u64,
    shared: Arc<Mutex<SharedDashboardState>>,
) {
    let polling_enabled = std::env::var("TELEGRAM_POLLING_ENABLED")
        .ok()
        .map(|v| {
            !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
        .unwrap_or(true);
    if !polling_enabled {
        info!("telegram dashboard poller disabled via TELEGRAM_POLLING_ENABLED=false (outbound alerts remain active)");
        return;
    }
    let _ = std::thread::Builder::new()
        .name("tg-dashboard-poller".to_string())
        .spawn(move || {
            let poll_agent: ureq::Agent = ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(http_timeout_secs.max(25))))
                .build()
                .into();
            let cmd_agent: ureq::Agent = ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(http_timeout_secs)))
                .build()
                .into();

            register_bot_commands(&cmd_agent, &token);

            if let Some((text, kb)) = render_view("dash:overview", &shared) {
                let _ =
                    send_telegram_message(&cmd_agent, &token, &primary_chat_id, &text, Some(kb));
            }

            let mut offset: i64 = 0;
            let mut backoff_secs: u64 = 2;
            let mut conflict_warned = false;
            loop {
                let url = format!("https://api.telegram.org/bot{token}/getUpdates");
                let req_body = json!({
                    "offset": offset,
                    "timeout": 20,
                    "allowed_updates": ["message", "callback_query"]
                });
                let resp_res = poll_agent.post(&url).send_json(&req_body);
                let mut resp = match resp_res {
                    Ok(r) => {
                        backoff_secs = 2;
                        conflict_warned = false;
                        r
                    }
                    Err(err) => {
                        let sanitized = redact_telegram_error(&err.to_string(), &token);
                        if sanitized.contains("409") {
                            if !conflict_warned {
                                conflict_warned = true;
                                warn!(
                                    error = %sanitized,
                                    backoff_secs = 60,
                                    "telegram getUpdates 409 conflict (another bot instance is polling the same token); backing off"
                                );
                            }
                            std::thread::sleep(Duration::from_secs(60));
                            continue;
                        }
                        warn!(error = %sanitized, "telegram getUpdates failed; retrying");
                        std::thread::sleep(Duration::from_secs(backoff_secs));
                        backoff_secs = (backoff_secs * 2).min(30);
                        continue;
                    }
                };
                let parsed: Value = match resp.body_mut().read_json() {
                    Ok(v) => v,
                    Err(err) => {
                        warn!(error = %err, "telegram getUpdates JSON decode failed");
                        std::thread::sleep(Duration::from_secs(2));
                        continue;
                    }
                };
                let Some(updates) = parsed.get("result").and_then(Value::as_array) else {
                    let description = parsed
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("missing result array");
                    warn!(
                        description,
                        "telegram getUpdates returned non-array result; backing off"
                    );
                    std::thread::sleep(Duration::from_secs(backoff_secs));
                    backoff_secs = (backoff_secs * 2).min(30);
                    continue;
                };
                for upd in updates {
                    if let Some(uid) = upd.get("update_id").and_then(Value::as_i64) {
                        offset = offset.max(uid + 1);
                    }
                    handle_telegram_update(
                        &cmd_agent,
                        &token,
                        upd,
                        &allowed_chats,
                        &control_chats,
                        &shared,
                    );
                }
            }
        });
}

fn register_bot_commands(agent: &ureq::Agent, token: &str) {
    let url = format!("https://api.telegram.org/bot{token}/setMyCommands");
    let body = json!({
        "commands": [
            { "command": "dashboard", "description": "لوحة التحكم الحية" },
            { "command": "prices", "description": "الأسعار الحية للأحواض" },
            { "command": "status", "description": "حالة البوت والأداء" },
            { "command": "funnel", "description": "قمع اكتشاف الفرص" },
            { "command": "opps", "description": "آخر الفرص المسجلة" },
            { "command": "rejections", "description": "أسباب رفض التنفيذ" },
            { "command": "health", "description": "صحة الشبكة والحدود" }
        ]
    });
    let _ = post_telegram_json(agent, &url, token, &body);
}

fn handle_telegram_update(
    agent: &ureq::Agent,
    token: &str,
    upd: &Value,
    allowed_chats: &HashSet<String>,
    control_chats: &HashSet<String>,
    shared: &Arc<Mutex<SharedDashboardState>>,
) {
    if let Some(cb) = upd.get("callback_query") {
        let cb_id = cb.get("id").and_then(Value::as_str).unwrap_or("");
        let data = cb.get("data").and_then(Value::as_str).unwrap_or("");
        let msg = cb.get("message");
        let chat_id = msg
            .and_then(|m| m.get("chat"))
            .and_then(|c| c.get("id"))
            .and_then(Value::as_i64)
            .map(|id| id.to_string())
            .unwrap_or_default();
        let message_id = msg
            .and_then(|m| m.get("message_id"))
            .and_then(Value::as_i64);

        if !allowed_chats.contains(&chat_id) {
            answer_callback(agent, token, cb_id, "غير مصرح لهذا الحساب");
            return;
        }

        if data == "kill:engage" || data == "kill:clear" {
            if !control_chats.contains(&chat_id) {
                answer_callback(
                    agent,
                    token,
                    cb_id,
                    "أمر التحكم مقتصر على TELEGRAM_CONTROL_CHAT_IDS",
                );
                return;
            }
            let status_note = toggle_kill_switch(shared, data == "kill:engage");
            answer_callback(agent, token, cb_id, &status_note);
            if let (Some(mid), Some((text, kb))) =
                (message_id, render_view("dash:overview", shared))
            {
                edit_telegram_message(agent, token, &chat_id, mid, &text, Some(kb));
            }
            return;
        }

        answer_callback(agent, token, cb_id, "تم التحديث");
        if let (Some(mid), Some((text, kb))) = (message_id, render_view(data, shared)) {
            edit_telegram_message(agent, token, &chat_id, mid, &text, Some(kb));
        }
        return;
    }

    if let Some(msg) = upd.get("message") {
        let chat_id = msg
            .get("chat")
            .and_then(|c| c.get("id"))
            .and_then(Value::as_i64)
            .map(|id| id.to_string())
            .unwrap_or_default();
        if !allowed_chats.contains(&chat_id) {
            return;
        }
        let text = msg.get("text").and_then(Value::as_str).unwrap_or("").trim();
        let cmd = text.split_whitespace().next().unwrap_or("");
        let cmd_base = cmd.split('@').next().unwrap_or(cmd);
        let view_key = match cmd_base {
            "/start" | "/dashboard" | "/status" | "/help" => "dash:overview",
            "/prices" => "dash:prices",
            "/funnel" => "dash:funnel",
            "/opps" => "dash:opps",
            "/rejections" => "dash:rejections",
            "/health" => "dash:health",
            _ => return,
        };
        if let Some((reply, kb)) = render_view(view_key, shared) {
            let _ = send_telegram_message(agent, token, &chat_id, &reply, Some(kb));
        }
    }
}

fn answer_callback(agent: &ureq::Agent, token: &str, callback_query_id: &str, text: &str) {
    if callback_query_id.is_empty() {
        return;
    }
    let url = format!("https://api.telegram.org/bot{token}/answerCallbackQuery");
    let body = json!({
        "callback_query_id": callback_query_id,
        "text": text,
    });
    let _ = post_telegram_json(agent, &url, token, &body);
}

fn toggle_kill_switch(shared: &Arc<Mutex<SharedDashboardState>>, engage: bool) -> String {
    let Ok(mut guard) = shared.lock() else {
        return "تعذر قفل الحالة".to_string();
    };
    let ks = guard.kill_switch.as_ref().map(KillSwitch::clone_handle);
    let ks_file = guard.kill_switch_file.clone();
    if engage {
        let mut marker_warning: Option<String> = None;
        if let Some(path) = &ks_file {
            if let Some(parent) = path.parent() {
                if let Err(err) = std::fs::create_dir_all(parent) {
                    tracing::error!(path = %path.display(), error = %err, "failed to create kill-switch marker parent directory");
                    marker_warning = Some(format!("تعذر إنشاء مجلد ملف الحماية: {err}"));
                }
            }
            if marker_warning.is_none() {
                if let Err(err) = std::fs::write(path, "engaged via Telegram dashboard\n") {
                    tracing::error!(path = %path.display(), error = %err, "failed to persist kill-switch marker file");
                    marker_warning = Some(format!("تعذر حفظ ملف الحماية على القرص: {err}"));
                }
            }
        }
        if let Some(switch) = &ks {
            switch.engage_manual("engaged via Telegram dashboard");
        }
        guard.snapshot.kill_switch_engaged = true;
        guard.snapshot.kill_switch_reason = Some("engaged via Telegram dashboard".to_string());
        match marker_warning {
            Some(warn) => format!("تم تفعيل Kill Switch في الذاكرة فقط ({warn})"),
            None => "تم تفعيل Kill Switch".to_string(),
        }
    } else {
        if let Some(path) = &ks_file {
            if path.exists() {
                if let Err(err) = std::fs::remove_file(path) {
                    tracing::error!(path = %path.display(), error = %err, "failed to remove kill-switch marker file");
                    return format!(
                        "فشلت إزالة Kill Switch: تعذر حذف ملف الحماية على القرص ({err})"
                    );
                }
            }
        }
        if let Some(switch) = &ks {
            switch.reset("cleared via Telegram dashboard");
        }
        guard.snapshot.kill_switch_engaged = false;
        guard.snapshot.kill_switch_reason = None;
        "تم إزالة Kill Switch".to_string()
    }
}

fn render_view(
    view_key: &str,
    shared: &Arc<Mutex<SharedDashboardState>>,
) -> Option<(String, Value)> {
    let guard = shared.lock().ok()?;
    let kill_engaged = guard.snapshot.kill_switch_engaged;
    let text = match view_key {
        "dash:prices" => format_dashboard_prices(&guard.snapshot),
        "dash:funnel" => format_dashboard_funnel(&guard.snapshot),
        "dash:health" => format_dashboard_health(&guard.snapshot),
        "dash:opps" => {
            let items: Vec<OpportunitySummary> = guard.recent_opps.iter().cloned().collect();
            format_recent_opps_view(&items)
        }
        "dash:rejections" => {
            let items: Vec<OpportunitySummary> = guard.recent_rejected.iter().cloned().collect();
            format_rejections_view(&guard.lifetime_rejections, &items)
        }
        _ => format_dashboard_overview(&guard.snapshot),
    };
    Some((text, dashboard_inline_keyboard(kill_engaged)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_summary(
        stage: &str,
        outcome: &str,
        failure_reason: Option<&str>,
    ) -> OpportunitySummary {
        OpportunitySummary {
            route_kind: "2-Leg".into(),
            dex_a: "Meteora DLMM".into(),
            dex_b: "Raydium CLMM".into(),
            pool_a: "PoolA111".into(),
            pool_b: "PoolB222".into(),
            hops_summary: None,
            hop_quote_summary: None,
            loan_mint: "So11111111111111111111111111111111111111112".into(),
            other_mint: Some("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v".into()),
            loan_decimals: Some(9),
            other_decimals: Some(6),
            pool_a_price: Some(140.5),
            pool_b_price: Some(140.2),
            price_unit: Some("USDC/WSOL".into()),
            spread_bps: Some(-21.35),
            probe_amount_in: None,
            probe_swap1_out: None,
            probe_swap2_out: None,
            borrow_amount: 1_000_000,
            flash_fee: Some(1),
            total_repayment_raw: Some(1_000_001),
            swap1_output: Some(500_000),
            swap1_fee: Some(100),
            swap2_output: Some(1_000_500),
            swap2_fee: Some(100),
            gross_profit_raw: Some(499),
            net_profit_raw: Some(-500),
            min_required_profit_raw: 10_000,
            network_fee_lamports: 5_000,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            expected_p_land_bps: Some(2500),
            measured_cu_limit: Some(200_000),
            units_consumed: None,
            quote_slot: Some(12345),
            signature: None,
            bundle_id: None,
            stage: stage.into(),
            decision: "test".into(),
            outcome: outcome.into(),
            failure_reason: failure_reason.map(ToString::to_string),
        }
    }

    #[test]
    fn formats_opportunities_and_failure_reasons() {
        let mut rep = TelegramReporter::from_env();
        rep.record(sample_summary(
            "ProfitCalculated",
            "Rejected",
            Some("net profit below threshold"),
        ));
        let msg = rep.format_message();
        assert!(msg.contains("تقييمات: <code>1</code>"));
        assert!(msg.contains("Meteora DLMM"));
        assert!(msg.contains("Raydium CLMM"));
        assert!(msg.contains("net profit below threshold"));
    }

    #[test]
    fn skips_marginal_rejects_but_emits_and_dedups_post_marginal_rejections() {
        let mut rep = TelegramReporter::from_env();
        rep.silence_individual = false;
        rep.alert_marginal_rejects = false;
        rep.dedup_ttl = Duration::from_secs(60);

        let marginal = sample_summary(
            "MarginalRejected",
            "MarginalRejected",
            Some("marginal spread filter rejected"),
        );
        assert!(!rep.should_emit_individual_alert(&marginal));

        let risk_rej = sample_summary("Profitable", "Rejected", Some("slippage exceeded"));
        assert!(rep.should_emit_individual_alert(&risk_rej));
        assert!(!rep.should_emit_individual_alert(&risk_rej));

        let submitted = sample_summary("SubmissionAuthorized", "Submitted", None);
        assert!(rep.should_emit_individual_alert(&submitted));
        assert!(rep.should_emit_individual_alert(&submitted));
    }

    #[test]
    fn chat_id_serializes_as_number_when_numeric() {
        let value = chat_id_json_value("-1001234567890");
        assert!(value.is_number());
        let set = parse_chat_id_list(Some("123, 456;789"));
        assert_eq!(set.len(), 3);
        assert!(set.contains("456"));
    }
}
