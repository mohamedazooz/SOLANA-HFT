use super::run::{
    classify_recovery_failure, recovery_probe_plan, sanitize_recovery_error, RecoveryFailureClass,
};
use super::*;

/// Typed, counted watermark-recovery failure (F-01). `summary` is a
/// single sanitized line; `classes` carries one entry per failed probe
/// (plus cooldown/no-provider aggregates) for the caller's counters.
#[derive(Debug)]
pub(super) struct RecoveryFailure {
    pub(super) classes: Vec<RecoveryFailureClass>,
    pub(super) summary: String,
}

impl std::fmt::Display for RecoveryFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.summary)
    }
}

impl Error for RecoveryFailure {}

/// Phase-3 per-stage latency samples (microseconds), process-local like
/// the provider-latency cache. Stages separate RPC time (batch fetch,
/// provider attempts) from CPU time (assembly, validation) so stale
/// results can be attributed instead of guessed from aggregate latency.
/// Bounded: each stage keeps a draining-half ring (see `push_sample`
/// semantics in the scheduler; here capped at 2,048 samples/stage).
static STAGE_SAMPLES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<&'static str, Vec<u64>>>,
> = std::sync::OnceLock::new();

const STAGE_SAMPLE_CAP: usize = 2_048;

pub(super) fn record_stage_sample(stage: &'static str, elapsed: Duration) {
    let map = STAGE_SAMPLES.get_or_init(Default::default);
    let mut guard = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let samples = guard.entry(stage).or_default();
    if samples.len() >= STAGE_SAMPLE_CAP {
        samples.drain(..STAGE_SAMPLE_CAP / 2);
    }
    samples.push(u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX));
}

/// Per-stage p50/p95/p99 + sample counts for the final report.
/// Keys are stage names; `*_rpc` stages are provider/network time,
/// `*_cpu` stages are local CPU work.
pub(super) fn stage_latency_summary() -> serde_json::Value {
    let map = STAGE_SAMPLES.get_or_init(Default::default);
    let guard = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut out = serde_json::Map::new();
    let mut stages: Vec<&'static str> = guard.keys().copied().collect();
    stages.sort_unstable();
    for stage in stages {
        let samples = &guard[stage];
        out.insert(
            stage.to_string(),
            serde_json::json!({
                "count": samples.len(),
                "p50_us": latency_percentile_us(samples, 50),
                "p95_us": latency_percentile_us(samples, 95),
                "p99_us": latency_percentile_us(samples, 99),
            }),
        );
    }
    serde_json::Value::Object(out)
}

type RpcBatchResponse =
    solana_client::rpc_response::Response<Vec<Option<solana_sdk::account::Account>>>;
type SingleflightBatchKey = (String, Vec<Pubkey>, Option<u64>);

struct InflightSlot<T> {
    done: std::sync::Mutex<Option<Arc<Result<T, String>>>>,
    ready: std::sync::Condvar,
}

impl<T> InflightSlot<T> {
    fn new() -> Self {
        Self {
            done: std::sync::Mutex::new(None),
            ready: std::sync::Condvar::new(),
        }
    }
}

/// In-flight singleflight deduplication coordinator (zero temporal caching).
/// An entry exists ONLY while its RPC request is actively executing on the
/// network; as soon as the leader completes (or panics), the entry is removed
/// before returning, so sequential requests always fetch fresh Clock + state.
struct SingleflightCoordinator<T> {
    inflight: std::sync::Mutex<HashMap<SingleflightBatchKey, Arc<InflightSlot<T>>>>,
    hits: std::sync::atomic::AtomicU64,
    misses: std::sync::atomic::AtomicU64,
}

impl<T> Default for SingleflightCoordinator<T> {
    fn default() -> Self {
        Self {
            inflight: std::sync::Mutex::new(HashMap::new()),
            hits: std::sync::atomic::AtomicU64::new(0),
            misses: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

struct SingleflightLeaderGuard<'a, T> {
    coordinator: &'a SingleflightCoordinator<T>,
    key: SingleflightBatchKey,
    slot: Arc<InflightSlot<T>>,
    completed: bool,
}

impl<T> Drop for SingleflightLeaderGuard<'_, T> {
    fn drop(&mut self) {
        {
            let mut inflight = self
                .coordinator
                .inflight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(current) = inflight.get(&self.key) {
                if Arc::ptr_eq(current, &self.slot) {
                    inflight.remove(&self.key);
                }
            }
        }
        if !self.completed {
            let mut done = self
                .slot
                .done
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if done.is_none() {
                *done = Some(Arc::new(Err("singleflight leader panicked".to_string())));
                self.slot.ready.notify_all();
            }
        }
    }
}

impl<T: Clone> SingleflightCoordinator<T> {
    /// Execute `fetch` once for all concurrent callers sharing `key`. Returns
    /// `(result, joined_inflight)` so callers know whether this call avoided a
    /// duplicate RPC request. Never caches across sequential calls.
    fn execute<F>(&self, key: SingleflightBatchKey, fetch: F) -> (Result<T, String>, bool)
    where
        F: FnOnce() -> Result<T, String>,
    {
        enum Role<T> {
            Leader(Arc<InflightSlot<T>>),
            Follower(Arc<InflightSlot<T>>),
        }
        let role = {
            let mut inflight = self
                .inflight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = inflight.get(&key) {
                self.hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Role::Follower(Arc::clone(existing))
            } else {
                self.misses
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let slot = Arc::new(InflightSlot::new());
                inflight.insert(key.clone(), Arc::clone(&slot));
                Role::Leader(slot)
            }
        };
        match role {
            Role::Follower(slot) => {
                let mut guard = slot
                    .done
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while guard.is_none() {
                    guard = slot
                        .ready
                        .wait(guard)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                let result = guard
                    .as_ref()
                    .expect("condvar only breaks when Some")
                    .as_ref()
                    .clone();
                (result, true)
            }
            Role::Leader(slot) => {
                let mut guard = SingleflightLeaderGuard {
                    coordinator: self,
                    key,
                    slot: Arc::clone(&slot),
                    completed: false,
                };
                let result = Arc::new(fetch());
                {
                    let mut inflight = self
                        .inflight
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(current) = inflight.get(&guard.key) {
                        if Arc::ptr_eq(current, &slot) {
                            inflight.remove(&guard.key);
                        }
                    }
                }
                {
                    let mut done = slot
                        .done
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    *done = Some(Arc::clone(&result));
                    slot.ready.notify_all();
                }
                guard.completed = true;
                (result.as_ref().clone(), false)
            }
        }
    }

    fn counts(&self) -> (u64, u64) {
        (
            self.hits.load(std::sync::atomic::Ordering::Relaxed),
            self.misses.load(std::sync::atomic::Ordering::Relaxed),
        )
    }
}

#[derive(Default)]
struct RpcConcurrencyState {
    active_total: usize,
    peak_total: usize,
    per_provider_active: HashMap<String, usize>,
    per_provider_peak: HashMap<String, usize>,
    per_provider_requests: HashMap<String, u64>,
    per_provider_dedup_hits: HashMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AccountKeyCoalesceKey {
    pubkey: Pubkey,
    provider_class: String,
    commitment: &'static str,
    min_context_slot: Option<u64>,
    encoding: &'static str,
}

#[derive(Clone)]
struct CoalescedAccountResult {
    context_slot: u64,
    account: Option<solana_sdk::account::Account>,
    #[allow(dead_code)]
    revision_digest: Option<u64>,
    #[allow(dead_code)]
    fetch_timestamp_ns: u64,
    #[allow(dead_code)]
    provider: String,
}

struct KeyInflightSlot {
    done: std::sync::Mutex<Option<Result<CoalescedAccountResult, String>>>,
    ready: std::sync::Condvar,
    active_consumers: std::sync::atomic::AtomicUsize,
}

impl KeyInflightSlot {
    fn new() -> Self {
        Self {
            done: std::sync::Mutex::new(None),
            ready: std::sync::Condvar::new(),
            active_consumers: std::sync::atomic::AtomicUsize::new(1),
        }
    }
}

#[derive(Default)]
struct AccountKeyCoalescerMetrics {
    account_level_requests: u64,
    unique_keys_seen: HashSet<Pubkey>,
    coalesced_waiters: u64,
    coalescing_hit_count: u64,
    partial_overlap_count: u64,
    batch_requests: u64,
    batch_key_sum: u64,
    max_batch_size: usize,
    missing_account_count: u64,
    revision_mismatch_count: u64,
    context_slot_mismatch_count: u64,
    cancelled_consumers: u64,
    cancelled_upstream_requests: u64,
    coalescer_queue_wait_us_total: u64,
    coalescer_execution_us_total: u64,
    // Phase 6 slot-coherence telemetry: observed context-slot skew across the
    // keys of one assembled batch, and coherent refetches triggered by it.
    slot_skew_max: u64,
    slot_skew_sum: u64,
    slot_skew_samples: u64,
    coherent_refetch_count: u64,
    coherent_refetch_keys: u64,
}

struct AccountKeyCoalescer {
    inflight: std::sync::Mutex<HashMap<AccountKeyCoalesceKey, Arc<KeyInflightSlot>>>,
    metrics: std::sync::Mutex<AccountKeyCoalescerMetrics>,
}

impl Default for AccountKeyCoalescer {
    fn default() -> Self {
        Self {
            inflight: std::sync::Mutex::new(HashMap::new()),
            metrics: std::sync::Mutex::new(AccountKeyCoalescerMetrics::default()),
        }
    }
}

struct KeyWaiterGuard<'a> {
    coalescer: &'a AccountKeyCoalescer,
    entries: Vec<(AccountKeyCoalesceKey, Arc<KeyInflightSlot>, bool)>,
    completed: bool,
}

impl Drop for KeyWaiterGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            let mut m = self
                .coalescer
                .metrics
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            m.cancelled_consumers = m.cancelled_consumers.saturating_add(1);
        }
        let mut inflight = self
            .coalescer
            .inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (key, slot, is_leader) in &self.entries {
            let remaining = slot
                .active_consumers
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(current) = inflight.get(key) {
                if Arc::ptr_eq(current, slot) && (*is_leader || remaining <= 1) {
                    inflight.remove(key);
                }
            }
            if *is_leader && !self.completed {
                let mut done = slot
                    .done
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if done.is_none() {
                    *done = Some(Err("account key coalescer leader dropped".to_string()));
                    slot.ready.notify_all();
                }
            }
        }
    }
}

impl AccountKeyCoalescer {
    fn record_revision_mismatch(&self) {
        let mut m = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        m.revision_mismatch_count = m.revision_mismatch_count.saturating_add(1);
    }

