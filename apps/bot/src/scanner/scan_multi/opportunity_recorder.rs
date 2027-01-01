//! Phase 18 bounded, non-blocking, append-oriented Opportunity Event Recorder
//! and deterministic forensic replay helper.
//!
//! Design invariants:
//! - Hot path NEVER blocks on disk I/O (`sync_channel::try_send`).
//! - Bounded memory & explicit backpressure (`dropped_events` is never silent).
//! - Monotonic sequence numbers, UTC unix_ns timestamps, schema versioning.
//! - Stable `route_id` vs per-observation `opportunity_id`.
//! - Never stores private keys, secrets, RPC URLs, or raw account payloads.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use solana_pubkey::Pubkey;
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) const OPPORTUNITY_EVENT_SCHEMA_VERSION: &str = "opportunity_event.v1";
pub(super) const DEFAULT_RECORDER_QUEUE_CAP: usize = 16_384;
pub(super) const HARD_CAP_RECORDER_QUEUE_CAP: usize = 65_536;
const FLUSH_BATCH_SIZE: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum OpportunityEventKind {
    MarketUpdateObserved,
    PoolStateUpdated,
    RouteDiscovered,
    RouteRejected,
    CandidateCreated,
    CandidateDeduplicated,
    CandidateRanked,
    CandidateFiltered,
    CandidateEnqueued,
    CandidateDeferred,
    CandidateDispatched,
    SnapshotCaptured,
    SnapshotRejected,
    SnapshotCertified,
    ExactQuoteStarted,
    ExactQuoteCompleted,
    ExactQuoteRejected,
    LoanSizeOptimized,
    FeeLookupStarted,
    FeeLookupCompleted,
    FeeLookupFailed,
    GrossProfitCalculated,
    NetProfitCalculated,
    OpportunityQualified,
    OpportunityExpired,
    OpportunityInvalidated,
    OpportunitySuperseded,
    RecordingDropped,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct FeeBreakdownRecord {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) kamino_fee_raw: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) base_fee_lamports: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) priority_fee_lamports: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) jito_tip_lamports: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) total_costs_lamports: Option<u64>,
    pub(super) costs_complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) incomplete_reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct OpportunityEvent {
    pub(super) schema_version: String,
    pub(super) seq: u64,
    pub(super) unix_ns: u64,
    pub(super) kind: OpportunityEventKind,
    pub(super) route_id: String,
    pub(super) opportunity_id: String,
    pub(super) hop_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) dex_sequence: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) pool_sequence: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) token_path: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) snapshot_slot: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) route_revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) candidate_input_raw: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) optimized_loan_raw: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) exact_output_raw: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) gross_profit_raw: Option<i128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) net_profit_raw: Option<i128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) price_impact_bps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) fee_breakdown: Option<FeeBreakdownRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) stage_latency_us: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) rejection_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) stale_classification: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) source: Option<String>,
}

/// Deterministic 64-bit FNV-1a hash helper (stable across processes & platforms).
fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    const FNV_PRIME: u64 = 0x1000_0000_01b3;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn fnv1a_init() -> u64 {
    0xcbf2_9ce4_8422_2325
}

/// Stable identifier for a route topology independent of market updates.
pub(super) fn compute_route_id(
    dex_sequence: &[String],
    pool_sequence: &[Pubkey],
    flash_reserve: &Pubkey,
    hop_count: usize,
) -> String {
    let mut h = fnv1a_init();
    h = fnv1a_update(h, &(hop_count as u64).to_le_bytes());
    h = fnv1a_update(h, flash_reserve.as_ref());
    for d in dex_sequence {
        h = fnv1a_update(h, d.as_bytes());
        h = fnv1a_update(h, b"|");
    }
    for p in pool_sequence {
        h = fnv1a_update(h, p.as_ref());
    }
    format!("r_{h:016x}")
}

/// Per-observation opportunity identifier correlating all events for one
/// `(route_id, route_revision)` attempt. Phase 21 P1-7: `snapshot_slot` is
/// deliberately EXCLUDED from the identity (it is still emitted as its own
/// event field): enqueue/dispatch events legitimately occur before a
/// snapshot exists, so including the slot made the dispatched and
/// exact-quote events of the same attempt unjoinable (Phase 20 measured
/// 0/44 joins). The parameter is retained for call-site compatibility.
pub(super) fn compute_opportunity_id(
    route_id: &str,
    route_revision: Option<u64>,
    _snapshot_slot: Option<u64>,
) -> String {
    let rev = route_revision.unwrap_or(0);
    format!("{route_id}_rev{rev}")
}

