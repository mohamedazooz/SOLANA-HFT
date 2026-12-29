//! Formatting, Arabic rejection explanations, and interactive dashboard views
//! for the Telegram reporter and dashboard bot.
//!
//! Moved verbatim from the bot's `telegram_format.rs` (sole additions:
//! `serde` derives on the wire-carried summary types so `NotifyEvent` can
//! cross the future sidecar's JSON-lines stdin).

use std::collections::BTreeMap;
use std::time::Duration;

use arb_executor::funnel::DiscoveryFunnelSnapshot;
use serde::{Deserialize, Serialize};

pub const TELEGRAM_MAX_MESSAGE_CHARS: usize = 4096;
const LAMPORTS_PER_SOL_F64: f64 = 1_000_000_000.0;
const WSOL_MINT_STR: &str = "So11111111111111111111111111111111111111112";
const USDC_MINT_STR: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
const USDT_MINT_STR: &str = "Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB";

#[derive(Debug, Clone)]
pub struct LiveLoopPrice {
    pub dex_a: String,
    pub dex_b: String,
    pub pool_a: String,
    pub pool_b: String,
    pub pair_label: String,
    pub price_unit: String,
    pub price_a: f64,
    pub price_b: f64,
    pub spread_bps: f64,
    pub slot: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpportunitySummary {
    pub route_kind: String,
    pub dex_a: String,
    pub dex_b: String,
    pub pool_a: String,
    pub pool_b: String,
    pub hops_summary: Option<String>,
    /// Per-hop exact input/output and fee components; absent means no exact route quote.
    pub hop_quote_summary: Option<String>,
    pub loan_mint: String,
    pub other_mint: Option<String>,
    pub loan_decimals: Option<u8>,
    pub other_decimals: Option<u8>,
    pub pool_a_price: Option<f64>,
    pub pool_b_price: Option<f64>,
    pub price_unit: Option<String>,
    pub spread_bps: Option<f64>,
    pub probe_amount_in: Option<u64>,
    pub probe_swap1_out: Option<u64>,
    pub probe_swap2_out: Option<u64>,
    pub borrow_amount: u64,
    pub flash_fee: Option<u64>,
    pub total_repayment_raw: Option<u64>,
    pub swap1_output: Option<u64>,
    pub swap1_fee: Option<u64>,
    pub swap2_output: Option<u64>,
    pub swap2_fee: Option<u64>,
    /// None means no exact quote/principal produced a calculated profit.
    pub gross_profit_raw: Option<i128>,
    pub net_profit_raw: Option<i128>,
    pub min_required_profit_raw: i128,
    pub network_fee_lamports: u64,
    pub priority_fee_lamports: u64,
    pub tip_lamports: u64,
    pub expected_p_land_bps: Option<u16>,
    pub measured_cu_limit: Option<u32>,
    pub units_consumed: Option<u64>,
    pub quote_slot: Option<u64>,
    pub signature: Option<String>,
    pub bundle_id: Option<String>,
    pub stage: String,
    pub decision: String,
    pub outcome: String,
    pub failure_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettlementSummary {
    pub signature: String,
    pub slot: u64,
    pub execution_succeeded: bool,
    pub realized_pnl_lamports: i64,
    pub expected_net_profit_lamports: Option<i64>,
    pub fee_lamports: u64,
    pub tip_lamports: u64,
    pub ata_rent_delta_lamports: i128,
    pub compute_units_consumed: Option<u64>,
    pub loan_token_delta_raw: i128,
}

#[derive(Debug, Clone, Default)]
pub struct DashboardSnapshot {
    pub app_mode: String,
    pub cluster: String,
    pub live_submit_enabled: bool,
    pub wallet: String,
    pub uptime_secs: u64,
    pub cycles: u64,
    pub feed_healthy: bool,
    pub ws_description: String,
    pub tracked_accounts: usize,
    pub loops_count: usize,
    pub pools_universe_count: usize,
    pub pending_count: usize,
    pub jito_enabled: bool,
    pub kill_switch_engaged: bool,
    pub kill_switch_reason: Option<String>,
    pub funnel: DiscoveryFunnelSnapshot,
    pub total_opportunities: u64,
    pub total_simulations_ok: u64,
    pub total_simulations_failed: u64,
    pub total_risk_rejections: u64,
    pub total_plans_rejected: u64,
    pub total_submissions: u64,
    pub total_bundles: u64,
    pub total_landed: u64,
    pub total_failed: u64,
    pub last_priority_fee_lamports: u64,
    pub last_net_profit_raw: i64,
    pub realized_trades_count: usize,
    pub realized_pnl_lamports_total: i128,
    pub min_net_profit_raw: i128,
    pub max_notional_lamports: u64,
    pub max_daily_loss_lamports: u64,
    pub max_hourly_loss_lamports: u64,
    pub max_trades_per_minute: u32,
    pub max_priority_fee_lamports: u64,
    pub max_tip_lamports: u64,
    pub live_prices: Vec<LiveLoopPrice>,
}

pub fn truncate_telegram_message(text: &str) -> String {
    if text.len() <= TELEGRAM_MAX_MESSAGE_CHARS {
        return text.to_string();
    }
    let mut end = TELEGRAM_MAX_MESSAGE_CHARS.saturating_sub(3);
    while !text.is_char_boundary(end) && end > 0 {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn short_key(key: &str) -> String {
    if key.len() <= 12 {
        return key.to_string();
    }
    format!("{}..{}", &key[..4], &key[key.len() - 4..])
}

pub fn mint_label(mint: &str) -> String {
    match mint {
        WSOL_MINT_STR => "WSOL".to_string(),
        USDC_MINT_STR => "USDC".to_string(),
        USDT_MINT_STR => "USDT".to_string(),
        _ => short_key(mint),
    }
}

fn format_raw_decimal(raw: i128, decimals: u8, minimum_fraction_digits: usize) -> Option<String> {
    let scale = 10u128.checked_pow(u32::from(decimals))?;
    let magnitude = raw.unsigned_abs();
    let whole = magnitude / scale;
    let fraction = magnitude % scale;
    let sign = if raw.is_negative() { "-" } else { "" };
    if decimals == 0 {
        return Some(format!("{sign}{whole}"));
    }

    let padded_fraction = format!("{fraction:0width$}", width = usize::from(decimals));
    let significant_fraction = padded_fraction.trim_end_matches('0');
    let precision = significant_fraction
        .len()
        .max(minimum_fraction_digits.min(usize::from(decimals)));
    let displayed_fraction = &padded_fraction[..precision];
    Some(format!("{sign}{whole}.{displayed_fraction}"))
}

pub fn format_token_amount_with_decimals(raw: i128, mint: &str, decimals: Option<u8>) -> String {
    let label = mint_label(mint);
    let resolved_decimals = decimals.or(match mint {
        WSOL_MINT_STR => Some(9),
        USDC_MINT_STR | USDT_MINT_STR => Some(6),
        _ => None,
    });
    match (mint, resolved_decimals) {
        (WSOL_MINT_STR, Some(9)) => format_raw_decimal(raw, 9, 6)
            .map(|value| format!("{value} SOL ({raw} raw)"))
            .unwrap_or_else(|| format!("{raw} SOL ({raw} raw)")),
        (_, Some(0)) => format!("{raw} {label}"),
        (_, Some(d)) => {
            let minimum_fraction_digits = if d >= 8 { 6 } else { 4 };
            format_raw_decimal(raw, d, minimum_fraction_digits)
                .map(|value| format!("{value} {label} ({raw} raw)"))
                .unwrap_or_else(|| format!("{raw} {label} ({raw} raw)"))
        }
        _ => format!("{raw} {label}"),
    }
}

pub fn format_price_value(price: f64) -> String {
    if !price.is_finite() || price <= 0.0 {
        return "0".to_string();
    }
    if price >= 1000.0 {
        format!("{price:.2}")
    } else if price >= 1.0 {
        format!("{price:.4}")
    } else if price >= 0.0001 {
        format!("{price:.6}")
    } else {
        format!("{price:.9}")
    }
}

pub fn format_lamports_sol(lamports: i128) -> String {
    let sol = (lamports as f64) / LAMPORTS_PER_SOL_F64;
    format!("{sol:.6} SOL ({lamports} lamports)")
}

fn format_cap_lamports_sol(lamports: u64) -> String {
    if lamports == u64::MAX {
        "Unlimited".to_string()
    } else {
        format_lamports_sol(i128::from(lamports))
    }
}

pub fn format_duration_hms(secs: u64) -> String {
    let d = Duration::from_secs(secs).as_secs();
    let h = d / 3600;
    let m = (d % 3600) / 60;
    let s = d % 60;
    if h > 0 {
        format!("{h}h {m}m {s}s")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

/// Translates technical pipeline rejections/stages into a clear Arabic explanation.
pub fn explain_rejection_ar(stage: &str, outcome: &str, reason: Option<&str>) -> String {
    let raw = reason.unwrap_or("").to_lowercase();
    let stage_lc = stage.to_lowercase();
    let outcome_lc = outcome.to_lowercase();

    if raw.is_empty()
        && (outcome_lc.contains("submitted") || outcome_lc.contains("bundlesubmitted"))
    {
        return "تم تمرير جميع بوابات المخاطر والمحاكاة وإرسال المعاملة إلى الشبكة.".to_string();
    }
    if outcome_lc.contains("simulatedonly") || raw.contains("shadow") || raw.contains("live_submit")
    {
        return "تمت المحاكاة بنجاح فقط دون إرسال فعلي لأن وضع الإرسال الحي غير مفعل أو البوت في وضع المحاكاة.".to_string();
    }
    if stage_lc.contains("marginalrejected") || raw.contains("marginal spread") {
        return "السبريد بين الحوضين بعد خصم رسوم المبادلة ورسوم الفلاش لون غير كافٍ (لا يوجد فارق سعري رابح عند الحجم الصفري).".to_string();
    }
    if raw.contains("no feasible loan amount") || raw.contains("no_feasible_size") {
        return "لم يتم إيجاد حجم اقتراض يحقق ربحاً إجمالياً موجباً ضمن عمق السيولة المتاح والحد الأقصى للاقتراض.".to_string();
    }
    if raw.contains("net profit below")
        || raw.contains("below_min_profit")
        || raw.contains("min_net_profit")
    {
        return "الربح الصافي المتوقع بعد خصم رسوم الشبكة والأولوية وJito Tip أقل من الحد الأدنى المطلوب للربح.".to_string();
    }
    if raw.contains("kill switch") || raw.contains("killswitch") {
        return "تم رفض التنفيذ لأن مفتاح الإيقاف الطارئ (Kill Switch) مفعل حالياً.".to_string();
    }
    if raw.contains("daily loss") || raw.contains("dailyloss") {
        return "تم بلوغ حد الخسارة اليومية الأقصى المسموح به.".to_string();
    }
    if raw.contains("rate limit") || raw.contains("trades_per_minute") || raw.contains("traderate")
    {
        return "تم تجاوز الحد الأقصى لعدد الصفقات المسموح بها في الدقيقة.".to_string();
    }
    if raw.contains("stale") || raw.contains("slot") || raw.contains("skew") || raw.contains("age")
    {
        return "تم رفض الفرصة لأن بيانات الحوض أو الأوراكل قديمة أو متأخرة في الـ Slots (حماية من التنفيذ على سعر قديم).".to_string();
    }
    if raw.contains("notional") || raw.contains("exposure") {
        return "حجم الاقتراض أو التعرض للحوض تجاوز الحد الأقصى المسموح به في إعدادات المخاطر."
            .to_string();
    }
    if raw.contains("slippage") || raw.contains("min_out") || raw.contains("exceeded slippage") {
        return "الانزلاق السعري المتوقع تجاوز الحد الأقصى المسموح به (MAX_SLIPPAGE_BPS).".to_string();
    }
    if raw.contains("simulation")
        || raw.contains("preflight")
        || raw.contains("custom program error")
        || raw.contains("insufficient")
    {
        return "فشلت محاكاة المعاملة على الشبكة قبل الإرسال (تغير السعر أثناء التحضير أو فشل شرط داخلي في العقد أو نقص رصيد الرسوم).".to_string();
    }
    if raw.contains("message too large")
        || raw.contains("too many")
        || raw.contains("4096")
        || raw.contains("loaded accounts")
    {
        return "حجم المعاملة أو عدد الحسابات تجاوز الحد الأقصى المسموح به في Solana Transaction v1.".to_string();
    }
    if raw.contains("bin") || raw.contains("tick") || raw.contains("liquidity") {
        return "السيولة المتاحة في النطاقات المحملة (BinArray/TickArray) غير كافية لإتمام المبادلة.".to_string();
    }
    if let Some(r) = reason {
        format!("تم رفض التنفيذ بسبب: {r}")
    } else {
        format!("لم تكتمل مرحلة التنفيذ (المرحلة: {stage} | القرار: {outcome}).")
    }
}

pub fn format_opportunity_alert(d: &OpportunitySummary) -> String {
    let is_submitted = d.outcome.contains("Submitted");
    let is_sim_only = d.outcome.contains("SimulatedOnly");
    let header = if is_submitted && d.failure_reason.is_none() {
        "🚀 <b>تم إرسال فرصة أربيتراج للتنفيذ</b>"
    } else if is_sim_only && d.failure_reason.is_none() {
        "🧪 <b>فرصة ناجحة في المحاكاة (لم تُرسل)</b>"
    } else {
        "🚫 <b>فرصة مرفوضة — لم تُنفذ</b>"
    };

    let mint_name = mint_label(&d.loan_mint);
    let borrow_str = if d.borrow_amount > 0 {
        format_token_amount_with_decimals(
            i128::from(d.borrow_amount),
            &d.loan_mint,
            d.loan_decimals,
        )
    } else {
        "غير محدد (لا يوجد حجم مربح)".to_string()
    };
    let gross_str = d.gross_profit_raw.map_or_else(
        || "غير محسوب (لم ينتج Exact Quote صالح)".to_string(),
        |value| format_token_amount_with_decimals(value, &d.loan_mint, d.loan_decimals),
    );
    let net_str = d.net_profit_raw.map_or_else(
        || "غير محسوب (لم ينتج Exact Quote صالح)".to_string(),
        |value| format_token_amount_with_decimals(value, &d.loan_mint, d.loan_decimals),
    );
    let min_req_str =
        format_token_amount_with_decimals(d.min_required_profit_raw, &d.loan_mint, d.loan_decimals);
    let total_fees_lamports = d
        .network_fee_lamports
        .saturating_add(d.priority_fee_lamports)
        .saturating_add(d.tip_lamports);

    let mut out = format!(
        "{header}\n\
        ━━━━━━━━━━━━━━━━━━━━\n\
        🔀 <b>المسار:</b> {} | <code>{}</code> ⇄ <code>{}</code>\n\
        🏊 <b>الأحواض:</b>\n\
        • Pool A: <a href=\"https://solscan.io/account/{pa}\"><code>{pa_short}</code></a> ({da})\n\
        • Pool B: <a href=\"https://solscan.io/account/{pb}\"><code>{pb_short}</code></a> ({db})\n",
        escape_html(&d.route_kind),
        escape_html(&d.dex_a),
        escape_html(&d.dex_b),
        pa = escape_html(&d.pool_a),
        pa_short = escape_html(&short_key(&d.pool_a)),
        da = escape_html(&d.dex_a),
        pb = escape_html(&d.pool_b),
        pb_short = escape_html(&short_key(&d.pool_b)),
        db = escape_html(&d.dex_b),
    );

    if let (Some(pa_px), Some(pb_px)) = (d.pool_a_price, d.pool_b_price) {
        let unit = d.price_unit.as_deref().unwrap_or("");
        let unit_suffix = if unit.is_empty() {
            String::new()
        } else {
            format!(" {unit}")
        };
        let spread_line = d
            .spread_bps
            .map(|s| format!("• السبريد الحي: <code>{s:+.2} bps</code>\n"))
            .unwrap_or_default();
        out.push_str(&format!(
            "💹 <b>الأسعار الحية والسبريد:</b>\n\
            • Pool A ({da}): <code>{pa_px}{u}</code>\n\
            • Pool B ({db}): <code>{pb_px}{u}</code>\n\
            {spread_line}",
            da = escape_html(&d.dex_a),
            db = escape_html(&d.dex_b),
            pa_px = escape_html(&format_price_value(pa_px)),
            pb_px = escape_html(&format_price_value(pb_px)),
            u = escape_html(&unit_suffix),
        ));
    }

    if let Some(hops) = &d.hops_summary {
        out.push_str(&format!(
            "🧭 <b>تفاصيل القفزات:</b> <code>{}</code>\n",
            escape_html(hops)
        ));
    }
    if let Some(quote_summary) = &d.hop_quote_summary {
        out.push_str(&format!(
            "🧾 <b>تدفق التوكن والرسوم لكل Hop:</b>\n<code>{}</code>\n",
            escape_html(quote_summary)
        ));
    }

    let flash_fee = d
        .flash_fee
        .map(|value| value.to_string())
        .unwrap_or_else(|| "غير متاح (لم ينتج Exact Quote)".to_string());
    let repayment = d
        .total_repayment_raw
        .map(|value| value.to_string())
        .unwrap_or_else(|| "غير متاح".to_string());
    out.push_str(&format!(
        "💰 <b>أصل الاقتراض:</b> <code>{}</code> (<code>{}</code>)\n\
        📦 <b>حجم الاقتراض:</b> <code>{}</code>\n\
        🏦 <b>رسوم الفلاش لون:</b> <code>{}</code> raw\n\
        🔒 <b>إجمالي السداد (Principal + Fee):</b> <code>{}</code> raw\n",
        escape_html(&mint_name),
        escape_html(&short_key(&d.loan_mint)),
        escape_html(&borrow_str),
        flash_fee,
        repayment,
    ));

    if d.swap1_output.is_some() || d.swap2_output.is_some() {
        let s1_str = d.swap1_output.map_or_else(
            || "غير متاح".to_string(),
            |value| match d.other_mint.as_deref() {
                Some(om) => {
                    format_token_amount_with_decimals(i128::from(value), om, d.other_decimals)
                }
                None => value.to_string(),
            },
        );
        let s2_str = d.swap2_output.map_or_else(
            || "غير متاح".to_string(),
            |value| {
                format_token_amount_with_decimals(i128::from(value), &d.loan_mint, d.loan_decimals)
            },
        );
        let s1_fee = d
            .swap1_fee
            .map_or_else(|| "غير متاح".to_string(), |v| v.to_string());
        let s2_fee = d
            .swap2_fee
            .map_or_else(|| "غير متاح".to_string(), |v| v.to_string());
        out.push_str(&format!(
            "🔁 <b>نتائج المبادلة:</b>\n\
            • Swap 1 Out: <code>{}</code> (Fee: <code>{}</code>)\n\
            • Swap 2 Out: <code>{}</code> (Fee: <code>{}</code>)\n",
            escape_html(&s1_str),
            s1_fee,
            escape_html(&s2_str),
            s2_fee,
        ));
    } else if let (Some(p_in), Some(p_s1), Some(p_s2)) =
        (d.probe_amount_in, d.probe_swap1_out, d.probe_swap2_out)
    {
        let in_str =
            format_token_amount_with_decimals(i128::from(p_in), &d.loan_mint, d.loan_decimals);
        let s1_str = match d.other_mint.as_deref() {
            Some(om) => format_token_amount_with_decimals(i128::from(p_s1), om, d.other_decimals),
            None => p_s1.to_string(),
        };
        let s2_str =
            format_token_amount_with_decimals(i128::from(p_s2), &d.loan_mint, d.loan_decimals);
        out.push_str(&format!(
            "🧪 <b>محاكاة قياس حي (Live Probe):</b>\n\
            • إدخال: <code>{in_str}</code>\n\
            • Swap 1 Out: <code>{s1_str}</code>\n\
            • Swap 2 Out: <code>{s2_str}</code>\n",
            in_str = escape_html(&in_str),
            s1_str = escape_html(&s1_str),
            s2_str = escape_html(&s2_str),
        ));
    }

    out.push_str(&format!(
        "📈 <b>الربح والتكاليف:</b>\n\
        • Gross Profit: <code>{}</code>\n\
        • Net Profit: <code>{}</code> (Min: <code>{}</code>)\n\
        • Fees: Base <code>{}</code> + Priority <code>{}</code> + Jito Tip <code>{}</code> = <code>{}</code> lamports\n",
        escape_html(&gross_str),
        escape_html(&net_str),
        escape_html(&min_req_str),
        d.network_fee_lamports,
        d.priority_fee_lamports,
        d.tip_lamports,
        total_fees_lamports,
    ));

    let mut meta_parts = Vec::new();
    if let Some(slot) = d.quote_slot {
        meta_parts.push(format!("Slot: <code>{slot}</code>"));
    }
    if let Some(p_land) = d.expected_p_land_bps {
        meta_parts.push(format!(
            "P(land): <code>{:.1}%</code>",
            f64::from(p_land) / 100.0
        ));
    }
    if let Some(cu_lim) = d.measured_cu_limit {
        let cu_used = d
            .units_consumed
            .map_or_else(|| "-".to_string(), |u| u.to_string());
        meta_parts.push(format!("CU: <code>{cu_used}/{cu_lim}</code>"));
    }
    if !meta_parts.is_empty() {
        out.push_str(&format!("⚙️ {}\n", meta_parts.join(" | ")));
    }

    if let Some(sig) = &d.signature {
        out.push_str(&format!(
            "🔗 <b>TX:</b> <a href=\"https://solscan.io/tx/{s}\"><code>{ss}</code></a>\n",
            s = escape_html(sig),
            ss = escape_html(&short_key(sig)),
        ));
    }
    if let Some(bid) = &d.bundle_id {
        out.push_str(&format!(
            "📦 <b>Jito Bundle:</b> <code>{}</code>\n",
            escape_html(&short_key(bid)),
        ));
    }

    if !is_submitted || d.failure_reason.is_some() {
        let explanation = explain_rejection_ar(&d.stage, &d.outcome, d.failure_reason.as_deref());
        out.push_str(&format!(
            "\n❗ <b>سبب عدم التنفيذ:</b>\n{}\n\
            <i>(Stage: {} | Outcome: {} | Detail: {})</i>\n",
            escape_html(&explanation),
            escape_html(&d.stage),
            escape_html(&d.outcome),
            escape_html(d.failure_reason.as_deref().unwrap_or(&d.decision)),
        ));
    } else {
        out.push_str(&format!(
            "📌 <b>الحالة:</b> <code>{}</code>\n",
            escape_html(&d.outcome),
        ));
    }

    truncate_telegram_message(&out)
}

pub fn format_settlement_alert(s: &SettlementSummary) -> String {
    let title = if s.execution_succeeded {
        "✅ <b>تسوية صفقة ناجحة على السلسلة (Finalized)</b>"
    } else {
        "❌ <b>فشل تنفيذ صفقة على السلسلة (Finalized)</b>"
    };
    let pnl_str = format_lamports_sol(i128::from(s.realized_pnl_lamports));
    let exp_str = s.expected_net_profit_lamports.map_or_else(
        || "غير متاح (تعذر تحويل عملة الربح)".to_string(),
        |value| format_lamports_sol(i128::from(value)),
    );
    let cu_str = s
        .compute_units_consumed
        .map_or_else(|| "-".to_string(), |v| v.to_string());
    let msg = format!(
        "{title}\n\
        ━━━━━━━━━━━━━━━━━━━━\n\
        🔗 <b>TX:</b> <a href=\"https://solscan.io/tx/{sig}\"><code>{sig_short}</code></a>\n\
        🧱 <b>Slot:</b> <code>{slot}</code> | <b>CU:</b> <code>{cu}</code>\n\
        💵 <b>الربح/الخسارة الفعلية:</b> <code>{pnl}</code>\n\
        🎯 <b>الربح المتوقع كان:</b> <code>{exp}</code>\n\
        🪙 <b>Loan Token Delta:</b> <code>{delta}</code> raw\n\
        ⛽ <b>Fees:</b> <code>{fee}</code> | <b>Jito Tip:</b> <code>{tip}</code> | <b>Rent Δ:</b> <code>{rent}</code> lamports\n",
        sig = escape_html(&s.signature),
        sig_short = escape_html(&short_key(&s.signature)),
        slot = s.slot,
        cu = cu_str,
        pnl = escape_html(&pnl_str),
        exp = escape_html(&exp_str),
        delta = s.loan_token_delta_raw,
        fee = s.fee_lamports,
        tip = s.tip_lamports,
        rent = s.ata_rent_delta_lamports,
    );
    truncate_telegram_message(&msg)
}

pub fn format_dashboard_overview(snap: &DashboardSnapshot) -> String {
    let mode_badge = if snap.live_submit_enabled {
        format!("🔴 LIVE ({})", escape_html(&snap.app_mode))
    } else {
        format!("🟡 {}", escape_html(&snap.app_mode))
    };
    let feed_badge = if snap.feed_healthy {
        "🟢 متصل"
    } else {
        "🔴 منقطع"
    };
    let ks_badge = if snap.kill_switch_engaged {
        format!(
            "🛑 مفعل ({})",
            escape_html(snap.kill_switch_reason.as_deref().unwrap_or("manual"))
        )
    } else {
        "🟢 جاهز (غير مفعل)".to_string()
    };
    let pnl_sol = format_lamports_sol(snap.realized_pnl_lamports_total);
    let mut prices_block = String::new();
    if !snap.live_prices.is_empty() {
        prices_block.push_str("\n💹 <b>الأسعار الحية للأحواض:</b>\n");
        for lp in snap.live_prices.iter().take(5) {
            prices_block.push_str(&format!(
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
    let msg = format!(
        "🎛 <b>SOLANA-HFT — لوحة التحكم المباشرة</b>\n\
        ━━━━━━━━━━━━━━━━━━━━\n\
        ⚡ <b>الوضع:</b> {mode_badge} | <b>الشبكة:</b> <code>{cluster}</code>\n\
        👛 <b>المحفظة:</b> <a href=\"https://solscan.io/account/{w}\"><code>{ws}</code></a>\n\
        ⏱ <b>وقت التشغيل:</b> <code>{up}</code> | <b>الدورات:</b> <code>{cyc}</code>\n\
        📡 <b>البث الحي (WS):</b> {feed_badge} (<code>{tracked}</code> حساب)\n\
        🔄 <b>المسارات:</b> <code>{loops}</code> ثنائي | <code>{pools}</code> حوض بالكون\n\
        🛡 <b>Kill Switch:</b> {ks_badge}\n\
        {prices_block}\
        \n\
        📊 <b>ملخص الأداء التراكمي:</b>\n\
        • فرص مكتشفة: <code>{opps}</code> | محاكاة ناجحة: <code>{sim_ok}</code> | فاشلة: <code>{sim_fail}</code>\n\
        • مرفوضة مخاطر/خطة: <code>{risk_rej}</code> / <code>{plan_rej}</code>\n\
        • معاملات مرسلة: <code>{sub}</code> (Jito: <code>{bnd}</code>) | قيد التأكيد: <code>{pend}</code>\n\
        • هبطت بنجاح: <code>{land}</code> | فشلت على السلسلة: <code>{fail}</code>\n\
        • صافي PnL المحقق: <code>{pnl}</code> (من <code>{trades}</code> صفقة)\n",
        cluster = escape_html(&snap.cluster),
        w = escape_html(&snap.wallet),
        ws = escape_html(&short_key(&snap.wallet)),
        up = escape_html(&format_duration_hms(snap.uptime_secs)),
        cyc = snap.cycles,
        tracked = snap.tracked_accounts,
        loops = snap.loops_count,
        pools = snap.pools_universe_count,
        opps = snap.total_opportunities,
        sim_ok = snap.total_simulations_ok,
        sim_fail = snap.total_simulations_failed,
        risk_rej = snap.total_risk_rejections,
        plan_rej = snap.total_plans_rejected,
        sub = snap.total_submissions,
        bnd = snap.total_bundles,
        pend = snap.pending_count,
        land = snap.total_landed,
        fail = snap.total_failed,
        pnl = escape_html(&pnl_sol),
        trades = snap.realized_trades_count,
    );
    truncate_telegram_message(&msg)
}

pub fn format_dashboard_prices(snap: &DashboardSnapshot) -> String {
    if snap.live_prices.is_empty() {
        return "💹 <b>الأسعار الحية للأحواض</b>\n\nجاري تجميع الأسعار الحية من البث المباشر (WebSocket)...".to_string();
    }
    let mut out =
        String::from("💹 <b>الأسعار الحية للأحواض (Live Market)</b>\n━━━━━━━━━━━━━━━━━━━━\n");
    for (idx, lp) in snap.live_prices.iter().enumerate() {
        out.push_str(&format!(
            "{n}. <b>{pair}</b> | <code>{da}</code> ⇄ <code>{db}</code>\n\
            • Pool A (<code>{pa}</code>): <code>{px_a} {unit}</code>\n\
            • Pool B (<code>{pb}</code>): <code>{px_b} {unit}</code>\n\
            • السبريد: <code>{spread:+.2} bps</code> | Slot: <code>{slot}</code>\n",
            n = idx + 1,
            pair = escape_html(&lp.pair_label),
            da = escape_html(&lp.dex_a),
            db = escape_html(&lp.dex_b),
            pa = escape_html(&short_key(&lp.pool_a)),
            pb = escape_html(&short_key(&lp.pool_b)),
            px_a = escape_html(&format_price_value(lp.price_a)),
            px_b = escape_html(&format_price_value(lp.price_b)),
            unit = escape_html(&lp.price_unit),
            spread = lp.spread_bps,
            slot = lp.slot,
        ));
    }
    truncate_telegram_message(&out)
}

pub fn format_dashboard_funnel(snap: &DashboardSnapshot) -> String {
    let f = &snap.funnel;
    let msg = format!(
        "📊 <b>قمع اكتشاف الفرص (آخر دورة + إجمالي)</b>\n\
        ━━━━━━━━━━━━━━━━━━━━\n\
        1️⃣ مسارات جاهزة (Loops Ready): <code>{}</code>\n\
        2️⃣ حالة صالحة (State Valid): <code>{}</code>\n\
        3️⃣ اجتازت السبريد (Marginal Pass): <code>{}</code>\n\
        ❌ مرفوضة سبريد (Marginal Reject): <code>{}</code>\n\
        4️⃣ تسعير دقيق (Exact Priced): <code>{}</code>\n\
        ⚠️ فشل التسعير (Quote Failed): <code>{}</code>\n\
        5️⃣ حساب الربح (Profit Calc): <code>{}</code>\n\
        6️⃣ فوق الحد الأدنى (Above Min): <code>{}</code>\n\
        7️⃣ موافقة المخاطر (Risk Pass): <code>{}</code>\n\
        🚫 رفض المخاطر (Risk Reject): <code>{}</code>\n\
        8️⃣ مؤهلة للتنفيذ (Exec Eligible): <code>{}</code>\n\
        ⏸ تنفيذ غير متاح (Exec Unavail): <code>{}</code>\n\
        \n\
        📈 <b>إجمالي منذ بدء التشغيل:</b>\n\
        • فرص: <code>{}</code> | محاكاة ✅ <code>{}</code> / ❌ <code>{}</code>\n\
        • إرسال: <code>{}</code> | هبوط ✅ <code>{}</code> / ❌ <code>{}</code>\n",
        f.loops_ready,
        f.state_valid,
        f.marginal_pass,
        f.marginal_reject,
        f.exact_priced,
        f.quote_failed,
        f.profit_calculated,
        f.above_min_profit,
        f.risk_pass,
        f.risk_reject,
        f.execution_eligible,
        f.execution_unavailable,
        snap.total_opportunities,
        snap.total_simulations_ok,
        snap.total_simulations_failed,
        snap.total_submissions,
        snap.total_landed,
        snap.total_failed,
    );
    truncate_telegram_message(&msg)
}

pub fn format_dashboard_health(snap: &DashboardSnapshot) -> String {
    let msg = format!(
        "⚙️ <b>الصحة والحدود التشغيلية</b>\n\
        ━━━━━━━━━━━━━━━━━━━━\n\
        📡 <b>مصدر WS:</b> <code>{}</code>\n\
        🔄 <b>حالة البث:</b> {} | <b>مراقب:</b> <code>{}</code> حساب\n\
        ⛽ <b>آخر Priority Fee:</b> <code>{}</code> lamports\n\
        💵 <b>آخر Net Profit (raw):</b> <code>{}</code>\n\
        📦 <b>Jito Bundles:</b> <code>{}</code>\n\
        \n\
        🛡 <b>حدود المخاطر المفعلة:</b>\n\
        • Min Net Profit: <code>{}</code> raw\n\
        • Max Borrow / Notional: <code>{}</code>\n\
        • Max Daily Loss: <code>{}</code>\n\
        • Max Hourly Loss: <code>{}</code>\n\
        • Max Trades / Min: <code>{}</code>\n\
        • Max Priority Fee: <code>{}</code> lamports\n\
        • Max Jito Tip: <code>{}</code> lamports\n",
        escape_html(&snap.ws_description),
        if snap.feed_healthy {
            "🟢 سليم"
        } else {
            "🔴 غير مستقر"
        },
        snap.tracked_accounts,
        snap.last_priority_fee_lamports,
        snap.last_net_profit_raw,
        if snap.jito_enabled {
            "مفعل"
        } else {
            "معطل"
        },
        snap.min_net_profit_raw,
        escape_html(&format_cap_lamports_sol(snap.max_notional_lamports)),
        escape_html(&format_cap_lamports_sol(snap.max_daily_loss_lamports)),
        escape_html(&format_cap_lamports_sol(snap.max_hourly_loss_lamports)),
        snap.max_trades_per_minute,
        snap.max_priority_fee_lamports,
        snap.max_tip_lamports,
    );
    truncate_telegram_message(&msg)
}

pub fn format_recent_opps_view(recent: &[OpportunitySummary]) -> String {
    if recent.is_empty() {
        return "💎 <b>آخر الفرص</b>\n\nلا توجد فرص مسجلة بعد في الذاكرة.".to_string();
    }
    let mut out = String::from("💎 <b>آخر الفرص المسجلة</b>\n━━━━━━━━━━━━━━━━━━━━\n");
    for (idx, d) in recent.iter().rev().take(6).enumerate() {
        let icon = if d.outcome.contains("Submitted") && d.failure_reason.is_none() {
            "🚀"
        } else if d.failure_reason.is_none() {
            "🧪"
        } else {
            "🚫"
        };
        let reason_line = if let Some(reason) = &d.failure_reason {
            explain_rejection_ar(&d.stage, &d.outcome, Some(reason))
        } else {
            d.outcome.clone()
        };
        let price_line = match (d.pool_a_price, d.pool_b_price) {
            (Some(pa_px), Some(pb_px)) => {
                let unit = d.price_unit.as_deref().unwrap_or("");
                let sp = d
                    .spread_bps
                    .map(|s| format!(" | <code>{s:+.2} bps</code>"))
                    .unwrap_or_default();
                format!(
                    "\n• أسعار: <code>{}</code> / <code>{}</code> {}{}",
                    escape_html(&format_price_value(pa_px)),
                    escape_html(&format_price_value(pb_px)),
                    escape_html(unit),
                    sp,
                )
            }
            _ => String::new(),
        };
        let borrow_str = if d.borrow_amount > 0 {
            format_token_amount_with_decimals(
                i128::from(d.borrow_amount),
                &d.loan_mint,
                d.loan_decimals,
            )
        } else {
            "غير محدد".to_string()
        };
        let net_str = d.net_profit_raw.map_or_else(
            || "غير محسوب".to_string(),
            |value| format_token_amount_with_decimals(value, &d.loan_mint, d.loan_decimals),
        );
        out.push_str(&format!(
            "{n}. {icon} <b>{da} ⇄ {db}</b>\n\
            • أحواض: <code>{pa}</code> / <code>{pb}</code>{price_line}\n\
            • اقتراض: <code>{borrow}</code> | صافي: <code>{net}</code>\n\
            • النتيجة: {res}\n",
            n = idx + 1,
            da = escape_html(&d.dex_a),
            db = escape_html(&d.dex_b),
            pa = escape_html(&short_key(&d.pool_a)),
            pb = escape_html(&short_key(&d.pool_b)),
            borrow = escape_html(&borrow_str),
            net = escape_html(&net_str),
            res = escape_html(&reason_line),
        ));
    }
    truncate_telegram_message(&out)
}

pub fn format_rejections_view(
    reasons: &BTreeMap<String, u64>,
    recent_rejected: &[OpportunitySummary],
) -> String {
    if reasons.is_empty() && recent_rejected.is_empty() {
        return "🚫 <b>أسباب الرفض</b>\n\nلا توجد عمليات رفض مسجلة بعد.".to_string();
    }
    let mut out = String::from("🚫 <b>تقرير أسباب عدم التنفيذ</b>\n━━━━━━━━━━━━━━━━━━━━\n");
    if !reasons.is_empty() {
        out.push_str("<b>أكثر الأسباب تكراراً:</b>\n");
        let mut sorted: Vec<(&String, &u64)> = reasons.iter().collect();
        sorted.sort_by(|a, b| b.1.cmp(a.1));
        for (reason, count) in sorted.into_iter().take(6) {
            let expl = explain_rejection_ar("", "", Some(reason));
            out.push_str(&format!(
                "• <code>{}</code>× — {}\n  <i>({})</i>\n",
                count,
                escape_html(&expl),
                escape_html(reason),
            ));
        }
    }
    if !recent_rejected.is_empty() {
        out.push_str("\n<b>آخر الفرص المرفوضة:</b>\n");
        for (idx, d) in recent_rejected.iter().rev().take(4).enumerate() {
            let expl = explain_rejection_ar(&d.stage, &d.outcome, d.failure_reason.as_deref());
            out.push_str(&format!(
                "{n}. <code>{pa}</code>/<code>{pb}</code> | اقتراض <code>{b}</code>\n   ↳ {e}\n",
                n = idx + 1,
                pa = escape_html(&short_key(&d.pool_a)),
                pb = escape_html(&short_key(&d.pool_b)),
                b = d.borrow_amount,
                e = escape_html(&expl),
            ));
        }
    }
    truncate_telegram_message(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_unlimited_risk_caps_as_text_not_a_huge_lamport_value() {
        assert_eq!(format_cap_lamports_sol(u64::MAX), "Unlimited");
        assert_eq!(format_cap_lamports_sol(10_000), format_lamports_sol(10_000));
    }

    #[test]
    fn formats_sub_micro_sol_and_small_token_amounts_without_rounding_to_zero() {
        assert_eq!(
            format_token_amount_with_decimals(128, WSOL_MINT_STR, Some(9)),
            "0.000000128 SOL (128 raw)"
        );
        assert_eq!(
            format_token_amount_with_decimals(1, WSOL_MINT_STR, Some(9)),
            "0.000000001 SOL (1 raw)"
        );
        assert_eq!(
            format_token_amount_with_decimals(1, USDC_MINT_STR, Some(6)),
            "0.000001 USDC (1 raw)"
        );
        assert_eq!(
            format_token_amount_with_decimals(250_000_000, WSOL_MINT_STR, Some(9)),
            "0.250000 SOL (250000000 raw)"
        );
    }

    #[test]
    fn formats_rejected_opportunity_with_arabic_explanation() {
        let summary = OpportunitySummary {
            route_kind: "2-Leg".into(),
            dex_a: "Meteora DLMM".into(),
            dex_b: "Raydium CLMM".into(),
            pool_a: "PoolA11111111111111111111111111111111111111".into(),
            pool_b: "PoolB22222222222222222222222222222222222222".into(),
            hops_summary: None,
            hop_quote_summary: None,
            loan_mint: WSOL_MINT_STR.into(),
            other_mint: Some(USDC_MINT_STR.into()),
            loan_decimals: Some(9),
            other_decimals: Some(6),
            pool_a_price: Some(142.5),
            pool_b_price: Some(142.3),
            price_unit: Some("USDC/WSOL".into()),
            spread_bps: Some(-14.05),
            probe_amount_in: None,
            probe_swap1_out: None,
            probe_swap2_out: None,
            borrow_amount: 250_000_000,
            flash_fee: Some(250),
            total_repayment_raw: Some(250_000_250),
            swap1_output: Some(100_000),
            swap1_fee: Some(100),
            swap2_output: Some(250_005_000),
            swap2_fee: Some(200),
            gross_profit_raw: Some(4_750),
            net_profit_raw: Some(-5_250),
            min_required_profit_raw: 10_000,
            network_fee_lamports: 5_000,
            priority_fee_lamports: 5_000,
            tip_lamports: 0,
            expected_p_land_bps: Some(7500),
            measured_cu_limit: Some(250_000),
            units_consumed: Some(180_000),
            quote_slot: Some(300_000_123),
            signature: None,
            bundle_id: None,
            stage: "ProfitCalculated".into(),
            decision: "below_min_profit".into(),
            outcome: "Rejected".into(),
            failure_reason: Some("net profit below threshold".into()),
        };
        let msg = format_opportunity_alert(&summary);
        assert!(msg.contains("Meteora DLMM"));
        assert!(msg.contains("Raydium CLMM"));
        assert!(msg.contains("0.250000 SOL"));
        assert!(msg.contains("سبب عدم التنفيذ"));
        assert!(msg.contains("الربح الصافي"));
        assert!(msg.contains("142.5000"));
        assert!(msg.contains("-14.05 bps"));
    }

    #[test]
    fn zero_borrow_rejection_displays_live_prices_instead_of_zeros() {
        let summary = OpportunitySummary {
            route_kind: "2-Leg".into(),
            dex_a: "Meteora DLMM".into(),
            dex_b: "Raydium CPMM".into(),
            pool_a: "PoolA11111111111111111111111111111111111111".into(),
            pool_b: "PoolB22222222222222222222222222222222222222".into(),
            hops_summary: None,
            hop_quote_summary: None,
            loan_mint: WSOL_MINT_STR.into(),
            other_mint: Some(USDC_MINT_STR.into()),
            loan_decimals: Some(9),
            other_decimals: Some(6),
            pool_a_price: Some(150.125),
            pool_b_price: Some(150.25),
            price_unit: Some("USDC/WSOL".into()),
            spread_bps: Some(-8.32),
            probe_amount_in: Some(1_000_000_000),
            probe_swap1_out: Some(150_125_000),
            probe_swap2_out: Some(999_168_000),
            borrow_amount: 0,
            flash_fee: None,
            total_repayment_raw: None,
            swap1_output: None,
            swap1_fee: None,
            swap2_output: None,
            swap2_fee: None,
            gross_profit_raw: None,
            net_profit_raw: None,
            min_required_profit_raw: 10_000,
            network_fee_lamports: 5_000,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            expected_p_land_bps: None,
            measured_cu_limit: None,
            units_consumed: None,
            quote_slot: Some(300_000_123),
            signature: None,
            bundle_id: None,
            stage: "MarginalRejected".into(),
            decision: "marginal_reject".into(),
            outcome: "MarginalRejected".into(),
            failure_reason: Some("marginal spread filter rejected".into()),
        };
        let msg = format_opportunity_alert(&summary);
        assert!(msg.contains("150.1250"));
        assert!(msg.contains("150.2500"));
        assert!(msg.contains("محاكاة قياس حي"));
        assert!(msg.contains("غير محدد (لا يوجد حجم مربح)"));
        assert!(!msg.contains("0.000000 SOL (0 raw)"));
    }

    #[test]
    fn settlement_alert_does_not_turn_missing_expected_profit_into_zero() {
        let missing = SettlementSummary {
            signature: "sig".into(),
            slot: 42,
            execution_succeeded: true,
            realized_pnl_lamports: 1_000,
            expected_net_profit_lamports: None,
            fee_lamports: 5_000,
            tip_lamports: 0,
            ata_rent_delta_lamports: 0,
            compute_units_consumed: None,
            loan_token_delta_raw: 1,
        };
        let message = format_settlement_alert(&missing);
        assert!(message.contains("غير متاح"));
        assert!(!message.contains("الربح المتوقع كان:</b> <code>0.000000 SOL"));

        let known_zero = SettlementSummary {
            expected_net_profit_lamports: Some(0),
            ..missing
        };
        let message = format_settlement_alert(&known_zero);
        assert!(message.contains("الربح المتوقع كان:</b> <code>0.000000 SOL"));
    }

    #[test]
    fn escapes_html_and_truncates_safely() {
        let escaped = escape_html("<script>&\"test\"</script>");
        assert_eq!(
            escaped,
            "&lt;script&gt;&amp;&quot;test&quot;&lt;/script&gt;"
        );
        let long = "أ".repeat(3000);
        let truncated = truncate_telegram_message(&long);
        assert!(truncated.len() <= TELEGRAM_MAX_MESSAGE_CHARS);
        assert!(truncated.ends_with("..."));
    }
}