    fn execute_batch<F>(
        &self,
        url: &str,
        batch: &[Pubkey],
        commitment: &'static str,
        min_context_slot: Option<u64>,
        encoding: &'static str,
        mut transport: F,
    ) -> Result<RpcBatchResponse, String>
    where
        F: FnMut(&[Pubkey], Option<u64>) -> Result<RpcBatchResponse, String>,
    {
        const MAX_RPC_BATCH_KEYS: usize = 100;
        let started = Instant::now();
        let mut dedup_unique = Vec::with_capacity(batch.len());
        let mut seen = HashSet::with_capacity(batch.len());
        for &pk in batch {
            if seen.insert(pk) {
                dedup_unique.push(pk);
            }
        }
        if dedup_unique.is_empty() {
            return Ok(RpcBatchResponse {
                context: solana_client::rpc_response::RpcResponseContext::new(0),
                value: Vec::new(),
            });
        }

        let mut registrations: Vec<(AccountKeyCoalesceKey, Arc<KeyInflightSlot>, bool)> =
            Vec::with_capacity(dedup_unique.len());
        let mut missing_keys: Vec<Pubkey> = Vec::new();
        let mut follower_hits = 0u64;

        {
            let mut inflight = self
                .inflight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for &pk in &dedup_unique {
                let ckey = AccountKeyCoalesceKey {
                    pubkey: pk,
                    provider_class: url.to_owned(),
                    commitment,
                    min_context_slot,
                    encoding,
                };
                if let Some(existing) = inflight.get(&ckey) {
                    existing
                        .active_consumers
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    follower_hits = follower_hits.saturating_add(1);
                    registrations.push((ckey, Arc::clone(existing), false));
                } else {
                    let slot = Arc::new(KeyInflightSlot::new());
                    inflight.insert(ckey.clone(), Arc::clone(&slot));
                    missing_keys.push(pk);
                    registrations.push((ckey, slot, true));
                }
            }
        }

        let partial_overlap = u64::from(follower_hits > 0 && !missing_keys.is_empty());
        {
            let mut m = self
                .metrics
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            m.account_level_requests = m
                .account_level_requests
                .saturating_add(dedup_unique.len() as u64);
            for &pk in &dedup_unique {
                m.unique_keys_seen.insert(pk);
            }
            if follower_hits > 0 {
                m.coalesced_waiters = m.coalesced_waiters.saturating_add(1);
                m.coalescing_hit_count = m.coalescing_hit_count.saturating_add(follower_hits);
            }
            m.partial_overlap_count = m.partial_overlap_count.saturating_add(partial_overlap);
        }

        let mut guard = KeyWaiterGuard {
            coalescer: self,
            entries: registrations.clone(),
            completed: false,
        };

        // 0ms eager execution: dispatch all missing keys immediately in <=100 chunks.
        let mut leader_error: Option<String> = None;
        if !missing_keys.is_empty() {
            for chunk in missing_keys.chunks(MAX_RPC_BATCH_KEYS) {
                let any_active = registrations
                    .iter()
                    .filter(|(ck, _, is_leader)| *is_leader && chunk.contains(&ck.pubkey))
                    .any(|(_, s, _)| {
                        s.active_consumers.load(std::sync::atomic::Ordering::SeqCst) > 0
                    });
                if !any_active {
                    let mut m = self
                        .metrics
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    m.cancelled_upstream_requests = m.cancelled_upstream_requests.saturating_add(1);
                    continue;
                }
                {
                    let mut m = self
                        .metrics
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    m.batch_requests = m.batch_requests.saturating_add(1);
                    m.batch_key_sum = m.batch_key_sum.saturating_add(chunk.len() as u64);
                    m.max_batch_size = m.max_batch_size.max(chunk.len());
                }
                let batch_start_ns = now_unix_ns().0;
                let batch_timer = Instant::now();
                let req_id = super::integrity::global_auditor().next_http_request_id();
                let rpc_res = transport(chunk, min_context_slot);
                let fetch_ts_ns = now_unix_ns().0;
                let batch_latency_ms =
                    u64::try_from(batch_timer.elapsed().as_millis()).unwrap_or(u64::MAX);
                let provider_label = arb_provider::probe::redact_url(url);
                match rpc_res {
                    Ok(resp) => {
                        let slot_val = resp.context.slot;
                        let mut inflight = self
                            .inflight
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let mut missing_in_resp = 0u64;
                        let mut missing_keys_vec = Vec::new();
                        let mut returned_count = 0usize;
                        let mut seen_chunk = HashSet::with_capacity(chunk.len());
                        let mut duplicate_count = 0usize;
                        for (idx, &pk) in chunk.iter().enumerate() {
                            if !seen_chunk.insert(pk) {
                                duplicate_count += 1;
                            }
                            let acc = resp.value.get(idx).cloned().flatten();
                            if let Some(ref account) = acc {
                                returned_count += 1;
                                let hash = super::evaluation::raw_account_digest(
                                    &account.owner,
                                    &account.data,
                                );
                                super::integrity::global_auditor().record_http_observation(
                                    pk,
                                    slot_val,
                                    account.owner,
                                    account.data.len(),
                                    hash,
                                    &provider_label,
                                    None,
                                    None,
                                    None,
                                );
                            } else {
                                missing_in_resp = missing_in_resp.saturating_add(1);
                                if missing_keys_vec.len() < 16 {
                                    missing_keys_vec.push(pk.to_string());
                                }
                                super::integrity::global_auditor().record_missing_account(
                                    pk,
                                    format!(
                                        "missing from getMultipleAccounts at slot {slot_val} provider={provider_label}"
                                    ),
                                );
                            }
                            let digest = acc
                                .as_ref()
                                .map(|a| super::evaluation::raw_account_digest(&a.owner, &a.data));
                            let res = CoalescedAccountResult {
                                context_slot: slot_val,
                                account: acc,
                                revision_digest: digest,
                                fetch_timestamp_ns: fetch_ts_ns,
                                provider: provider_label.clone(),
                            };
                            if let Some((ck, slot_arc, _)) = registrations
                                .iter()
                                .find(|(ck, _, is_l)| *is_l && ck.pubkey == pk)
                            {
                                if let Some(cur) = inflight.get(ck) {
                                    if Arc::ptr_eq(cur, slot_arc) {
                                        inflight.remove(ck);
                                    }
                                }
                                let mut done = slot_arc
                                    .done
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                *done = Some(Ok(res));
                                slot_arc.ready.notify_all();
                            }
                        }
                        drop(inflight);
                        super::integrity::global_auditor().record_http_batch(
                            super::integrity::HttpBatchAuditRecord {
                                request_id: req_id,
                                provider: provider_label.clone(),
                                start_time_ns: batch_start_ns,
                                completion_time_ns: fetch_ts_ns,
                                requested_keys_count: chunk.len(),
                                returned_keys_count: returned_count,
                                context_slot: slot_val,
                                missing_keys: missing_keys_vec,
                                missing_keys_count: usize::try_from(missing_in_resp)
                                    .unwrap_or(usize::MAX),
                                duplicate_keys: duplicate_count,
                                failed_keys: 0,
                                latency_ms: batch_latency_ms,
                                validation_result: if missing_in_resp == 0 {
                                    "ok"
                                } else {
                                    "partial_missing"
                                },
                                error_class: None,
                            },
                        );
                        if missing_in_resp > 0 {
                            let mut m = self
                                .metrics
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            m.missing_account_count =
                                m.missing_account_count.saturating_add(missing_in_resp);
                        }
                    }
                    Err(err) => {
                        let err_class = super::integrity::classify_http_audit_error(&err);
                        super::integrity::global_auditor().record_http_batch(
                            super::integrity::HttpBatchAuditRecord {
                                request_id: req_id,
                                provider: provider_label.clone(),
                                start_time_ns: batch_start_ns,
                                completion_time_ns: fetch_ts_ns,
                                requested_keys_count: chunk.len(),
                                returned_keys_count: 0,
                                context_slot: 0,
                                missing_keys: Vec::new(),
                                missing_keys_count: 0,
                                duplicate_keys: 0,
                                failed_keys: chunk.len(),
                                latency_ms: batch_latency_ms,
                                validation_result: err_class,
                                error_class: Some(err_class),
                            },
                        );
                        leader_error = Some(err.clone());
                        let mut inflight = self
                            .inflight
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        for &pk in chunk {
                            if let Some((ck, slot_arc, _)) = registrations
                                .iter()
                                .find(|(ck, _, is_l)| *is_l && ck.pubkey == pk)
                            {
                                if let Some(cur) = inflight.get(ck) {
                                    if Arc::ptr_eq(cur, slot_arc) {
                                        inflight.remove(ck);
                                    }
                                }
                                let mut done = slot_arc
                                    .done
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                *done = Some(Err(err.clone()));
                                slot_arc.ready.notify_all();
                            }
                        }
                    }
                }
            }
        }
        if let Some(err) = leader_error {
            guard.completed = true;
            return Err(err);
        }

        let wait_started = Instant::now();
        let mut by_pubkey: HashMap<Pubkey, CoalescedAccountResult> =
            HashMap::with_capacity(dedup_unique.len());
        for (ck, slot_arc, _) in &registrations {
            let mut done = slot_arc
                .done
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while done.is_none() {
                done = slot_arc
                    .ready
                    .wait(done)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            let val = done
                .as_ref()
                .expect("condvar only breaks when Some")
                .as_ref()
                .map_err(Clone::clone)?;
            by_pubkey.insert(ck.pubkey, val.clone());
        }
        let wait_elapsed_us = u64::try_from(wait_started.elapsed().as_micros()).unwrap_or(u64::MAX);

        // Enforce strict context-slot coherence across coalesced keys:
        // never mix keys resolved at different slots into one RpcBatchResponse.
        let max_slot = by_pubkey
            .values()
            .map(|r| r.context_slot)
            .max()
            .unwrap_or(0);
        let min_slot = by_pubkey
            .values()
            .map(|r| r.context_slot)
            .min()
            .unwrap_or(max_slot);
        let slot_skew = max_slot.saturating_sub(min_slot);
        {
            let mut m = self
                .metrics
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            m.slot_skew_max = m.slot_skew_max.max(slot_skew);
            m.slot_skew_sum = m.slot_skew_sum.saturating_add(slot_skew);
            m.slot_skew_samples = m.slot_skew_samples.saturating_add(1);
        }
        let mismatched_keys: Vec<Pubkey> = dedup_unique
            .iter()
            .copied()
            .filter(|pk| {
                by_pubkey
                    .get(pk)
                    .is_some_and(|r| r.context_slot != max_slot)
            })
            .collect();
        let final_slot = if !mismatched_keys.is_empty() {
            {
                let mut m = self
                    .metrics
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                m.context_slot_mismatch_count = m
                    .context_slot_mismatch_count
                    .saturating_add(mismatched_keys.len() as u64);
                m.batch_requests = m.batch_requests.saturating_add(1);
                m.batch_key_sum = m.batch_key_sum.saturating_add(dedup_unique.len() as u64);
                m.coherent_refetch_count = m.coherent_refetch_count.saturating_add(1);
                m.coherent_refetch_keys = m
                    .coherent_refetch_keys
                    .saturating_add(dedup_unique.len() as u64);
            }
            // Fetch the whole batch pinned to min_context_slot=Some(max_slot) so
            // Clock + pools + vaults come from one verified coherent RPC context.
            let coherent = transport(&dedup_unique, Some(max_slot))?;
            let c_slot = coherent.context.slot;
            for (idx, &pk) in dedup_unique.iter().enumerate() {
                let acc = coherent.value.get(idx).cloned().flatten();
                // Phase 6: compute the revision digest on the coherent refetch
                // exactly like the primary path (was None, silently dropping
                // revision evidence for refetched batches).
                let digest = acc
                    .as_ref()
                    .map(|a| super::evaluation::raw_account_digest(&a.owner, &a.data));
                by_pubkey.insert(
                    pk,
                    CoalescedAccountResult {
                        context_slot: c_slot,
                        account: acc,
                        revision_digest: digest,
                        fetch_timestamp_ns: now_unix_ns().0,
                        provider: arb_provider::probe::redact_url(url),
                    },
                );
            }
            c_slot
        } else {
            max_slot
        };

        let values = batch
            .iter()
            .map(|pk| by_pubkey.get(pk).and_then(|r| r.account.clone()))
            .collect::<Vec<_>>();
        guard.completed = true;
        let exec_elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        {
            let mut m = self
                .metrics
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            m.coalescer_queue_wait_us_total = m
                .coalescer_queue_wait_us_total
                .saturating_add(wait_elapsed_us);
            m.coalescer_execution_us_total = m
                .coalescer_execution_us_total
                .saturating_add(exec_elapsed_us);
        }
        Ok(RpcBatchResponse {
            context: solana_client::rpc_response::RpcResponseContext::new(final_slot),
            value: values,
        })
    }

    fn metrics_snapshot(&self) -> serde_json::Value {
        let m = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let avg_batch_x100 = m
            .batch_key_sum
            .saturating_mul(100)
            .checked_div(m.batch_requests)
            .unwrap_or(0);
        serde_json::json!({
            "account_level_requests": m.account_level_requests,
            "unique_account_keys_requested": m.unique_keys_seen.len(),
            "coalesced_waiters": m.coalesced_waiters,
            "coalescing_hit_count": m.coalescing_hit_count,
            "partial_overlap_count": m.partial_overlap_count,
            "batch_requests": m.batch_requests,
            "avg_batch_size_x100": avg_batch_x100,
            "max_batch_size": m.max_batch_size,
            "missing_account_count": m.missing_account_count,
            "revision_mismatch_count": m.revision_mismatch_count,
            "context_slot_mismatch_count": m.context_slot_mismatch_count,
            "cancelled_consumers": m.cancelled_consumers,
            "cancelled_upstream_requests": m.cancelled_upstream_requests,
            "coalescer_queue_wait_us": m.coalescer_queue_wait_us_total,
            "coalescer_execution_us": m.coalescer_execution_us_total,
            "slot_skew_max": m.slot_skew_max,
            "slot_skew_sum": m.slot_skew_sum,
            "slot_skew_samples": m.slot_skew_samples,
            "slot_skew_avg_x100": m
                .slot_skew_sum
                .saturating_mul(100)
                .checked_div(m.slot_skew_samples)
                .unwrap_or(0),
            "coherent_refetch_count": m.coherent_refetch_count,
            "coherent_refetch_keys": m.coherent_refetch_keys,
        })
    }
}

static SNAPSHOT_SINGLEFLIGHT: std::sync::OnceLock<SingleflightCoordinator<RpcBatchResponse>> =
    std::sync::OnceLock::new();
static SNAPSHOT_KEY_COALESCER: std::sync::OnceLock<AccountKeyCoalescer> =
    std::sync::OnceLock::new();
static SNAPSHOT_RPC_CONCURRENCY: std::sync::OnceLock<std::sync::Mutex<RpcConcurrencyState>> =
    std::sync::OnceLock::new();

struct ActiveRpcGuard {
    provider_label: String,
}

impl Drop for ActiveRpcGuard {
    fn drop(&mut self) {
        let state = SNAPSHOT_RPC_CONCURRENCY.get_or_init(Default::default);
        let mut guard = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.active_total = guard.active_total.saturating_sub(1);
        if let Some(active) = guard.per_provider_active.get_mut(&self.provider_label) {
            *active = active.saturating_sub(1);
        }
    }
}

fn enter_active_rpc_request(url: &str) -> ActiveRpcGuard {
    let provider_label = arb_provider::probe::redact_url(url);
    let state = SNAPSHOT_RPC_CONCURRENCY.get_or_init(Default::default);
    let mut guard = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.active_total = guard.active_total.saturating_add(1);
    if guard.active_total > guard.peak_total {
        guard.peak_total = guard.active_total;
    }
    let active = guard
        .per_provider_active
        .entry(provider_label.clone())
        .or_insert(0);
    *active = active.saturating_add(1);
    let active_val = *active;
    let peak = guard
        .per_provider_peak
        .entry(provider_label.clone())
        .or_insert(0);
    if active_val > *peak {
        *peak = active_val;
    }
    let reqs = guard
        .per_provider_requests
        .entry(provider_label.clone())
        .or_insert(0);
    *reqs = reqs.saturating_add(1);
    ActiveRpcGuard { provider_label }
}

fn record_provider_dedup_hit(url: &str) {
    let provider_label = arb_provider::probe::redact_url(url);
    let state = SNAPSHOT_RPC_CONCURRENCY.get_or_init(Default::default);
    let mut guard = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let hits = guard
        .per_provider_dedup_hits
        .entry(provider_label)
        .or_insert(0);
    *hits = hits.saturating_add(1);
}

fn execute_singleflight_batch(
    url: &str,
    batch: &[Pubkey],
    min_context_slot: Option<u64>,
) -> Result<RpcBatchResponse, String> {
    let is_clock_only = batch.len() == 1 && batch[0] == CLOCK_SYSVAR_ID;
    if is_clock_only {
        let coordinator = SNAPSHOT_SINGLEFLIGHT.get_or_init(Default::default);
        let key = (url.to_owned(), batch.to_vec(), min_context_slot);
        let (result, joined_inflight) = coordinator.execute(key, || {
            let _active_guard = enter_active_rpc_request(url);
            let started = Instant::now();
            let rpc = shared_rpc_client(url, configured_snapshot_timeout());
            let response = rpc
                .get_multiple_accounts_with_config(
                    batch,
                    snapshot_rpc_account_info_config(min_context_slot),
                )
                .map_err(|error| error.to_string());
            record_stage_sample("clock_fetch_rpc", started.elapsed());
            response
        });
        if joined_inflight {
            record_provider_dedup_hit(url);
        }
        return result;
    }

    let key_coalescer = SNAPSHOT_KEY_COALESCER.get_or_init(Default::default);
    let url_owned = url.to_owned();
    key_coalescer.execute_batch(
        url,
        batch,
        "processed",
        min_context_slot,
        "base64",
        |chunk, req_min_slot| {
            let _active_guard = enter_active_rpc_request(&url_owned);
            let rpc = shared_rpc_client(&url_owned, configured_snapshot_timeout());
            rpc.get_multiple_accounts_with_config(
                chunk,
                snapshot_rpc_account_info_config(req_min_slot),
            )
            .map_err(|error| error.to_string())
        },
    )
}

pub(super) fn rpc_concurrency_and_dedup_summary() -> serde_json::Value {
    let coordinator = SNAPSHOT_SINGLEFLIGHT.get_or_init(Default::default);
    let (dedup_hits, dedup_misses) = coordinator.counts();
    let key_coalescer = SNAPSHOT_KEY_COALESCER.get_or_init(Default::default);
    let state = SNAPSHOT_RPC_CONCURRENCY.get_or_init(Default::default);
    let guard = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut providers = serde_json::Map::new();
    let mut labels: Vec<String> = guard
        .per_provider_requests
        .keys()
        .chain(guard.per_provider_dedup_hits.keys())
        .cloned()
        .collect();
    labels.sort();
    labels.dedup();
    let health_summary = snapshot_provider_health_summary();
    for label in labels {
        let mut entry = serde_json::json!({
            "requests_issued": guard.per_provider_requests.get(&label).copied().unwrap_or(0),
            "singleflight_dedup_hits": guard.per_provider_dedup_hits.get(&label).copied().unwrap_or(0),
            "active_concurrency": guard.per_provider_active.get(&label).copied().unwrap_or(0),
            "peak_concurrency": guard.per_provider_peak.get(&label).copied().unwrap_or(0),
        });
        // Phase 6: deterministic health observability (no selection change).
        // A provider with RPC traffic but no latency evidence is reported
        // honestly as unavailable rather than healthy.
        let health = health_summary
            .get(&label)
            .cloned()
            .unwrap_or_else(|| serde_json::json!({"health": "unavailable"}));
        if let (Some(entry_obj), serde_json::Value::Object(health_obj)) =
            (entry.as_object_mut(), health)
        {
            for (key, value) in health_obj {
                entry_obj.insert(key, value);
            }
        }
        providers.insert(label.clone(), entry);
    }
    // Include health-only providers (cooldown/failure evidence, no counted
    // RPC traffic in this window) so a fully-cooled provider is observable.
    for (label, health) in health_summary {
        providers.entry(label).or_insert(health);
    }
    serde_json::json!({
        "singleflight_dedup_hits": dedup_hits,
        "singleflight_dedup_misses": dedup_misses,
        "key_coalescing": key_coalescer.metrics_snapshot(),
        "active_rpc_requests": guard.active_total,
        "active_rpc_requests_peak": guard.peak_total,
        "clock_temporal_cache_enabled": false,
        "per_provider": providers,
    })
}

/// Structured tag carried by every pool-drift error from
/// [`ensure_pool_unchanged`]. The evaluation retry classifier matches on
/// this prefix (in addition to the typed `ArbError::State` variant) so a
/// drift stays retryable even if the error is re-boxed as text upstream.
pub(crate) const DRIFT_ERROR_PREFIX: &str = "pool_snapshot_drift:";

/// Maximum local-quota `retry_after` this process will honor inline before
/// failing the route for this pass. A bucket needing longer must not block
/// a quote worker; the route is retried on a later pass instead.
pub(crate) const QUOTA_WAIT_CAP_MS: u64 = 5_000;

fn quota_wait_within_cap(wait_ms: u64) -> bool {
    wait_ms <= QUOTA_WAIT_CAP_MS
}

fn quota_wait_capped_ms(wait_ms: u64) -> u64 {
    wait_ms.min(QUOTA_WAIT_CAP_MS)
}

fn snapshot_rpc_account_info_config(
    min_context_slot: Option<u64>,
) -> solana_client::rpc_config::RpcAccountInfoConfig {
    solana_client::rpc_config::RpcAccountInfoConfig {
        encoding: Some(solana_account_decoder_client_types::UiAccountEncoding::Base64),
        commitment: Some(CommitmentConfig::processed()),
        min_context_slot,
        ..Default::default()
    }
}

fn should_retry_snapshot_after_head_advance(
    attempt: usize,
    snapshot_slot: u64,
    latest_head_slot: u64,
) -> bool {
    attempt == 0 && latest_head_slot > snapshot_slot
}

type RpcClientCacheKey = (String, u64);

#[derive(Default)]
struct SharedRpcClientCache {
    entries: HashMap<RpcClientCacheKey, Arc<RpcClient>>,
    insertion_order: std::collections::VecDeque<RpcClientCacheKey>,
}

impl SharedRpcClientCache {
    fn get(&self, key: &RpcClientCacheKey) -> Option<Arc<RpcClient>> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: RpcClientCacheKey, client: Arc<RpcClient>, capacity: usize) {
        if capacity == 0 {
            return;
        }
        if !self.entries.contains_key(&key) {
            while self.entries.len() >= capacity {
                let Some(oldest_key) = self.insertion_order.pop_front() else {
                    break;
                };
                self.entries.remove(&oldest_key);
            }
            self.insertion_order.push_back(key.clone());
        }
        self.entries.insert(key, client);
    }
}