pub(super) fn now_unix_ns_u64() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    )
    .unwrap_or(u64::MAX)
}

#[derive(Default)]
pub(super) struct RecorderMetrics {
    pub(super) seq: AtomicU64,
    pub(super) enqueued: AtomicU64,
    pub(super) written: AtomicU64,
    pub(super) dropped_full: AtomicU64,
    pub(super) dropped_disconnected: AtomicU64,
    pub(super) write_errors: AtomicU64,
}

impl RecorderMetrics {
    pub(super) fn summary(&self, queue_cap: usize, path: Option<&Path>) -> Value {
        let enqueued = self.enqueued.load(Ordering::Relaxed);
        let written = self.written.load(Ordering::Relaxed);
        let dropped_full = self.dropped_full.load(Ordering::Relaxed);
        let dropped_disconnected = self.dropped_disconnected.load(Ordering::Relaxed);
        let write_errors = self.write_errors.load(Ordering::Relaxed);
        serde_json::json!({
            "schema_version": OPPORTUNITY_EVENT_SCHEMA_VERSION,
            "enabled": path.is_some(),
            "output_path": path.map(|p| p.display().to_string()),
            "queue_capacity": queue_cap,
            "enqueued": enqueued,
            "written": written,
            "dropped_full": dropped_full,
            "dropped_disconnected": dropped_disconnected,
            "dropped_total": dropped_full.saturating_add(dropped_disconnected),
            "write_errors": write_errors,
            "degraded": dropped_full > 0 || dropped_disconnected > 0 || write_errors > 0,
        })
    }
}

/// Thread-safe handle to the bounded async JSONL recorder.
pub(super) struct OpportunityRecorder {
    sender: Option<SyncSender<OpportunityEvent>>,
    writer_handle: Mutex<Option<JoinHandle<()>>>,
    metrics: Arc<RecorderMetrics>,
    queue_cap: usize,
    path: Option<PathBuf>,
}

impl OpportunityRecorder {
    /// Disabled (no-op) recorder with zero allocations or threads.
    pub(super) fn disabled() -> Self {
        Self {
            sender: None,
            writer_handle: Mutex::new(None),
            metrics: Arc::new(RecorderMetrics::default()),
            queue_cap: 0,
            path: None,
        }
    }

