//! Periodic (default 5-minute) Telegram summary reporter for arbitrage cycles.
//!
//! Reads `TELEGRAM_BOT_TOKEN`, `TELEGRAM_CHAT_ID`, and optional
//! `TELEGRAM_REPORT_INTERVAL_SECS` (default `300`) from the environment.
//! When token or chat ID is absent, reporting is disabled cleanly without
//! affecting execution.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tracing::warn;

const DEFAULT_INTERVAL_SECS: u64 = 300;
const MAX_DETAIL_LINES: usize = 5;
const TELEGRAM_MAX_MESSAGE_CHARS: usize = 4096;

fn truncate_telegram_message(text: &str) -> String {
    if text.len() <= TELEGRAM_MAX_MESSAGE_CHARS {
        return text.to_string();
    }
    let mut end = TELEGRAM_MAX_MESSAGE_CHARS.saturating_sub(3);
    while !text.is_char_boundary(end) && end > 0 {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

#[derive(Debug, Clone)]
pub struct OpportunitySummary {
    pub dex_a: String,
    pub dex_b: String,
    pub pool_a: String,
    pub pool_b: String,
    pub loan_mint: String,
    pub borrow_amount: u64,
    pub net_profit_raw: i128,
    pub outcome: String,
    pub failure_reason: Option<String>,
}

pub struct TelegramReporter {
    bot_token: Option<String>,
    chat_id: Option<String>,
    interval: Duration,
    last_sent: Instant,
    agent: ureq::Agent,
    evaluated_count: u64,
    submitted_count: u64,
    failed_count: u64,
    best_net_profit_raw: Option<i128>,
    failure_reasons: BTreeMap<String, u64>,
    recent_details: Vec<OpportunitySummary>,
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
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .into();
        Self {
            bot_token,
            chat_id,
            interval: Duration::from_secs(interval_secs),
            last_sent: Instant::now(),
            agent,
            evaluated_count: 0,
            submitted_count: 0,
            failed_count: 0,
            best_net_profit_raw: None,
            failure_reasons: BTreeMap::new(),
            recent_details: Vec::new(),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.bot_token.is_some() && self.chat_id.is_some()
    }

    pub fn record(&mut self, summary: OpportunitySummary) {
        self.evaluated_count = self.evaluated_count.saturating_add(1);
        if let Some(reason) = &summary.failure_reason {
            self.failed_count = self.failed_count.saturating_add(1);
            *self.failure_reasons.entry(reason.clone()).or_insert(0) += 1;
        } else if summary.outcome.contains("Submitted") {
            self.submitted_count = self.submitted_count.saturating_add(1);
        }
        self.best_net_profit_raw = Some(
            self.best_net_profit_raw
                .map_or(summary.net_profit_raw, |b| b.max(summary.net_profit_raw)),
        );
        if self.recent_details.len() < MAX_DETAIL_LINES {
            self.recent_details.push(summary);
        }
    }

    pub fn maybe_flush(&mut self) {
        if !self.is_enabled() || self.last_sent.elapsed() < self.interval {
            return;
        }
        let text = self.format_message();
        self.send_text(&text);
        self.reset_window();
    }

    pub fn format_message(&self) -> String {
        let mut out = format!(
            "SOLANA-HFT 5m Report\nEvaluated: {} | Submitted: {} | Failed: {}\nBest Net Profit (raw): {}\n",
            self.evaluated_count,
            self.submitted_count,
            self.failed_count,
            self.best_net_profit_raw
                .map_or_else(|| "none".to_string(), |v| v.to_string()),
        );
        if !self.recent_details.is_empty() {
            out.push_str("\nOpportunities:\n");
            for (i, d) in self.recent_details.iter().enumerate() {
                out.push_str(&format!(
                    "{}. {} <-> {} | Pools: {} / {} | Mint: {} | Borrow: {} | Net: {} | {}\n",
                    i + 1,
                    d.dex_a,
                    d.dex_b,
                    d.pool_a,
                    d.pool_b,
                    d.loan_mint,
                    d.borrow_amount,
                    d.net_profit_raw,
                    d.failure_reason.as_deref().unwrap_or(&d.outcome),
                ));
            }
        }
        if !self.failure_reasons.is_empty() {
            out.push_str("\nFailure Reasons:\n");
            for (reason, count) in &self.failure_reasons {
                out.push_str(&format!("- {reason}: {count}\n"));
            }
        }
        out
    }

    fn send_text(&self, text: &str) {
        let (Some(token), Some(chat_id)) = (&self.bot_token, &self.chat_id) else {
            return;
        };
        let truncated = truncate_telegram_message(text);
        let chat_id_value = chat_id
            .trim()
            .parse::<i64>()
            .map(serde_json::Value::from)
            .unwrap_or_else(|_| serde_json::Value::String(chat_id.clone()));
        let url = format!("https://api.telegram.org/bot{token}/sendMessage");
        let body = serde_json::json!({
            "chat_id": chat_id_value,
            "text": truncated,
            "disable_web_page_preview": true,
        });
        let token = token.clone();
        std::thread::spawn(move || {
            let agent: ureq::Agent = ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(5)))
                .build()
                .into();
            if let Err(err) = agent.post(&url).send_json(&body) {
                warn!(error = %err, "telegram report delivery failed");
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_opportunities_and_failure_reasons() {
        let mut rep = TelegramReporter {
            bot_token: None,
            chat_id: None,
            interval: Duration::from_secs(300),
            last_sent: Instant::now(),
            agent: ureq::Agent::new_with_defaults(),
            evaluated_count: 0,
            submitted_count: 0,
            failed_count: 0,
            best_net_profit_raw: None,
            failure_reasons: BTreeMap::new(),
            recent_details: Vec::new(),
        };
        rep.record(OpportunitySummary {
            dex_a: "Meteora DLMM".into(),
            dex_b: "Raydium CLMM".into(),
            pool_a: "PoolA111".into(),
            pool_b: "PoolB222".into(),
            loan_mint: "So11111111111111111111111111111111111111112".into(),
            borrow_amount: 1_000_000,
            net_profit_raw: -500,
            outcome: "Rejected".into(),
            failure_reason: Some("net profit below threshold".into()),
        });
        let msg = rep.format_message();
        assert!(msg.contains("Evaluated: 1 | Submitted: 0 | Failed: 1"));
        assert!(msg.contains("Meteora DLMM <-> Raydium CLMM"));
        assert!(msg.contains("PoolA111 / PoolB222"));
        assert!(msg.contains("Borrow: 1000000"));
        assert!(msg.contains("net profit below threshold"));
    }

    #[test]
    fn chat_id_serializes_as_number_when_numeric() {
        let id = "-1001234567890";
        let value = id
            .trim()
            .parse::<i64>()
            .map(serde_json::Value::from)
            .unwrap_or_else(|_| serde_json::Value::String(id.to_string()));
        assert!(value.is_number());
    }

    #[test]
    fn truncates_long_messages() {
        let long = "x".repeat(5000);
        let truncated = truncate_telegram_message(&long);
        assert!(truncated.len() <= TELEGRAM_MAX_MESSAGE_CHARS);
    }
}