static SHARED_RPC_CLIENT_CACHE: std::sync::OnceLock<std::sync::Mutex<SharedRpcClientCache>> =
    std::sync::OnceLock::new();

// Per-endpoint successful snapshot latency. This is deliberately process-local:
// no provider is assumed fastest forever, and no extra probe traffic is generated.
type SnapshotProviderLatencyCache = std::sync::Mutex<HashMap<String, (u128, u64)>>;
static SNAPSHOT_PROVIDER_LATENCY: std::sync::OnceLock<SnapshotProviderLatencyCache> =
    std::sync::OnceLock::new();

type SnapshotProviderCooldownCache = std::sync::Mutex<HashMap<String, Instant>>;
static SNAPSHOT_PROVIDER_COOLDOWNS: std::sync::OnceLock<SnapshotProviderCooldownCache> =
    std::sync::OnceLock::new();

#[derive(Default)]
struct SnapshotProviderFailureCounts {
    counts: HashMap<String, u32>,
}

static SNAPSHOT_PROVIDER_FAILURES: std::sync::OnceLock<
    std::sync::Mutex<SnapshotProviderFailureCounts>,
> = std::sync::OnceLock::new();

static SNAPSHOT_QUOTA_MANAGER: std::sync::OnceLock<
    std::sync::Mutex<HashMap<String, arb_provider::quota::TokenBucket>>,
> = std::sync::OnceLock::new();

fn snapshot_endpoint_salt(url: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in url.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn snapshot_now_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let origin = START.get_or_init(Instant::now);
    origin.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn snapshot_provider_effective_rps(url: &str, method: &str) -> u64 {
    use arb_provider::capabilities::{capabilities_for_url, QuotaValue};
    use arb_provider::quota::QuotaPolicy;

    match capabilities_for_url(url) {
        Some(caps) => {
            if let Some(method_rps) = caps.method_rate(method) {
                QuotaPolicy::documented(method_rps).effective_requests_per_sec()
            } else if let QuotaValue::Known(rps) = caps.limits.requests_per_sec {
                QuotaPolicy::documented(rps).effective_requests_per_sec()
            } else {
                QuotaPolicy::unknown().effective_requests_per_sec()
            }
        }
        None => QuotaPolicy::unknown().effective_requests_per_sec(),
    }
}

fn try_reserve_snapshot_quota(url: &str, method: &str, cost: u64) -> Result<(), u64> {
    let now_ms = snapshot_now_ms();
    let provider_key = arb_provider::probe::redact_url(url);
    let rps = snapshot_provider_effective_rps(url, method);
    let cost = cost.min(rps.max(1));
    let map = SNAPSHOT_QUOTA_MANAGER.get_or_init(Default::default);
    let mut guard = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let bucket = guard
        .entry(format!("{provider_key}:{method}"))
        .or_insert_with(|| arb_provider::quota::TokenBucket::new(rps.max(1), rps.max(1), now_ms));
    bucket.try_reserve(cost, now_ms)
}

fn record_snapshot_transient_failure(url: &str) -> u32 {
    let map = SNAPSHOT_PROVIDER_FAILURES.get_or_init(Default::default);
    let mut guard = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = guard.counts.entry(url.to_owned()).or_insert(0);
    *entry = entry.saturating_add(1);
    *entry
}

fn reset_snapshot_failures(url: &str) {
    if let Some(map) = SNAPSHOT_PROVIDER_FAILURES.get() {
        let mut guard = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.counts.remove(url);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapshotRpcFailureClass {
    RateLimited,
    Forbidden,
    UnsupportedRequest,
    Transient,
}

/// Phase 6 deterministic provider health derivation. Observability only:
/// selection order is unchanged (configured primary pinned, fallbacks by
/// EWMA latency, cooled providers filtered), so health reporting can never
/// cause uncontrolled provider switching or incoherent snapshot mixing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RpcProviderHealth {
    Healthy,
    Degraded,
    Cooldown,
    Unavailable,
}

impl RpcProviderHealth {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            RpcProviderHealth::Healthy => "healthy",
            RpcProviderHealth::Degraded => "degraded",
            RpcProviderHealth::Cooldown => "cooldown",
            RpcProviderHealth::Unavailable => "unavailable",
        }
    }
}

/// Pure health transition rules (unit-tested):
/// - no latency evidence at all -> `Unavailable` (never succeeded; do not
///   present an unproven endpoint as healthy);
/// - active cooldown longer than 120s (the 403-class 300s cooldown) ->
///   `Unavailable`, shorter cooldown -> `Cooldown`;
/// - consecutive transient failures >= 3 (the default
///   `RPC_MAX_FAILURES_BEFORE_COOLDOWN` threshold) or EWMA latency above
///   4s -> `Degraded`;
/// - otherwise `Healthy`.
fn rpc_provider_health(
    cooldown_remaining: Option<Duration>,
    consecutive_transient_failures: u32,
    ewma_latency: Option<Duration>,
    latency_samples: u64,
) -> RpcProviderHealth {
    if let Some(remaining) = cooldown_remaining {
        if remaining > Duration::from_secs(120) {
            return RpcProviderHealth::Unavailable;
        }
        return RpcProviderHealth::Cooldown;
    }
    if latency_samples == 0 && ewma_latency.is_none() {
        return RpcProviderHealth::Unavailable;
    }
    if consecutive_transient_failures >= 3
        || ewma_latency.is_some_and(|latency| latency > Duration::from_secs(4))
    {
        return RpcProviderHealth::Degraded;
    }
    RpcProviderHealth::Healthy
}

/// Per-provider Phase 6 health snapshot keyed by redacted provider label.
/// Sources are the existing latency EWMA cache, cooldown cache, and
/// consecutive-transient-failure counts; no new probe traffic is generated.
fn snapshot_provider_health_summary() -> serde_json::Map<String, serde_json::Value> {
    let mut by_label: std::collections::BTreeMap<
        String,
        (Option<Duration>, u32, Option<Duration>, u64),
    > = std::collections::BTreeMap::new();
    {
        let cache = SNAPSHOT_PROVIDER_LATENCY.get_or_init(Default::default);
        if let Ok(entries) = cache.lock() {
            for (url, (ewma_ns, samples)) in entries.iter() {
                let label = arb_provider::probe::redact_url(url);
                let ewma = Duration::from_nanos(u64::try_from(*ewma_ns).unwrap_or(u64::MAX));
                let slot = by_label.entry(label).or_default();
                slot.2 = Some(ewma);
                slot.3 = *samples;
            }
        }
    }
    {
        let cache = SNAPSHOT_PROVIDER_COOLDOWNS.get_or_init(Default::default);
        if let Ok(entries) = cache.lock() {
            let now = Instant::now();
            for (url, until) in entries.iter() {
                if *until <= now {
                    continue;
                }
                let label = arb_provider::probe::redact_url(url);
                by_label.entry(label).or_default().0 = Some(until.saturating_duration_since(now));
            }
        }
    }
    {
        let cache = SNAPSHOT_PROVIDER_FAILURES.get_or_init(Default::default);
        if let Ok(guard) = cache.lock() {
            for (url, count) in guard.counts.iter() {
                let label = arb_provider::probe::redact_url(url);
                by_label.entry(label).or_default().1 = *count;
            }
        }
    }
    let mut out = serde_json::Map::new();
    for (label, (cooldown, failures, ewma, samples)) in by_label {
        let health = rpc_provider_health(cooldown, failures, ewma, samples);
        out.insert(
            label,
            serde_json::json!({
                "health": health.as_str(),
                "cooldown_remaining_ms": cooldown.map(|d| d.as_millis()),
                "consecutive_transient_failures": failures,
                "ewma_latency_ms": ewma.map(|d| d.as_millis()),
                "latency_samples": samples,
            }),
        );
    }
    out
}

fn classify_snapshot_rpc_failure(error: &str) -> SnapshotRpcFailureClass {
    let lower = error.to_ascii_lowercase();
    if lower.contains("429") || lower.contains("too many requests") || lower.contains("rate limit")
    {
        SnapshotRpcFailureClass::RateLimited
    } else if lower.contains("403")
        || lower.contains("forbidden")
        || lower.contains("unauthorized")
        || lower.contains("access denied")
    {
        SnapshotRpcFailureClass::Forbidden
    } else if lower.contains("-32602")
        || lower.contains("unsupported encoding")
        || lower.contains("invalid params")
        || lower.contains("invalid parameter")
    {
        SnapshotRpcFailureClass::UnsupportedRequest
    } else {
        SnapshotRpcFailureClass::Transient
    }
}