    /// Create a live bounded recorder writing JSONL to `path`.
    pub(super) fn new_file(path: PathBuf, queue_cap: usize) -> Result<Self, std::io::Error> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let cap = queue_cap.clamp(16, HARD_CAP_RECORDER_QUEUE_CAP);
        let (tx, rx) = mpsc::sync_channel::<OpportunityEvent>(cap);
        let metrics = Arc::new(RecorderMetrics::default());
        let writer_metrics = Arc::clone(&metrics);
        let handle = thread::Builder::new()
            .name("opportunity-recorder".to_string())
            .spawn(move || {
                let mut writer = BufWriter::with_capacity(64 * 1024, file);
                let mut since_flush = 0usize;
                for event in rx {
                    match serde_json::to_string(&event) {
                        Ok(line) => {
                            if writeln!(writer, "{line}").is_ok() {
                                writer_metrics.written.fetch_add(1, Ordering::Relaxed);
                                since_flush += 1;
                                if since_flush >= FLUSH_BATCH_SIZE {
                                    let _ = writer.flush();
                                    since_flush = 0;
                                }
                            } else {
                                writer_metrics.write_errors.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(_) => {
                            writer_metrics.write_errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                let _ = writer.flush();
            })?;
        Ok(Self {
            sender: Some(tx),
            writer_handle: Mutex::new(Some(handle)),
            metrics,
            queue_cap: cap,
            path: Some(path),
        })
    }

    /// Initialize from `SCAN_OPPORTUNITY_LOG_PATH` (disabled if unset/empty).
    pub(super) fn from_env() -> Self {
        let Some(raw_path) = std::env::var("SCAN_OPPORTUNITY_LOG_PATH")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
        else {
            return Self::disabled();
        };
        let cap = std::env::var("SCAN_OPPORTUNITY_QUEUE_CAP")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_RECORDER_QUEUE_CAP);
        match Self::new_file(PathBuf::from(&raw_path), cap) {
            Ok(rec) => rec,
            Err(err) => {
                eprintln!("opportunity_recorder disabled (open failed for {raw_path}): {err}");
                Self::disabled()
            }
        }
    }

    pub(super) fn is_enabled(&self) -> bool {
        self.sender.is_some()
    }

    /// Non-blocking hot-path record. Drops are explicitly counted and never
    /// silently ignored or allowed to stall market ingestion.
    pub(super) fn record(&self, mut event: OpportunityEvent) {
        let Some(sender) = &self.sender else {
            return;
        };
        event.schema_version = OPPORTUNITY_EVENT_SCHEMA_VERSION.to_string();
        event.seq = self.metrics.seq.fetch_add(1, Ordering::Relaxed);
        if event.unix_ns == 0 {
            event.unix_ns = now_unix_ns_u64();
        }
        match sender.try_send(event) {
            Ok(()) => {
                self.metrics.enqueued.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_)) => {
                self.metrics.dropped_full.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {
                self.metrics
                    .dropped_disconnected
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub(super) fn summary(&self) -> Value {
        self.metrics.summary(self.queue_cap, self.path.as_deref())
    }

    /// Gracefully stop the sender and join the writer thread so all buffered
    /// events are flushed to disk, returning recorder telemetry.
    pub(super) fn flush_and_shutdown(mut self) -> Value {
        drop(self.sender.take());
        if let Ok(mut guard) = self.writer_handle.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
        self.summary()
    }

    pub(super) fn output_path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

/// Deterministic lifecycle reconstruction and forensic analysis over recorded
/// JSONL events.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct ReplayReport {
    pub(super) total_events: usize,
    pub(super) total_opportunities: usize,
    pub(super) by_hop_count: BTreeMap<usize, usize>,
    pub(super) exact_quote_completed_by_hop: BTreeMap<usize, usize>,
    pub(super) qualified_count: usize,
    pub(super) gross_positive_count: usize,
    pub(super) net_positive_count: usize,
    pub(super) fee_complete_count: usize,
    pub(super) fee_incomplete_count: usize,
    pub(super) events_by_kind: BTreeMap<String, usize>,
    pub(super) rejection_counts: BTreeMap<String, usize>,
    pub(super) classifications: BTreeMap<String, usize>,
    pub(super) missed_opportunity_reasons: BTreeMap<String, usize>,
    pub(super) stage_latency_p50_us: Option<u64>,
    pub(super) stage_latency_p95_us: Option<u64>,
    pub(super) stage_latency_p99_us: Option<u64>,
    pub(super) stage_latency_max_us: Option<u64>,
}

fn percentile(sorted: &[u64], pct: usize) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = (sorted.len() - 1).saturating_mul(pct) / 100;
    sorted.get(idx).copied()
}

pub(super) fn replay_events(events: &[OpportunityEvent]) -> ReplayReport {
    let mut grouped: HashMap<&str, Vec<&OpportunityEvent>> = HashMap::new();
    let mut latencies: Vec<u64> = Vec::new();
    let mut rejection_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut events_by_kind: BTreeMap<String, usize> = BTreeMap::new();

    for ev in events {
        grouped
            .entry(ev.opportunity_id.as_str())
            .or_default()
            .push(ev);
        let kind_key = serde_json::to_value(ev.kind)
            .ok()
            .and_then(|v| v.as_str().map(ToOwned::to_owned))
            .unwrap_or_else(|| "unknown".to_string());
        *events_by_kind.entry(kind_key).or_default() += 1;
        if let Some(lat) = ev.stage_latency_us {
            latencies.push(lat);
        }
        if let Some(reason) = &ev.rejection_reason {
            *rejection_counts.entry(reason.clone()).or_default() += 1;
        }
    }
    latencies.sort_unstable();

    let mut report = ReplayReport {
        total_events: events.len(),
        total_opportunities: grouped.len(),
        events_by_kind,
        rejection_counts,
        stage_latency_p50_us: percentile(&latencies, 50),
        stage_latency_p95_us: percentile(&latencies, 95),
        stage_latency_p99_us: percentile(&latencies, 99),
        stage_latency_max_us: latencies.last().copied(),
        ..ReplayReport::default()
    };

    for mut group in grouped.into_values() {
        group.sort_by_key(|e| (e.seq, e.unix_ns));
        let hop_count = group.first().map_or(0, |e| e.hop_count);
        *report.by_hop_count.entry(hop_count).or_default() += 1;

        let mut eq_completed = false;
        let mut qualified = false;
        let mut gross_pos = false;
        let mut net_pos = false;
        let mut fee_complete = false;
        let mut saw_filter_reject = false;
        let mut saw_expired = false;

        for ev in &group {
            match ev.kind {
                OpportunityEventKind::ExactQuoteCompleted => eq_completed = true,
                OpportunityEventKind::OpportunityQualified => qualified = true,
                OpportunityEventKind::CandidateFiltered | OpportunityEventKind::RouteRejected => {
                    saw_filter_reject = true;
                }
                OpportunityEventKind::OpportunityExpired
                | OpportunityEventKind::OpportunitySuperseded => saw_expired = true,
                _ => {}
            }
            if let Some(g) = ev.gross_profit_raw {
                if g > 0 {
                    gross_pos = true;
                }
            }
            if let Some(n) = ev.net_profit_raw {
                if n > 0 {
                    net_pos = true;
                }
            }
            if ev.fee_breakdown.as_ref().is_some_and(|f| f.costs_complete) {
                fee_complete = true;
            }
        }
        if eq_completed {
            *report
                .exact_quote_completed_by_hop
                .entry(hop_count)
                .or_default() += 1;
            if fee_complete {
                report.fee_complete_count += 1;
            } else {
                report.fee_incomplete_count += 1;
            }
        }
        if gross_pos {
            report.gross_positive_count += 1;
        }
        if net_pos {
            report.net_positive_count += 1;
        }
        let class = if qualified && net_pos && fee_complete {
            report.qualified_count += 1;
            "qualified"
        } else if saw_expired && !eq_completed {
            "disappeared_before_quote"
        } else if saw_filter_reject && !eq_completed {
            "rejected_by_filter"
        } else if eq_completed && !fee_complete {
            "incomplete_market_data"
        } else if eq_completed && !gross_pos {
            "evaluated_unprofitable"
        } else {
            "unverifiable"
        };
        *report.classifications.entry(class.to_string()).or_default() += 1;
        if class != "qualified" {
            let reason = group
                .iter()
                .rev()
                .find_map(|e| e.rejection_reason.as_deref())
                .unwrap_or(class);
            *report
                .missed_opportunity_reasons
                .entry(reason.to_string())
                .or_default() += 1;
        }
    }
    report
}

/// Read JSONL events back from disk for deterministic replay.
pub(super) fn read_events_jsonl(path: &Path) -> Result<Vec<OpportunityEvent>, std::io::Error> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut events = Vec::new();
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<OpportunityEvent>(&line) {
            events.push(ev);
        }
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event(
        opp_id: &str,
        kind: OpportunityEventKind,
        hop_count: usize,
        gross: Option<i128>,
        reason: Option<&str>,
    ) -> OpportunityEvent {
        OpportunityEvent {
            schema_version: OPPORTUNITY_EVENT_SCHEMA_VERSION.to_string(),
            seq: 0,
            unix_ns: 1_700_000_000_000,
            kind,
            route_id: "r_test".to_string(),
            opportunity_id: opp_id.to_string(),
            hop_count,
            dex_sequence: vec!["raydium_clmm".to_string(), "meteora_dlmm".to_string()],
            pool_sequence: vec![],
            token_path: vec!["WSOL".to_string(), "USDC".to_string(), "WSOL".to_string()],
            snapshot_slot: Some(12345),
            route_revision: Some(1),
            candidate_input_raw: Some(1_000_000),
            optimized_loan_raw: None,
            exact_output_raw: None,
            gross_profit_raw: gross,
            net_profit_raw: None,
            price_impact_bps: None,
            fee_breakdown: None,
            stage_latency_us: Some(250),
            rejection_reason: reason.map(ToOwned::to_owned),
            stale_classification: None,
            source: Some("unit_test".to_string()),
        }
    }

    #[test]
    fn phase18_route_id_is_deterministic_and_sensitive_to_order() {
        let p1 = Pubkey::new_unique();
        let p2 = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let dex_a = vec!["meteora_dlmm".to_string(), "raydium_clmm".to_string()];
        let id1 = compute_route_id(&dex_a, &[p1, p2], &reserve, 2);
        let id2 = compute_route_id(&dex_a, &[p1, p2], &reserve, 2);
        let id_swapped = compute_route_id(&dex_a, &[p2, p1], &reserve, 2);
        assert_eq!(id1, id2);
        assert_ne!(id1, id_swapped);
    }

    #[test]
    fn phase18_recorder_flush_roundtrip_and_replay_determinism() {
        let dir = std::env::temp_dir().join(format!(
            "solana_hft_phase18_rec_{}_{}",
            std::process::id(),
            now_unix_ns_u64()
        ));
        let path = dir.join("events.jsonl");
        let rec = OpportunityRecorder::new_file(path.clone(), 64).expect("create recorder");
        rec.record(sample_event(
            "opp_1",
            OpportunityEventKind::CandidateEnqueued,
            2,
            None,
            None,
        ));
        rec.record(sample_event(
            "opp_1",
            OpportunityEventKind::ExactQuoteCompleted,
            2,
            Some(-119),
            Some("negative_gross"),
        ));
        rec.record(sample_event(
            "opp_2",
            OpportunityEventKind::OpportunityExpired,
            3,
            None,
            Some("stale_discarded"),
        ));
        let summary = rec.flush_and_shutdown();
        assert_eq!(summary["written"], 3);
        assert_eq!(summary["dropped_total"], 0);
        assert_eq!(summary["degraded"], false);

        let events = read_events_jsonl(&path).expect("read jsonl");
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].seq, 0);
        assert_eq!(events[1].seq, 1);
        assert_eq!(events[2].seq, 2);
        let replay = replay_events(&events);
        assert_eq!(replay.total_events, 3);
        assert_eq!(replay.total_opportunities, 2);
        assert_eq!(replay.by_hop_count.get(&2), Some(&1));
        assert_eq!(replay.by_hop_count.get(&3), Some(&1));
        assert_eq!(replay.exact_quote_completed_by_hop.get(&2), Some(&1));
        assert_eq!(
            replay.classifications.get("disappeared_before_quote"),
            Some(&1)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn phase18_replay_never_counts_incomplete_as_qualified() {
        let mut ev = sample_event(
            "opp_inc",
            OpportunityEventKind::ExactQuoteCompleted,
            2,
            Some(50_000),
            None,
        );
        ev.fee_breakdown = Some(FeeBreakdownRecord {
            costs_complete: false,
            incomplete_reasons: vec!["priority_fee_cache_miss".to_string()],
            ..FeeBreakdownRecord::default()
        });
        let report = replay_events(&[ev]);
        assert_eq!(report.gross_positive_count, 1);
        assert_eq!(report.net_positive_count, 0);
        assert_eq!(report.qualified_count, 0);
        assert_eq!(
            report.classifications.get("incomplete_market_data"),
            Some(&1)
        );
    }

    #[test]
    fn phase21_opportunity_id_is_stable_across_snapshot_slots() {
        // Phase 21 P1-7 regression: enqueue/dispatch events carry no
        // snapshot slot while the exact-quote event carries the capture
        // slot; all three must join on one opportunity_id.
        let route_id = "r_0123456789abcdef";
        let enqueued = compute_opportunity_id(route_id, Some(7), None);
        let dispatched = compute_opportunity_id(route_id, Some(7), None);
        let quoted = compute_opportunity_id(route_id, Some(7), Some(123_456));
        assert_eq!(enqueued, dispatched);
        assert_eq!(dispatched, quoted);
        assert_ne!(
            quoted,
            compute_opportunity_id(route_id, Some(8), Some(123_456))
        );
    }

    #[test]
    fn phase19_replay_tracks_events_by_kind_fee_completeness_and_missed_reasons() {
        let mut ev_complete = sample_event(
            "opp_fee_ok",
            OpportunityEventKind::ExactQuoteCompleted,
            2,
            Some(-100),
            Some("negative_gross"),
        );
        ev_complete.fee_breakdown = Some(FeeBreakdownRecord {
            costs_complete: true,
            base_fee_lamports: Some(5_000),
            priority_fee_lamports: Some(1_000),
            total_costs_lamports: Some(6_000),
            ..FeeBreakdownRecord::default()
        });
        let ev_enqueued = sample_event(
            "opp_fee_ok",
            OpportunityEventKind::CandidateEnqueued,
            2,
            None,
            None,
        );
        let ev_exp = sample_event(
            "opp_exp",
            OpportunityEventKind::OpportunityExpired,
            3,
            None,
            Some("queue_ttl_expired"),
        );
        let report = replay_events(&[ev_enqueued, ev_complete, ev_exp]);
        assert_eq!(report.total_events, 3);
        assert_eq!(report.total_opportunities, 2);
        assert_eq!(report.fee_complete_count, 1);
        assert_eq!(report.fee_incomplete_count, 0);
        assert_eq!(report.events_by_kind.get("candidate_enqueued"), Some(&1));
        assert_eq!(report.events_by_kind.get("exact_quote_completed"), Some(&1));
        assert_eq!(report.events_by_kind.get("opportunity_expired"), Some(&1));
        assert_eq!(
            report.missed_opportunity_reasons.get("negative_gross"),
            Some(&1)
        );
        assert_eq!(
            report.missed_opportunity_reasons.get("queue_ttl_expired"),
            Some(&1)
        );
    }
}