fn snapshot_provider_cooldown_remaining(url: &str) -> Option<Duration> {
    let now = Instant::now();
    let cache = SNAPSHOT_PROVIDER_COOLDOWNS.get_or_init(Default::default);
    let mut entries = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    entries.retain(|_, until| *until > now);
    entries
        .get(url)
        .map(|until| until.saturating_duration_since(now))
}

/// Shortest remaining cooldown across the non-WS-only HTTP providers in
/// `urls`, if at least one is cooling down. Used for the bounded
/// wait-and-retry-once path in [`fetch_snapshot_view`].
fn min_snapshot_cooldown_remaining(urls: &[String]) -> Option<Duration> {
    urls.iter()
        .filter(|url| !arb_provider::capabilities::is_ws_only_endpoint(url))
        .filter_map(|url| snapshot_provider_cooldown_remaining(url))
        .min()
}

fn cool_down_snapshot_provider(url: &str, duration: Duration) {
    let cache = SNAPSHOT_PROVIDER_COOLDOWNS.get_or_init(Default::default);
    let mut entries = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    entries.insert(url.to_owned(), Instant::now() + duration);
    if entries.len() > 64 {
        let now = Instant::now();
        entries.retain(|_, until| *until > now);
    }
}

fn snapshot_parallelism_from_value(value: Option<&str>) -> usize {
    value
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .unwrap_or(4)
        .clamp(1, 8)
}

fn configured_snapshot_parallelism() -> usize {
    snapshot_parallelism_from_value(
        std::env::var("SCAN_HTTP_SNAPSHOT_MAX_PARALLEL")
            .ok()
            .as_deref(),
    )
}

fn snapshot_timeout_ms_from_value(value: Option<&str>) -> u64 {
    value
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(4_000)
        .clamp(1_000, 15_000)
}

fn configured_snapshot_timeout() -> Duration {
    Duration::from_millis(snapshot_timeout_ms_from_value(
        std::env::var("SCAN_HTTP_SNAPSHOT_TIMEOUT_MS")
            .ok()
            .as_deref(),
    ))
}

fn snapshot_attempts_from_value(value: Option<&str>) -> u32 {
    value
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .unwrap_or(2)
        .clamp(1, 3)
}

fn configured_snapshot_attempts_per_provider() -> u32 {
    snapshot_attempts_from_value(
        std::env::var("SCAN_HTTP_SNAPSHOT_MAX_ATTEMPTS_PER_PROVIDER")
            .ok()
            .as_deref(),
    )
}

pub(super) fn warm_snapshot_providers(urls: &[String]) {
    if urls.len() <= 1 {
        return;
    }
    let pending: Vec<(usize, &String)> = {
        let cache = SNAPSHOT_PROVIDER_LATENCY.get_or_init(Default::default);
        let entries = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        urls.iter()
            .enumerate()
            .filter(|(_, url)| {
                !entries.contains_key(*url) && !arb_provider::capabilities::is_ws_only_endpoint(url)
            })
            .collect()
    };
    if pending.is_empty() {
        return;
    }
    std::thread::scope(|scope| {
        for (provider_index, url) in pending {
            scope.spawn(move || {
                let started = Instant::now();
                let result = execute_singleflight_batch(url, &[CLOCK_SYSVAR_ID], None);
                let (ok, failure_class) = match result {
                    Ok(response) if !response.value.is_empty() => (true, "none"),
                    Ok(_) => (false, "empty_clock_response"),
                    Err(error) => match classify_snapshot_rpc_failure(&error) {
                        SnapshotRpcFailureClass::RateLimited => {
                            cool_down_snapshot_provider(url, Duration::from_secs(30));
                            (false, "rate_limited")
                        }
                        SnapshotRpcFailureClass::Forbidden => {
                            cool_down_snapshot_provider(url, Duration::from_secs(300));
                            (false, "forbidden")
                        }
                        SnapshotRpcFailureClass::UnsupportedRequest => {
                            (false, "unsupported_request")
                        }
                        SnapshotRpcFailureClass::Transient => (false, "transient"),
                    },
                };
                let elapsed = started.elapsed();
                record_snapshot_provider_latency(url, elapsed, ok);
                eprintln!(
                    "HTTP snapshot provider warmup: provider #{} status={} failure_class={} latency_ms={}",
                    provider_index + 1,
                    if ok { "ready" } else { "unavailable" },
                    failure_class,
                    elapsed.as_millis()
                );
            });
        }
    });
}

fn recovery_anchor_keys(requested_keys: &[Pubkey]) -> Result<Vec<Pubkey>, &'static str> {
    if requested_keys.is_empty() {
        Err("cannot establish an AccountStore watermark without tracked route accounts")
    } else {
        // Clock is the only global watermark needed to reopen the store. Route
        // dependencies are fetched separately in one coherent snapshot each.
        Ok(vec![CLOCK_SYSVAR_ID])
    }
}

pub(super) fn recover_account_store_watermark(
    urls: &[String],
    requested_keys: &[Pubkey],
    store: &AccountStore,
    max_staleness_slots: u64,
) -> Result<(usize, u64), RecoveryFailure> {
    // A global snapshot of hundreds of accounts cannot reliably share one
    // RPC context slot across multiple requests. Re-establish only the Clock
    // watermark with one same-provider request; every route is then fetched
    // and validated as its own complete same-provider, same-slot view.
    //
    // F-01: recovery probes are independent of the ordinary quote-provider
    // cooldown. The bounded probe plan tries every non-cooled provider,
    // plus at most ONE cooled provider (the first) when none are healthy,
    // so a total quote-provider cooldown no longer makes recovery fail
    // with an empty reason — while keeping recovery traffic at one cheap
    // single-account Clock read per round at most.
    let anchor_error =
        |summary: String, classes: Vec<RecoveryFailureClass>| RecoveryFailure { classes, summary };
    let anchor_keys = recovery_anchor_keys(requested_keys).map_err(|error| {
        anchor_error(
            format!("clock_decode_failure: {error}"),
            vec![RecoveryFailureClass::ClockDecodeFailure],
        )
    })?;
    let ordered = ordered_snapshot_providers(urls);
    let cooled_flags: Vec<bool> = ordered
        .iter()
        .map(|(_, url)| snapshot_provider_cooldown_remaining(url).is_some())
        .collect();
    let (probe_indices, cooled_skipped) = recovery_probe_plan(&cooled_flags);
    if probe_indices.is_empty() {
        return Err(anchor_error(
            format!(
                "no_available_provider: {} configured providers, cooled skipped={cooled_skipped}",
                ordered.len()
            ),
            vec![RecoveryFailureClass::NoAvailableProvider],
        ));
    }
    let probe_timeout = configured_snapshot_timeout();
    let mut failures: Vec<String> = Vec::new();
    let mut classes: Vec<RecoveryFailureClass> = Vec::new();
    if cooled_skipped > 0 {
        classes.push(RecoveryFailureClass::ProviderCooldown);
        failures.push(format!(
            "provider_cooldown: {cooled_skipped} cooled providers skipped this round"
        ));
    }
    for probe_position in probe_indices {
        let (provider_index, url) = ordered[probe_position];
        let started = Instant::now();
        let view = match fetch_snapshot_view(std::slice::from_ref(url), &anchor_keys) {
            Ok(view) => view,
            Err(error) => {
                let elapsed = started.elapsed();
                let class = classify_recovery_failure(&error.to_string(), elapsed, probe_timeout);
                classes.push(class);
                failures.push(format!(
                    "provider #{} {}: {}",
                    provider_index + 1,
                    class.as_str(),
                    sanitize_recovery_error(&error.to_string())
                ));
                continue;
            }
        };
        let recovered_accounts = view.len();
        if recovered_accounts != 1 {
            classes.push(RecoveryFailureClass::ClockDecodeFailure);
            failures.push(format!(
                "provider #{} clock_decode_failure: returned {recovered_accounts} Clock watermark accounts instead of one",
                provider_index + 1
            ));
            cool_down_snapshot_provider(url, Duration::from_secs(2));
            continue;
        }
        let recovered_slot = view.clock.slot.0;
        match store.replace_from_snapshot_view_with_max_head_lag(&view, max_staleness_slots) {
            Ok(()) => return Ok((recovered_accounts, recovered_slot)),
            Err(error) => {
                let elapsed = started.elapsed();
                let class = classify_recovery_failure(&error.to_string(), elapsed, probe_timeout);
                classes.push(class);
                cool_down_snapshot_provider(url, Duration::from_secs(2));
                failures.push(format!(
                    "provider #{} {}: Clock watermark rejected at slot {recovered_slot}: {}",
                    provider_index + 1,
                    class.as_str(),
                    sanitize_recovery_error(&error.to_string())
                ));
            }
        }
    }
    if classes.is_empty() {
        classes.push(RecoveryFailureClass::NoAvailableProvider);
    }
    Err(anchor_error(
        format!(
            "no HTTP provider produced a current Clock watermark: {}",
            failures.join("; ")
        ),
        classes,
    ))
}

fn ordered_snapshot_providers(urls: &[String]) -> Vec<(usize, &String)> {
    let cache = SNAPSHOT_PROVIDER_LATENCY.get_or_init(Default::default);
    let entries = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut providers = urls.iter().enumerate().collect::<Vec<_>>();
    // Keep the configured primary aligned with the primary WS feed so its
    // HTTP context slot does not lag a different provider's account updates.
    // Once the primary is cooled down, the caller filters it out and the
    // measured-latency order among independent fallbacks takes over.
    if providers.len() > 1 {
        let primary = providers.remove(0);
        providers.sort_by_key(|(_, url)| {
            entries
                .get(*url)
                .map(|(latency_ns, _samples)| *latency_ns)
                .unwrap_or(u128::MAX)
        });
        providers.insert(0, primary);
    }
    providers
}

fn record_snapshot_provider_latency(url: &str, elapsed: Duration, success: bool) {
    let cache = SNAPSHOT_PROVIDER_LATENCY.get_or_init(Default::default);
    let mut entries = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let sample = if success {
        elapsed.as_nanos()
    } else {
        // A failed endpoint receives a bounded penalty so healthy alternatives
        // are tried first next time; no background probes or paid services needed.
        Duration::from_secs(12).as_nanos()
    };
    let entry = entries.entry(url.to_owned()).or_insert((sample, 0));
    if !success || entry.1 == 0 {
        // A current failure must demote an endpoint immediately; smoothing a
        // 429/403 behind historical low latency would keep hammering it.
        entry.0 = sample;
    } else {
        // EWMA (7/8 previous, 1/8 latest) avoids route-order oscillation.
        entry.0 = entry.0.saturating_mul(7).saturating_add(sample) / 8;
    }
    entry.1 = entry.1.saturating_add(1);
    if entries.len() > 64 {
        // Endpoint lists are configuration-bounded; clearing prevents unbounded
        // growth if configuration rotates during a long-running process.
        entries.clear();
    }
}

/// Reuse one HTTP client per endpoint/timeout so sequential snapshot and fee
/// requests retain the underlying connection pool. Only clients are cached;
/// account bytes and quote snapshots are always fetched fresh.
pub(super) fn shared_rpc_client(url: &str, timeout: Duration) -> Arc<RpcClient> {
    let timeout_ns = timeout.as_nanos().min(u128::from(u64::MAX)) as u64;
    let key = (url.to_owned(), timeout_ns);
    let cache = SHARED_RPC_CLIENT_CACHE.get_or_init(Default::default);

    {
        let entries = match cache.lock() {
            Ok(entries) => entries,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(client) = entries.get(&key) {
            return client;
        }
    }

    let client = Arc::new(RpcClient::new_with_timeout_and_commitment(
        url.to_owned(),
        timeout,
        CommitmentConfig::processed(),
    ));
    let mut entries = match cache.lock() {
        Ok(entries) => entries,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(existing) = entries.get(&key) {
        return existing;
    }
    // Keep the cache bounded while preserving the actual FIFO insertion order.
    entries.insert(key, Arc::clone(&client), 32);
    client
}

pub(super) fn snapshot_batches(requested_keys: &[Pubkey]) -> Vec<Vec<Pubkey>> {
    let mut keys = requested_keys
        .iter()
        .copied()
        .filter(|key| *key != CLOCK_SYSVAR_ID)
        .collect::<Vec<_>>();
    keys.sort_unstable();
    keys.dedup();
    if keys.is_empty() {
        return vec![vec![CLOCK_SYSVAR_ID]];
    }
    keys.chunks(99)
        .map(|chunk| {
            let mut batch = chunk.to_vec();
            batch.push(CLOCK_SYSVAR_ID);
            batch.sort_unstable();
            batch
        })
        .collect()
}

/// Prefer a live AccountStore bundle only when every route dependency has
/// delivered an actual accountNotification payload in the current WS epoch.
/// Subscription acknowledgements alone are not state observations. Use HTTP
/// for bootstrap, missing dependencies or recovery, without overwriting any
/// state already ahead of the RPC head.
fn fetch_validated_snapshot_view(
    urls: &[String],
    requested_keys: &[Pubkey],
    max_staleness_slots: u64,
    route_dependencies_fully_observed: bool,
    store: &AccountStore,
) -> Result<SnapshotView, Box<dyn Error>> {
    let selection_started = Instant::now();
    let providers = ordered_snapshot_providers(urls)
        .into_iter()
        .filter(|(_, url)| snapshot_provider_cooldown_remaining(url).is_none())
        .collect::<Vec<_>>();
    record_stage_sample("provider_selection_cpu", selection_started.elapsed());
    if providers.is_empty() {
        return Err("all HTTP snapshot providers are cooling down".into());
    }
    let mut failures = Vec::new();
    for (provider_index, url) in providers {
        // A WS update can land while an HTTP snapshot is in flight. If that
        // advances the account-store head, retry once against the new
        // minContextSlot instead of repeatedly accepting an immediately stale
        // processed snapshot from the same provider.
        for attempt in 0..2 {
            let observed_head = store.head_slot();
            // Ask RPC for a point-in-time view inside the same lag window
            // that validation permits; pinning to the live head itself can
            // starve quotes whenever WS advances during an HTTP round trip.
            let minimum_acceptable_slot = observed_head.saturating_sub(max_staleness_slots);
            let min_context_slot = (minimum_acceptable_slot > 0).then_some(minimum_acceptable_slot);
            match fetch_snapshot_view_with_min_context_slot(
                std::slice::from_ref(url),
                requested_keys,
                min_context_slot,
            ) {
                Ok(view) => {
                    let validation_started = Instant::now();
                    let validation = store.validate_rpc_snapshot_view_for_route(
                        &view,
                        max_staleness_slots,
                        route_dependencies_fully_observed,
                    );
                    record_stage_sample("snapshot_validation_cpu", validation_started.elapsed());
                    match validation {
                        Ok(()) => return Ok(view),
                        Err(error) => {
                            let latest_head = store.head_slot();
                            if attempt == 0 && latest_head > observed_head {
                                continue;
                            }
                            cool_down_snapshot_provider(url, Duration::from_secs(2));
                            failures.push(format!(
                                "provider #{} route snapshot rejected at min_context_slot={}: {error}",
                                provider_index + 1,
                                min_context_slot.unwrap_or_default()
                            ));
                            break;
                        }
                    }
                }
                Err(error) => {
                    failures.push(format!(
                        "provider #{} route snapshot fetch failed at min_context_slot={}: {error}",
                        provider_index + 1,
                        min_context_slot.unwrap_or_default()
                    ));
                    break;
                }
            }
        }
    }
    Err(format!(
        "no HTTP provider produced a fresh coherent route snapshot: {}",
        failures.join("; ")
    )
    .into())
}

/// Conservative static-key derivation for
/// [`AccountStore::bundle_live_with_static`] from data already present in
/// the store: an account is static only when its snapshot proves it is an
/// SPL Token / Token-2022 **mint** (token-program owner and the exact
/// 82-byte mint layout) and it is not the Clock sysvar.
///
/// Supervisor seam: the remaining immutable categories named in the locked
/// scope (`AmmConfig`, Kamino `LendingMarket`, venue `Global` config
/// accounts) are owned by the same programs as their dynamic pool/reserve
/// state, so they cannot be derived soundly from owner+length alone in this
/// generic snapshot layer. Classifying them here by guessing discriminators
/// would risk treating a mutable account as static. Until a venue-owned
/// discriminator registry supplies those classifications (owned by the
/// supervisor/caller, not this file), such accounts stay dynamic and keep
/// the strict live-notification requirement — safe, only slower.
fn static_keys_for_live_bundle(
    store: &AccountStore,
    requested_keys: &[Pubkey],
    clock_sysvar: &Pubkey,
) -> HashSet<Pubkey> {
    const SPL_TOKEN_PROGRAM_ID: Pubkey =
        Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
    const TOKEN_2022_PROGRAM_ID: Pubkey =
        Pubkey::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
    const SPL_MINT_LEN: usize = 82;
    requested_keys
        .iter()
        .copied()
        .filter(|key| *key != *clock_sysvar)
        .filter(|key| {
            store.get(key).is_some_and(|snapshot| {
                (snapshot.owner == SPL_TOKEN_PROGRAM_ID || snapshot.owner == TOKEN_2022_PROGRAM_ID)
                    && snapshot.data.len() == SPL_MINT_LEN
            })
        })
        .collect()
}

pub(super) fn live_or_rpc_snapshot_view(
    urls: &[String],
    requested_keys: &[Pubkey],
    optional_keys: &[Pubkey],
    max_staleness_slots: u64,
    store: &AccountStore,
    observed_ws_account_keys: &RwLock<HashSet<Pubkey>>,
) -> Result<SnapshotView, Box<dyn Error>> {
    let route_dependencies_fully_observed = {
        let observed = observed_ws_account_keys
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let fully_observed = !requested_keys.is_empty()
            && requested_keys.iter().all(|key| observed.contains(key))
            && store.contains_all_snapshots(requested_keys);
        let static_keys = static_keys_for_live_bundle(store, requested_keys, &CLOCK_SYSVAR_ID);
        if let Ok(view) = store.bundle_live_with_static(
            requested_keys,
            optional_keys,
            &CLOCK_SYSVAR_ID,
            &observed,
            &static_keys,
            max_staleness_slots,
        ) {
            return Ok(view);
        }
        fully_observed
    };

    // A live-feed fault is not a reason to quote from an unrelated HTTP
    // snapshot. The scanner control loop first restores a coherent Clock
    // watermark; quote workers then fetch a complete same-provider/same-slot
    // snapshot for each route and fail closed until watermark recovery succeeds.
    if store.is_uncertain() {
        let reason = store
            .uncertainty_reason()
            .unwrap_or_else(|| "unspecified live-feed fault".to_string());
        return Err(format!(
            "live account state is uncertain ({reason}); RPC recovery is required before quoting"
        )
        .into());
    }

    for attempt in 0..2 {
        let view = fetch_validated_snapshot_view(
            urls,
            requested_keys,
            max_staleness_slots,
            route_dependencies_fully_observed,
            store,
        )?;
        store.cache_snapshot_view(&view)?;
        // The WS head can advance after the provider-side validation but
        // before cache application completes. Re-read the watermark and make
        // one bounded retry pinned to that newer minContextSlot; never relax
        // per-account freshness to force a quote through.
        let validation_started = Instant::now();
        let validation_result = store.validate_rpc_snapshot_view_for_route(
            &view,
            max_staleness_slots,
            route_dependencies_fully_observed,
        );
        record_stage_sample("snapshot_validation_cpu", validation_started.elapsed());
        match validation_result {
            Ok(()) => return Ok(view),
            Err(_error)
                if should_retry_snapshot_after_head_advance(
                    attempt,
                    view.clock.slot.0,
                    store.head_slot(),
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err("route snapshot remained stale after one minContextSlot retry".into())
}

/// Decide whether fetched batches form one coherent view. The view slot is
/// the maximum batch slot. A batch below the view slot is coherent only when
/// it was re-fetched at or after the view slot and every non-Clock account
/// was byte-identical, which proves its state did not change across the view
/// slot. `proven_until` is 0 when no such proof exists.
fn coherent_view_slot(batches: &[(u64, u64)]) -> Option<u64> {
    let view_slot = batches.iter().map(|(slot, _)| *slot).max()?;
    batches
        .iter()
        .all(|(slot, proven_until)| *slot == view_slot || *proven_until >= view_slot)
        .then_some(view_slot)
}

/// Byte-equality of two fetches of the same batch, ignoring the Clock sysvar
/// (its slot/timestamp legitimately differs between fetches). Presence,
/// owner, lamports, data and executable flag must all match.
fn snapshot_batch_accounts_equal(
    keys: &[Pubkey],
    before: &[Option<solana_sdk::account::Account>],
    after: &[Option<solana_sdk::account::Account>],
) -> bool {
    if keys.len() != before.len() || keys.len() != after.len() {
        return false;
    }
    keys.iter().zip(before).zip(after).all(|((key, old), new)| {
        if *key == CLOCK_SYSVAR_ID {
            return true;
        }
        match (old, new) {
            (None, None) => true,
            (Some(old), Some(new)) => {
                old.owner == new.owner
                    && old.lamports == new.lamports
                    && old.data == new.data
                    && old.executable == new.executable
            }
            _ => false,
        }
    })
}

static SNAPSHOT_PROVIDER_CURSOR: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Rotate healthy *fallback* providers by an atomic cursor so concurrent
/// quote workers spread load across fallback HTTP RPCs while keeping each
/// individual snapshot strictly same-provider. The head provider is never
/// rotated away: `ordered_snapshot_providers` pins the configured primary
/// (aligned with the primary WS feed) first, and rotating it out would let
/// HTTP snapshots lag/appoint a different provider's slot context than the
/// WS updates they must cover. Only the tail (latency-ordered fallbacks)
/// rotates.
fn rotate_providers(providers: Vec<(usize, &String)>) -> Vec<(usize, &String)> {
    let len = providers.len();
    if len <= 2 {
        return providers;
    }
    let tail_len = len - 1;
    let start =
        SNAPSHOT_PROVIDER_CURSOR.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % tail_len;
    let mut rotated = providers;
    rotated[1..].rotate_left(start);
    rotated
}

pub(super) fn fetch_snapshot_view(
    urls: &[String],
    requested_keys: &[Pubkey],
) -> Result<SnapshotView, Box<dyn Error>> {
    fetch_snapshot_view_with_min_context_slot(urls, requested_keys, None)
}

fn fetch_snapshot_view_with_min_context_slot(
    urls: &[String],
    requested_keys: &[Pubkey],
    min_context_slot: Option<u64>,
) -> Result<SnapshotView, Box<dyn Error>> {
    // Each getMultipleAccounts request is <=100 accounts (including Clock).
    // Requests are issued concurrently. Waves can straddle a slot boundary,
    // so batches below the anchor slot are re-fetched and join the view
    // only when byte-identical at or after the anchor (see
    // `coherent_view_slot`); otherwise the attempt is retried, never merged
    // on trust.
    let batches = snapshot_batches(requested_keys);
    let mut failures = Vec::new();
    let mut providers = rotate_providers(
        ordered_snapshot_providers(urls)
            .into_iter()
            .filter(|(_, url)| {
                !arb_provider::capabilities::is_ws_only_endpoint(url)
                    && snapshot_provider_cooldown_remaining(url).is_none()
            })
            .collect::<Vec<_>>(),
    );
    if providers.is_empty() {
        // Bounded single wait: when every provider is cooling down but the
        // shortest cooldown expires within the inline quota-wait cap, sleep
        // until it lapses (plus a small settle) and retry discovery once,
        // instead of failing the route outright. Longer cooldowns keep the
        // fail-fast rejection (route is retried on a later pass).
        let shortest = min_snapshot_cooldown_remaining(urls)
            .filter(|wait| *wait <= Duration::from_millis(QUOTA_WAIT_CAP_MS));
        if let Some(wait) = shortest {
            std::thread::sleep(wait + Duration::from_millis(10));
            providers = rotate_providers(
                ordered_snapshot_providers(urls)
                    .into_iter()
                    .filter(|(_, url)| {
                        !arb_provider::capabilities::is_ws_only_endpoint(url)
                            && snapshot_provider_cooldown_remaining(url).is_none()
                    })
                    .collect::<Vec<_>>(),
            );
        }
    }
    if providers.is_empty() {
        return Err("all configured HTTP snapshot providers are cooling down after rate-limit or access-denied responses".into());
    }
    let max_failures_before_cooldown = std::env::var("RPC_MAX_FAILURES_BEFORE_COOLDOWN")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(3)
        .clamp(1, 10);
    let mut quota_waits = Vec::<(usize, &String, u64)>::new();
    for pass in 0..2 {
        let round_providers: Vec<(usize, &String)> = if pass == 0 {
            providers.clone()
        } else {
            if quota_waits.is_empty() {
                break;
            }
            let min_wait_ms = quota_waits
                .iter()
                .map(|(_, _, w)| quota_wait_capped_ms(*w))
                .min()
                .unwrap_or(0);
            if min_wait_ms > 0 {
                std::thread::sleep(Duration::from_millis(min_wait_ms));
            }
            quota_waits
                .drain(..)
                .map(|(idx, url, _)| (idx, url))
                .collect()
        };
        for (provider_index, url) in round_providers {
            let provider_started_at = Instant::now();
            let max_attempts = configured_snapshot_attempts_per_provider();
            let mut provider_succeeded = false;
            for attempt in 0..max_attempts {
                if let Err(wait_ms) =
                    try_reserve_snapshot_quota(url, "getMultipleAccounts", batches.len() as u64)
                {
                    if pass == 0 && quota_wait_within_cap(wait_ms) {
                        quota_waits.push((provider_index, url, wait_ms));
                        break;
                    }
                    if quota_wait_within_cap(wait_ms) {
                        std::thread::sleep(Duration::from_millis(wait_ms));
                        if try_reserve_snapshot_quota(
                            url,
                            "getMultipleAccounts",
                            batches.len() as u64,
                        )
                        .is_err()
                        {
                            failures.push(format!(
                                "provider #{} local quota bucket busy (retry_after={}ms)",
                                provider_index + 1,
                                wait_ms
                            ));
                            break;
                        }
                    } else {
                        failures.push(format!(
                            "provider #{} local quota exhausted (retry_after={}ms)",
                            provider_index + 1,
                            wait_ms
                        ));
                        break;
                    }
                }
                let batch_fetch_started = Instant::now();
                let responses = if batches.len() == 1 {
                    let batch = batches[0].clone();
                    execute_singleflight_batch(url, &batch, min_context_slot)
                        .map(|response| vec![(batch, response)])
                } else {
                    std::thread::scope(|scope| {
                        let mut all_responses = Vec::with_capacity(batches.len());
                        for wave in batches.chunks(configured_snapshot_parallelism()) {
                            let handles = wave
                                .iter()
                                .map(|batch| {
                                    let batch = batch.clone();
                                    let url = url.clone();
                                    scope.spawn(move || {
                                        execute_singleflight_batch(&url, &batch, min_context_slot)
                                            .map(|response| (batch, response))
                                    })
                                })
                                .collect::<Vec<_>>();
                            let wave_responses = handles
                                .into_iter()
                                .map(|handle| {
                                    handle
                                        .join()
                                        .map_err(|_| "snapshot batch worker panicked".to_string())?
                                })
                                .collect::<Result<Vec<_>, String>>()?;
                            all_responses.extend(wave_responses);
                        }
                        Ok::<_, String>(all_responses)
                    })
                };

                let mut responses = match responses {
                    Ok(responses) => responses,
                    Err(error) => {
                        let failure_class = classify_snapshot_rpc_failure(&error);
                        let safe_error = redact_snapshot_error(&error, url);
                        failures.push(format!(
                            "provider #{} attempt {} class={failure_class:?}: {safe_error}",
                            provider_index + 1,
                            attempt + 1
                        ));
                        match failure_class {
                            SnapshotRpcFailureClass::RateLimited => {
                                // Do not retry the same throttled endpoint in one quote wave.
                                cool_down_snapshot_provider(url, Duration::from_secs(30));
                                break;
                            }
                            SnapshotRpcFailureClass::Forbidden => {
                                // 403 is an auth/permission/configuration failure.
                                cool_down_snapshot_provider(url, Duration::from_secs(300));
                                break;
                            }
                            SnapshotRpcFailureClass::UnsupportedRequest => {
                                // Invalid params / unsupported encoding is deterministic for
                                // this request shape; retrying the same provider cannot help.
                                break;
                            }
                            SnapshotRpcFailureClass::Transient => {
                                let consecutive = record_snapshot_transient_failure(url);
                                if attempt + 1 < max_attempts {
                                    let delay = arb_provider::quota::backoff_delay(
                                        attempt,
                                        Duration::from_millis(150),
                                        Duration::from_millis(1_500),
                                        snapshot_endpoint_salt(url),
                                    );
                                    std::thread::sleep(delay);
                                } else if consecutive >= max_failures_before_cooldown {
                                    cool_down_snapshot_provider(url, Duration::from_secs(5));
                                }
                                continue;
                            }
                        }
                    }
                };
                record_stage_sample("account_batch_fetch_rpc", batch_fetch_started.elapsed());
                if responses.is_empty() {
                    failures.push(format!(
                        "provider #{} returned no snapshot batches",
                        provider_index + 1
                    ));
                    continue;
                }
                // Batches issued in waves can straddle a slot boundary even
                // when concurrent: the RPC context slot is where each
                // request executed. Re-fetch every batch below the anchor
                // (maximum) slot; a batch joins the view at the anchor slot
                // only if the re-fetch happened at or after the anchor and
                // all non-Clock accounts were byte-identical, proving they
                // did not change across the anchor slot. Anything else is
                // rejected and retried, never merged on trust.
                let mut proven_until = vec![0u64; responses.len()];
                let mut context_slot: Option<u64> = None;
                let mut refetch_failed = false;
                for _round in 0..=2 {
                    let pairs: Vec<(u64, u64)> = responses
                        .iter()
                        .enumerate()
                        .map(|(index, (_, response))| (response.context.slot, proven_until[index]))
                        .collect();
                    if let Some(slot) = coherent_view_slot(&pairs) {
                        context_slot = Some(slot);
                        break;
                    }
                    let anchor_slot = pairs.iter().map(|(slot, _)| *slot).max().unwrap_or(0);
                    let stale_indices: Vec<usize> = responses
                        .iter()
                        .enumerate()
                        .filter(|(index, (_, response))| {
                            response.context.slot < anchor_slot
                                && proven_until[*index] < anchor_slot
                        })
                        .map(|(index, _)| index)
                        .collect();
                    if stale_indices.is_empty() {
                        break;
                    }
                    let stale_batches: Vec<Vec<Pubkey>> = stale_indices
                        .iter()
                        .map(|&index| responses[index].0.clone())
                        .collect();
                    let refetch_min_context_slot = Some(anchor_slot);
                    let refetched = std::thread::scope(|scope| {
                        let mut all_refetched = Vec::with_capacity(stale_batches.len());
                        for wave in stale_batches.chunks(configured_snapshot_parallelism()) {
                            let handles = wave
                                .iter()
                                .map(|batch| {
                                    let batch = batch.clone();
                                    let url = url.clone();
                                    scope.spawn(move || {
                                        execute_singleflight_batch(
                                            &url,
                                            &batch,
                                            refetch_min_context_slot,
                                        )
                                        .map(|response| (batch, response))
                                    })
                                })
                                .collect::<Vec<_>>();
                            let wave_refetched = handles
                                .into_iter()
                                .map(|handle| {
                                    handle
                                        .join()
                                        .map_err(|_| "snapshot batch worker panicked".to_string())?
                                })
                                .collect::<Result<Vec<_>, String>>()?;
                            all_refetched.extend(wave_refetched);
                        }
                        Ok::<_, String>(all_refetched)
                    });
                    match refetched {
                        Err(error) => {
                            failures.push(format!(
                                "provider #{} attempt {} mixed-slot re-fetch failed: {}",
                                provider_index + 1,
                                attempt + 1,
                                redact_snapshot_error(&error, url)
                            ));
                            refetch_failed = true;
                            break;
                        }
                        Ok(refetched) => {
                            for (position, &index) in stale_indices.iter().enumerate() {
                                let Some((_, new_response)) = refetched.get(position) else {
                                    refetch_failed = true;
                                    break;
                                };
                                let equal = snapshot_batch_accounts_equal(
                                    &responses[index].0,
                                    &responses[index].1.value,
                                    &new_response.value,
                                );
                                if !equal {
                                    SNAPSHOT_KEY_COALESCER
                                        .get_or_init(Default::default)
                                        .record_revision_mismatch();
                                }
                                let new_slot = new_response.context.slot;
                                proven_until[index] = if equal && new_slot >= anchor_slot {
                                    new_slot
                                } else {
                                    0
                                };
                                responses[index].1 = new_response.clone();
                            }
                            if refetch_failed {
                                break;
                            }
                        }
                    }
                }
                if refetch_failed {
                    continue;
                }
                let Some(context_slot) = context_slot else {
                    failures.push(format!(
                        "provider #{} attempt {} returned mixed context slots across {} account batches after bounded re-fetch",
                        provider_index + 1,
                        attempt + 1,
                        responses.len()
                    ));
                    continue;
                };

                let assembly_started = Instant::now();
                let mut clock_context: Option<ClockContext> = None;
                let mut entries = HashMap::new();
                let received_at_ns = now_unix_ns();
                let provider = ProviderId::new("scanner-http-snapshot");
                let mut invalid_batch = None;
                for (batch, response) in responses {
                    let batch_slot = response.context.slot;
                    if response.value.len() != batch.len() {
                        invalid_batch =
                            Some("RPC returned an unexpected account count".to_string());
                        break;
                    }
                    let Some(clock_index) = batch.iter().position(|key| *key == CLOCK_SYSVAR_ID)
                    else {
                        invalid_batch =
                            Some("snapshot batch omitted the Clock sysvar key".to_string());
                        break;
                    };
                    let Some(clock_account) = response.value[clock_index].as_ref() else {
                        invalid_batch = Some("RPC omitted the Clock sysvar account".to_string());
                        break;
                    };
                    if clock_account.data.len() < 40 {
                        invalid_batch = Some("RPC returned a truncated Clock sysvar".to_string());
                        break;
                    }
                    let epoch = u64::from_le_bytes(clock_account.data[16..24].try_into()?);
                    let unix_timestamp = i64::from_le_bytes(clock_account.data[32..40].try_into()?);
                    let current_clock = ClockContext {
                        slot: Slot(context_slot),
                        epoch,
                        unix_timestamp,
                    };
                    // Only batches executed at the view slot vote on the
                    // Clock; a proven batch below the view slot legitimately
                    // carries an older Clock.
                    if batch_slot == context_slot {
                        if clock_context.is_some_and(|clock| clock != current_clock) {
                            invalid_batch = Some(
                                "Clock sysvar differed between same-slot account batches"
                                    .to_string(),
                            );
                            break;
                        }
                        clock_context = Some(current_clock);
                    }

                    for (key, account) in batch.into_iter().zip(response.value) {
                        if key == CLOCK_SYSVAR_ID && batch_slot != context_slot {
                            continue;
                        }
                        if let Some(account) = account {
                            entries.insert(
                                key,
                                AccountSnapshot {
                                    pubkey: key,
                                    owner: account.owner,
                                    data: account.data.into(),
                                    slot: Slot(context_slot),
                                    write_version: WriteVersion(0),
                                    provider: provider.clone(),
                                    received_at_ns,
                                },
                            );
                        }
                    }
                }
                if let Some(error) = invalid_batch {
                    failures.push(format!(
                        "provider #{} attempt {}: {error}",
                        provider_index + 1,
                        attempt + 1
                    ));
                    continue;
                }
                let Some(clock) = clock_context else {
                    failures.push(format!(
                        "provider #{} did not yield a Clock context",
                        provider_index + 1
                    ));
                    continue;
                };
                record_stage_sample("snapshot_assembly_cpu", assembly_started.elapsed());
                record_stage_sample("provider_attempt_total_rpc", provider_started_at.elapsed());
                reset_snapshot_failures(url);
                record_snapshot_provider_latency(url, provider_started_at.elapsed(), true);
                provider_succeeded = true;
                let _ = provider_succeeded;
                return Ok(SnapshotView::new(clock, entries));
            }
            if !provider_succeeded && !quota_waits.iter().any(|(_, u, _)| *u == url) {
                record_snapshot_provider_latency(url, provider_started_at.elapsed(), false);
            }
        }
    }
    Err(format!(
        "coherent same-slot route snapshot failed: {}",
        failures.join(" | ")
    )
    .into())
}

/// RPC clients can rewrite a configured URL before it appears in the error
/// text, for example by inserting `/` before `?`. Exact replacement is not
/// enough: strip every URL so query-string API keys cannot reach logs.
pub(super) fn redact_snapshot_error(error: &str, configured_url: &str) -> String {
    let safe = if configured_url.is_empty() {
        error.to_string()
    } else {
        error.replace(configured_url, "<redacted-rpc-endpoint>")
    };
    redact_urls_in_text(&safe)
}

fn redact_urls_in_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = ["https://", "http://", "wss://", "ws://"]
        .iter()
        .filter_map(|scheme| rest.find(scheme))
        .min()
    {
        output.push_str(&rest[..start]);
        output.push_str("<redacted-rpc-endpoint>");
        let after = &rest[start..];
        let end = after
            .char_indices()
            .find(|(_, character)| {
                character.is_whitespace() || matches!(character, ',' | ';' | ')' | ']' | '}' | '|')
            })
            .map(|(index, _)| index)
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    output.push_str(rest);
    output
}

pub(super) fn merge_discovered_keys(
    base: &[Pubkey],
    a: &DiscoveredKeys,
    b: &DiscoveredKeys,
    flash: &[Pubkey],
) -> Vec<Pubkey> {
    let mut keys = base.to_vec();
    keys.extend(a.required.iter().chain(a.optional.iter()).copied());
    keys.extend(b.required.iter().chain(b.optional.iter()).copied());
    keys.extend(flash.iter().copied());
    keys.push(CLOCK_SYSVAR_ID);
    keys.sort_unstable();
    keys.dedup();
    keys
}

pub(super) fn ensure_pool_unchanged(
    before: &SnapshotView,
    after: &SnapshotView,
    pool: &Pubkey,
) -> Result<(), Box<dyn Error>> {
    let before_digest = before.get(pool).map(AccountSnapshot::data_digest);
    let after_digest = after.get(pool).map(AccountSnapshot::data_digest);
    if before_digest.is_none() || before_digest != after_digest {
        // Typed retryable state error (matched by `is_retryable_route_error`
        // via `ArbError::State`) carrying the `DRIFT_ERROR_PREFIX` tag so
        // the classifier also recognizes it after any string re-boxing.
        return Err(Box::new(arb_errors::ArbError::State(
            arb_errors::StateError::Incoherent(format!(
                "{DRIFT_ERROR_PREFIX} pool {pool} changed while discovering its quote account set; retry on the next WebSocket update"
            )),
        )));
    }
    Ok(())
}

#[cfg(test)]
mod snapshot_coherence_tests {
    use super::{coherent_view_slot, snapshot_batch_accounts_equal};
    use solana_pubkey::Pubkey;
    use solana_sdk::account::Account;

    fn account(lamports: u64, data: &[u8]) -> Account {
        Account {
            lamports,
            data: data.to_vec(),
            owner: Pubkey::new_unique(),
            executable: false,
            rent_epoch: 0,
        }
    }

    #[test]
    fn same_slot_batches_are_coherent_at_that_slot() {
        assert_eq!(coherent_view_slot(&[(100, 0), (100, 0)]), Some(100));
        assert_eq!(coherent_view_slot(&[(100, 0)]), Some(100));
        assert_eq!(coherent_view_slot(&[]), None);
    }

    #[test]
    fn mixed_slots_without_proof_are_incoherent() {
        assert_eq!(coherent_view_slot(&[(100, 0), (99, 0)]), None);
        // Proof older than the anchor slot does not cover the view slot.
        assert_eq!(coherent_view_slot(&[(100, 0), (99, 99)]), None);
    }

    #[test]
    fn byte_identical_refetch_at_or_after_anchor_proves_coherence() {
        assert_eq!(coherent_view_slot(&[(100, 0), (99, 100)]), Some(100));
        assert_eq!(coherent_view_slot(&[(100, 0), (99, 105)]), Some(100));
    }

    #[test]
    fn batch_equality_ignores_clock_but_detects_any_account_change() {
        let clock = solana_sdk::sysvar::clock::ID;
        let pool = Pubkey::new_unique();
        let keys = vec![clock, pool];
        let before = vec![Some(account(1, &[9, 9])), Some(account(50, &[1, 2]))];
        // Clock bytes changed across slots; pool is identical.
        let after = vec![Some(account(1, &[8, 8, 8])), Some(account(50, &[1, 2]))];
        // Owner differs per account() call, so rebuild with a fixed owner.
        let owner = before[1].as_ref().expect("present").owner;
        let mut after = after;
        after[1].as_mut().expect("present").owner = owner;
        assert!(snapshot_batch_accounts_equal(&keys, &before, &after));

        let changed_data = vec![
            after[0].clone(),
            Some(Account {
                data: vec![1, 3],
                ..after[1].as_ref().expect("present").clone()
            }),
        ];
        assert!(!snapshot_batch_accounts_equal(
            &keys,
            &before,
            &changed_data
        ));

        let changed_lamports = vec![
            after[0].clone(),
            Some(Account {
                lamports: 51,
                ..after[1].as_ref().expect("present").clone()
            }),
        ];
        assert!(!snapshot_batch_accounts_equal(
            &keys,
            &before,
            &changed_lamports
        ));

        let missing = vec![after[0].clone(), None];
        assert!(!snapshot_batch_accounts_equal(&keys, &before, &missing));
        assert!(!snapshot_batch_accounts_equal(&keys, &before, &after[..1]));
    }
}

#[cfg(test)]
mod rpc_client_cache_tests {
    use super::shared_rpc_client;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn http_clients_are_reused_per_endpoint_and_timeout_policy() {
        let endpoint = "http://127.0.0.1:18899";
        let first = shared_rpc_client(endpoint, Duration::from_secs(12));
        let second = shared_rpc_client(endpoint, Duration::from_secs(12));
        let priority_fee = shared_rpc_client(endpoint, Duration::from_secs(4));

        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &priority_fee));
    }

    #[test]
    fn snapshot_provider_order_keeps_primary_then_sorts_measured_fallbacks() {
        let primary = "http://snapshot-primary.invalid".to_string();
        let slow = "http://snapshot-slow-fallback.invalid".to_string();
        let fast = "http://snapshot-fast-fallback.invalid".to_string();
        let unknown = "http://snapshot-unknown-fallback.invalid".to_string();
        super::record_snapshot_provider_latency(&primary, Duration::from_millis(900), true);
        super::record_snapshot_provider_latency(&slow, Duration::from_millis(800), true);
        super::record_snapshot_provider_latency(&fast, Duration::from_millis(40), true);
        let urls = [primary.clone(), slow.clone(), unknown.clone(), fast.clone()];
        let ordered = super::ordered_snapshot_providers(&urls);
        assert_eq!(ordered[0].1, &primary);
        assert_eq!(ordered[1].1, &fast);
        assert_eq!(ordered[2].1, &slow);
        assert_eq!(ordered[3].1, &unknown);
    }

    #[test]
    fn min_snapshot_cooldown_reports_shortest_cooling_provider() {
        let cooling = "http://cooling-provider.invalid".to_string();
        let healthy = "http://healthy-provider.invalid".to_string();
        let healthy_only = vec![healthy.clone()];
        assert_eq!(super::min_snapshot_cooldown_remaining(&healthy_only), None);
        super::cool_down_snapshot_provider(&cooling, std::time::Duration::from_secs(30));
        let both = vec![healthy, cooling];
        let shortest = super::min_snapshot_cooldown_remaining(&both);
        let remaining = shortest.expect("cooling provider must report a remaining cooldown");
        assert!(
            remaining > std::time::Duration::ZERO
                && remaining <= std::time::Duration::from_secs(30),
            "remaining={remaining:?}"
        );
    }

    #[test]
    fn rotate_providers_spreads_load_while_keeping_every_endpoint() {
        let a = "http://provider-a.invalid".to_string();
        let b = "http://provider-b.invalid".to_string();
        let c = "http://provider-c.invalid".to_string();
        // Regression: the ordered head (configured primary, WS-aligned) must
        // stay first across rotations; only fallbacks may rotate.
        for _ in 0..8 {
            let rotated = super::rotate_providers(vec![(0, &a), (1, &b), (2, &c)]);
            assert_eq!(rotated.len(), 3);
            assert_eq!(rotated[0].1, &a, "primary must remain first");
            assert_ne!(rotated[1].1, rotated[2].1);
        }
        // Two providers: head pinned, single fallback has nothing to rotate.
        let pair = super::rotate_providers(vec![(0, &a), (1, &b)]);
        assert_eq!(pair[0].1, &a);
        assert_eq!(pair[1].1, &b);
    }

    #[test]
    fn snapshot_errors_redact_rewritten_rpc_urls_and_query_keys() {
        let configured = "https://rpc.example?api_key=super-secret";
        let error = "error sending request for url (https://rpc.example/?api_key=super-secret)";
        let redacted = super::redact_snapshot_error(error, configured);
        assert!(redacted.contains("<redacted-rpc-endpoint>"));
        assert!(!redacted.contains("super-secret"));
        assert!(!redacted.contains("rpc.example"));
    }

    #[test]
    fn snapshot_rpc_failures_distinguish_rate_limit_access_denial_unsupported_and_transient_errors()
    {
        use super::{classify_snapshot_rpc_failure, SnapshotRpcFailureClass};

        assert_eq!(
            classify_snapshot_rpc_failure("HTTP 429 Too Many Requests"),
            SnapshotRpcFailureClass::RateLimited
        );
        assert_eq!(
            classify_snapshot_rpc_failure("HTTP 403 Forbidden"),
            SnapshotRpcFailureClass::Forbidden
        );
        assert_eq!(
            classify_snapshot_rpc_failure("RPC response error -32602: unsupported encoding"),
            SnapshotRpcFailureClass::UnsupportedRequest
        );
        assert_eq!(
            classify_snapshot_rpc_failure("connection timed out"),
            SnapshotRpcFailureClass::Transient
        );
    }

    #[test]
    fn rate_limited_snapshot_provider_is_temporarily_cooled_down() {
        let endpoint = "https://snapshot-rate-limited.invalid";
        super::cool_down_snapshot_provider(endpoint, Duration::from_secs(30));
        assert!(super::snapshot_provider_cooldown_remaining(endpoint)
            .is_some_and(|remaining| remaining >= Duration::from_secs(29)));
    }

    #[test]
    fn snapshot_batch_parallelism_is_bounded_and_configurable() {
        assert_eq!(super::snapshot_parallelism_from_value(None), 4);
        assert_eq!(super::snapshot_parallelism_from_value(Some("1")), 1);
        assert_eq!(super::snapshot_parallelism_from_value(Some("99")), 8);
        assert_eq!(super::snapshot_parallelism_from_value(Some("0")), 1);
        assert_eq!(super::snapshot_parallelism_from_value(Some("invalid")), 4);
    }

    #[test]
    fn snapshot_timeout_and_provider_attempts_are_bounded() {
        assert_eq!(super::snapshot_timeout_ms_from_value(None), 4_000);
        assert_eq!(super::snapshot_timeout_ms_from_value(Some("500")), 1_000);
        assert_eq!(super::snapshot_timeout_ms_from_value(Some("99999")), 15_000);
        assert_eq!(
            super::snapshot_timeout_ms_from_value(Some("invalid")),
            4_000
        );
        assert_eq!(super::snapshot_attempts_from_value(None), 2);
        assert_eq!(super::snapshot_attempts_from_value(Some("1")), 1);
        assert_eq!(super::snapshot_attempts_from_value(Some("99")), 3);
        assert_eq!(super::snapshot_attempts_from_value(Some("0")), 1);
        assert_eq!(super::snapshot_attempts_from_value(Some("invalid")), 2);
    }
}

#[cfg(test)]
mod shared_rpc_client_cache_eviction_tests {
    use super::{shared_rpc_client, RpcClientCacheKey, SharedRpcClientCache};
    use solana_client::rpc_client::RpcClient;
    use std::time::Duration;

    fn key(url: &str) -> RpcClientCacheKey {
        (url.to_owned(), 1_000_000_000u64)
    }

    fn client(url: &str) -> std::sync::Arc<RpcClient> {
        shared_rpc_client(url, Duration::from_secs(12))
    }

    #[test]
    fn cache_capacity_evicts_only_the_oldest_entry() {
        let mut cache = SharedRpcClientCache::default();
        let capacity = 2usize;
        let first = key("http://127.0.0.1:1");
        let second = key("http://127.0.0.1:2");
        let third = key("http://127.0.0.1:3");

        cache.insert(first.clone(), client("http://127.0.0.1:1"), capacity);
        cache.insert(second.clone(), client("http://127.0.0.1:2"), capacity);
        cache.insert(third.clone(), client("http://127.0.0.1:3"), capacity);

        assert!(cache.get(&first).is_none());
        assert!(cache.get(&second).is_some());
        assert!(cache.get(&third).is_some());
    }

    #[test]
    fn updating_an_existing_key_does_not_duplicate_fifo_nodes() {
        let mut cache = SharedRpcClientCache::default();
        let capacity = 2usize;
        let first = key("http://127.0.0.1:1");
        let second = key("http://127.0.0.1:2");
        let third = key("http://127.0.0.1:3");

        cache.insert(first.clone(), client("http://127.0.0.1:1"), capacity);
        cache.insert(second.clone(), client("http://127.0.0.1:2"), capacity);
        // Updating an existing key refreshes its entry without moving it
        // to the back of the FIFO order.
        cache.insert(first.clone(), client("http://127.0.0.1:1"), capacity);
        // The next insert evicts the oldest node (first), not the refreshed one.
        cache.insert(third.clone(), client("http://127.0.0.1:3"), capacity);

        assert!(cache.get(&first).is_none());
        assert!(cache.get(&second).is_some());
        assert!(cache.get(&third).is_some());
        assert_eq!(cache.insertion_order.len(), 2);
    }
}

#[cfg(test)]
mod recovery_anchor_tests {
    use super::{recovery_anchor_keys, static_keys_for_live_bundle};
    use arb_ingestion::AccountUpdate;
    use arb_state::AccountStore;
    use arb_types::{ProviderId, UnixTimestampNs};
    use solana_pubkey::Pubkey;
    use solana_sdk::sysvar::clock::ID as CLOCK_SYSVAR_ID;
    use std::sync::Arc;

    #[test]
    fn recovery_anchor_uses_only_the_clock_sysvar() {
        let requested = [Pubkey::new_unique(), Pubkey::new_unique()];
        assert_eq!(
            recovery_anchor_keys(&requested).expect("tracked route accounts"),
            vec![CLOCK_SYSVAR_ID]
        );
    }

    #[test]
    fn recovery_anchor_rejects_an_empty_tracked_account_set() {
        assert!(recovery_anchor_keys(&[]).is_err());
    }

    #[test]
    fn static_key_derivation_accepts_only_82byte_token_mints() {
        const SPL_TOKEN_PROGRAM_ID: Pubkey =
            Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
        let store = AccountStore::new();
        let mint = Pubkey::new_unique();
        let token_account = Pubkey::new_unique();
        let clock_like = Pubkey::new_unique();
        let apply = |key: Pubkey, owner: Pubkey, len: usize| {
            store
                .apply(AccountUpdate {
                    pubkey: key,
                    owner,
                    data: Arc::from(vec![0u8; len].into_boxed_slice()),
                    slot: 10,
                    write_version: 1,
                    provider: ProviderId::new("ws-test"),
                    received_at_ns: UnixTimestampNs(0),
                })
                .unwrap();
        };
        apply(mint, SPL_TOKEN_PROGRAM_ID, 82);
        // A 165-byte token *account* (vault-like) is dynamic, not a mint.
        apply(token_account, SPL_TOKEN_PROGRAM_ID, 165);
        // Even a mint-shaped Clock key is never classified static.
        apply(clock_like, SPL_TOKEN_PROGRAM_ID, 82);

        let requested = [mint, token_account, clock_like];
        assert_eq!(
            static_keys_for_live_bundle(&store, &requested, &clock_like),
            std::collections::HashSet::from([mint])
        );
    }
}

#[cfg(test)]
mod drift_and_quota_cap_tests {
    use super::*;

    fn view_with_pool(pool: Pubkey, data: Vec<u8>, slot: u64) -> SnapshotView {
        SnapshotView::new(
            ClockContext {
                slot: Slot(slot),
                epoch: 1,
                unix_timestamp: 2,
            },
            HashMap::from([(
                pool,
                AccountSnapshot {
                    pubkey: pool,
                    owner: Pubkey::new_unique(),
                    data: Arc::from(data),
                    slot: Slot(slot),
                    write_version: WriteVersion(0),
                    provider: ProviderId::new("test"),
                    received_at_ns: arb_types::UnixTimestampNs(1),
                },
            )]),
        )
    }

    #[test]
    fn pool_drift_error_is_typed_state_error_with_drift_prefix() {
        let pool = Pubkey::new_unique();
        let before = view_with_pool(pool, vec![1, 2, 3], 1);
        let after = view_with_pool(pool, vec![9, 9, 9], 2);
        let error = ensure_pool_unchanged(&before, &after, &pool).expect_err("drift");
        let text = error.to_string();
        assert!(
            text.contains(DRIFT_ERROR_PREFIX),
            "drift prefix missing from: {text}"
        );
        assert!(text.contains("changed while discovering its quote account set"));
        assert!(
            matches!(
                error.downcast_ref::<arb_errors::ArbError>(),
                Some(arb_errors::ArbError::State(
                    arb_errors::StateError::Incoherent(_)
                ))
            ),
            "drift error must be a typed ArbError::State, got: {text}"
        );
    }

    #[test]
    fn unchanged_pool_passes_drift_check() {
        let pool = Pubkey::new_unique();
        let before = view_with_pool(pool, vec![1, 2, 3], 1);
        let after = view_with_pool(pool, vec![1, 2, 3], 2);
        assert!(ensure_pool_unchanged(&before, &after, &pool).is_ok());
    }

    #[test]
    fn snapshot_rpc_config_pins_the_requested_minimum_context_slot() {
        let config = snapshot_rpc_account_info_config(Some(42));
        assert_eq!(config.min_context_slot, Some(42));
        assert_eq!(
            config.encoding,
            Some(solana_account_decoder_client_types::UiAccountEncoding::Base64)
        );
        assert_eq!(config.commitment, Some(CommitmentConfig::processed()));

        let unpinned = snapshot_rpc_account_info_config(None);
        assert_eq!(unpinned.min_context_slot, None);
        assert_eq!(
            unpinned.encoding,
            Some(solana_account_decoder_client_types::UiAccountEncoding::Base64)
        );
        assert_eq!(unpinned.commitment, Some(CommitmentConfig::processed()));
    }

    #[test]
    fn route_snapshot_retries_only_when_the_live_head_advanced() {
        assert!(should_retry_snapshot_after_head_advance(0, 100, 101));
        assert!(!should_retry_snapshot_after_head_advance(1, 100, 101));
        assert!(!should_retry_snapshot_after_head_advance(0, 100, 100));
        assert!(!should_retry_snapshot_after_head_advance(0, 101, 100));
    }

    #[test]
    fn quota_wait_cap_honors_retry_after_up_to_5000ms_only() {
        assert_eq!(QUOTA_WAIT_CAP_MS, 5_000);
        assert!(quota_wait_within_cap(0));
        assert!(quota_wait_within_cap(1_500));
        assert!(quota_wait_within_cap(5_000));
        assert!(!quota_wait_within_cap(5_001));
        assert_eq!(quota_wait_capped_ms(1_500), 1_500);
        assert_eq!(quota_wait_capped_ms(9_999), 5_000);
    }

    #[test]
    fn singleflight_deduplicates_concurrent_identical_batches_without_temporal_caching() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Barrier;

        let coordinator = Arc::new(SingleflightCoordinator::<u64>::default());
        let transport_calls = Arc::new(AtomicUsize::new(0));
        let key: SingleflightBatchKey = (
            "https://rpc.example".to_string(),
            vec![CLOCK_SYSVAR_ID, Pubkey::new_unique()],
            Some(100),
        );

        let barrier = Arc::new(Barrier::new(2));
        let leader_started = Arc::new(Barrier::new(2));
        let c1 = Arc::clone(&coordinator);
        let t1 = Arc::clone(&transport_calls);
        let k1 = key.clone();
        let b1 = Arc::clone(&barrier);
        let l1 = Arc::clone(&leader_started);
        let h1 = std::thread::spawn(move || {
            c1.execute(k1, || {
                l1.wait();
                b1.wait();
                Ok(t1.fetch_add(1, Ordering::SeqCst) as u64 + 10)
            })
        });

        // Wait until leader has registered its in-flight slot, then issue a
        // concurrent identical request and release the leader.
        leader_started.wait();
        let c2 = Arc::clone(&coordinator);
        let t2 = Arc::clone(&transport_calls);
        let k2 = key.clone();
        let b2 = Arc::clone(&barrier);
        let h2 = std::thread::spawn(move || {
            c2.execute(k2, || Ok(t2.fetch_add(1, Ordering::SeqCst) as u64 + 99))
        });
        // Give follower a moment to park on the condvar, then unblock leader.
        std::thread::sleep(Duration::from_millis(25));
        b2.wait();

        let (r1, joined1) = h1.join().expect("thread 1");
        let (r2, joined2) = h2.join().expect("thread 2");
        assert_eq!(r1, Ok(10));
        assert_eq!(r2, Ok(10));
        assert!(!joined1);
        assert!(joined2);
        assert_eq!(transport_calls.load(Ordering::SeqCst), 1);

        // Sequential call MUST NOT hit any temporal cache: it executes fresh.
        let (r3, joined3) = coordinator.execute(key, || {
            Ok(transport_calls.fetch_add(1, Ordering::SeqCst) as u64 + 20)
        });
        assert!(!joined3);
        assert_eq!(r3, Ok(21));
        assert_eq!(transport_calls.load(Ordering::SeqCst), 2);
        assert_eq!(coordinator.counts(), (1, 2));
    }

    #[test]
    fn key_coalescer_shares_partial_overlap_isolates_incompatible_contexts_and_cancels_cleanly() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Barrier;

        let coalescer = Arc::new(AccountKeyCoalescer::default());
        let shared_vault_1 = Pubkey::new_unique();
        let shared_vault_2 = Pubkey::new_unique();
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let dummy_acc = |tag: u8| solana_sdk::account::Account {
            lamports: u64::from(tag),
            data: vec![tag; 8],
            owner: Pubkey::new_unique(),
            executable: false,
            rent_epoch: 0,
        };

        let barrier = Arc::new(Barrier::new(2));
        let leader_ready = Arc::new(Barrier::new(2));
        let rpc_calls = Arc::new(AtomicUsize::new(0));
        let fetched_keys_total = Arc::new(AtomicUsize::new(0));

        // Thread 1 requests [pool_a, shared_vault_1, shared_vault_2]
        let c1 = Arc::clone(&coalescer);
        let b1 = Arc::clone(&barrier);
        let lr1 = Arc::clone(&leader_ready);
        let rc1 = Arc::clone(&rpc_calls);
        let fk1 = Arc::clone(&fetched_keys_total);
        let h1 = std::thread::spawn(move || {
            c1.execute_batch(
                "https://rpc.example",
                &[pool_a, shared_vault_1, shared_vault_2],
                "processed",
                Some(500),
                "base64",
                |chunk, _| {
                    lr1.wait();
                    b1.wait();
                    rc1.fetch_add(1, Ordering::SeqCst);
                    fk1.fetch_add(chunk.len(), Ordering::SeqCst);
                    Ok(RpcBatchResponse {
                        context: solana_client::rpc_response::RpcResponseContext::new(510),
                        value: chunk.iter().map(|_| Some(dummy_acc(1))).collect(),
                    })
                },
            )
        });

        leader_ready.wait();
        // Thread 2 requests [pool_b, shared_vault_1, shared_vault_2] concurrently -> must ONLY fetch [pool_b]!
        let c2 = Arc::clone(&coalescer);
        let rc2 = Arc::clone(&rpc_calls);
        let fk2 = Arc::clone(&fetched_keys_total);
        let h2 = std::thread::spawn(move || {
            c2.execute_batch(
                "https://rpc.example",
                &[pool_b, shared_vault_1, shared_vault_2],
                "processed",
                Some(500),
                "base64",
                |chunk, _| {
                    // Only missing key `pool_b` should be requested on network!
                    assert_eq!(chunk, &[pool_b]);
                    rc2.fetch_add(1, Ordering::SeqCst);
                    fk2.fetch_add(chunk.len(), Ordering::SeqCst);
                    Ok(RpcBatchResponse {
                        context: solana_client::rpc_response::RpcResponseContext::new(510),
                        value: vec![Some(dummy_acc(2))],
                    })
                },
            )
        });
        std::thread::sleep(Duration::from_millis(20));
        barrier.wait();

        let r1 = h1.join().expect("h1").expect("r1 ok");
        let r2 = h2.join().expect("h2").expect("r2 ok");
        assert_eq!(r1.context.slot, 510);
        assert_eq!(r2.context.slot, 510);
        assert_eq!(rpc_calls.load(Ordering::SeqCst), 2);
        // 3 + 1 = 4 account keys fetched instead of 6!
        assert_eq!(fetched_keys_total.load(Ordering::SeqCst), 4);

        // Incompatible context (different min_context_slot) NEVER coalesces with 500 -> runs fresh.
        let r3 = coalescer
            .execute_batch(
                "https://rpc.example",
                &[pool_a],
                "processed",
                Some(505),
                "base64",
                |chunk, _| {
                    fetched_keys_total.fetch_add(chunk.len(), Ordering::SeqCst);
                    Ok(RpcBatchResponse {
                        context: solana_client::rpc_response::RpcResponseContext::new(512),
                        value: vec![Some(dummy_acc(3))],
                    })
                },
            )
            .expect("r3 ok");
        assert_eq!(r3.context.slot, 512);
        assert_eq!(fetched_keys_total.load(Ordering::SeqCst), 5);

        // Sequential Clock request MUST NOT reuse any cached data (zero temporal cache).
        let clock_seq_calls = Arc::new(AtomicUsize::new(0));
        for expected in 1..=2usize {
            let calls = Arc::clone(&clock_seq_calls);
            let res = coalescer
                .execute_batch(
                    "https://rpc.example",
                    &[CLOCK_SYSVAR_ID],
                    "processed",
                    None,
                    "base64",
                    |_, _| {
                        let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                        Ok(RpcBatchResponse {
                            context: solana_client::rpc_response::RpcResponseContext::new(
                                600 + n as u64,
                            ),
                            value: vec![Some(dummy_acc(n as u8))],
                        })
                    },
                )
                .expect("clock sequential");
            assert_eq!(res.context.slot, 600 + expected as u64);
        }
        assert_eq!(clock_seq_calls.load(Ordering::SeqCst), 2);

        // Transient transport error must NOT poison key for subsequent callers.
        let fail = coalescer.execute_batch(
            "https://rpc.example",
            &[pool_a],
            "processed",
            None,
            "base64",
            |_, _| Err("transient timeout".to_string()),
        );
        assert!(fail.is_err());
        let recover = coalescer.execute_batch(
            "https://rpc.example",
            &[pool_a],
            "processed",
            None,
            "base64",
            |_, _| {
                Ok(RpcBatchResponse {
                    context: solana_client::rpc_response::RpcResponseContext::new(700),
                    value: vec![Some(dummy_acc(9))],
                })
            },
        );
        assert_eq!(recover.expect("recovered").context.slot, 700);

        let snap = coalescer.metrics_snapshot();
        assert!(snap["coalescing_hit_count"].as_u64().unwrap() >= 2);
        assert!(snap["partial_overlap_count"].as_u64().unwrap() >= 1);

        // Context-slot mismatch across coalesced keys NEVER mixes slots silently: triggers coherent re-fetch.
        let b2 = Arc::new(Barrier::new(2));
        let l2 = Arc::new(Barrier::new(2));
        let ca = Arc::clone(&coalescer);
        let b2a = Arc::clone(&b2);
        let l2a = Arc::clone(&l2);
        let ha = std::thread::spawn(move || {
            ca.execute_batch(
                "https://rpc.example",
                &[shared_vault_1],
                "processed",
                Some(800),
                "base64",
                |_, _| {
                    l2a.wait();
                    b2a.wait();
                    Ok(RpcBatchResponse {
                        context: solana_client::rpc_response::RpcResponseContext::new(800),
                        value: vec![Some(dummy_acc(1))],
                    })
                },
            )
        });
        l2.wait();
        let cb = Arc::clone(&coalescer);
        let b2b = Arc::clone(&b2);
        let hb = std::thread::spawn(move || {
            cb.execute_batch(
                "https://rpc.example",
                &[shared_vault_1, pool_b],
                "processed",
                Some(800),
                "base64",
                |chunk, min_slot| {
                    if chunk == [pool_b] {
                        b2b.wait();
                        Ok(RpcBatchResponse {
                            context: solana_client::rpc_response::RpcResponseContext::new(801),
                            value: vec![Some(dummy_acc(2))],
                        })
                    } else {
                        assert_eq!(min_slot, Some(801));
                        Ok(RpcBatchResponse {
                            context: solana_client::rpc_response::RpcResponseContext::new(801),
                            value: chunk.iter().map(|_| Some(dummy_acc(8))).collect(),
                        })
                    }
                },
            )
        });
        let _ = ha.join().expect("ha").expect("ra");
        let rb = hb.join().expect("hb").expect("rb");
        assert_eq!(rb.context.slot, 801);
        assert!(
            coalescer.metrics_snapshot()["context_slot_mismatch_count"]
                .as_u64()
                .unwrap()
                >= 1
        );
        // Phase 6: slot skew (801-800) and the coherent refetch are counted.
        let metrics = coalescer.metrics_snapshot();
        assert_eq!(metrics["slot_skew_max"].as_u64().unwrap(), 1);
        assert!(metrics["slot_skew_samples"].as_u64().unwrap() >= 1);
        assert_eq!(metrics["coherent_refetch_count"].as_u64().unwrap(), 1);
        assert_eq!(metrics["coherent_refetch_keys"].as_u64().unwrap(), 2);
    }

    #[test]
    fn cancelled_consumer_drop_does_not_poison_shared_inflight_waiters() {
        let coalescer = Arc::new(AccountKeyCoalescer::default());
        let shared = Pubkey::new_unique();
        let k = AccountKeyCoalesceKey {
            pubkey: shared,
            provider_class: "https://rpc.example".to_string(),
            commitment: "processed",
            min_context_slot: None,
            encoding: "base64",
        };
        let slot = Arc::new(KeyInflightSlot::new());
        {
            let mut inf = coalescer.inflight.lock().unwrap();
            inf.insert(k.clone(), Arc::clone(&slot));
        }
        // Follower attaches and drops early (cancelled consumer).
        slot.active_consumers
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let follower_guard = KeyWaiterGuard {
            coalescer: &coalescer,
            entries: vec![(k.clone(), Arc::clone(&slot), false)],
            completed: false,
        };
        drop(follower_guard);
        assert_eq!(
            slot.active_consumers
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(
            coalescer.metrics_snapshot()["cancelled_consumers"]
                .as_u64()
                .unwrap()
                >= 1
        );
        // Clean up leader slot.
        let mut inf = coalescer.inflight.lock().unwrap();
        inf.remove(&k);
    }

    #[test]
    fn phase6_rpc_provider_health_transitions_are_deterministic() {
        use super::RpcProviderHealth;
        // No evidence -> unavailable (never claim an unproven provider healthy).
        assert_eq!(
            super::rpc_provider_health(None, 0, None, 0),
            RpcProviderHealth::Unavailable
        );
        // Proven low-latency provider -> healthy.
        assert_eq!(
            super::rpc_provider_health(None, 0, Some(Duration::from_millis(200)), 12,),
            RpcProviderHealth::Healthy
        );
        // Failure streak at the cooldown threshold -> degraded.
        assert_eq!(
            super::rpc_provider_health(None, 3, Some(Duration::from_millis(200)), 12,),
            RpcProviderHealth::Degraded
        );
        // EWMA tail above 4s -> degraded even with no failure streak.
        assert_eq!(
            super::rpc_provider_health(None, 0, Some(Duration::from_secs(5)), 12,),
            RpcProviderHealth::Degraded
        );
        // Short cooldown overrides otherwise-healthy evidence.
        assert_eq!(
            super::rpc_provider_health(
                Some(Duration::from_secs(30)),
                0,
                Some(Duration::from_millis(200)),
                12,
            ),
            RpcProviderHealth::Cooldown
        );
        // Long (403-class) cooldown -> unavailable until it lapses.
        assert_eq!(
            super::rpc_provider_health(
                Some(Duration::from_secs(300)),
                0,
                Some(Duration::from_millis(200)),
                12,
            ),
            RpcProviderHealth::Unavailable
        );
        assert_eq!(RpcProviderHealth::Degraded.as_str(), "degraded");
    }
}
