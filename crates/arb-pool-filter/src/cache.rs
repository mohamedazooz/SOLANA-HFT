//! P1 fetch discipline for the HTTP fallback path (cold path —
//! allocation allowed here, unlike the hot gate):
//!
//! - [`SnapshotCache`]: slot-keyed shared account cache. Routes sharing
//!   pools at the same head slot fetch each account **once**.
//! - [`plan_batches`]: dedupes requested keys, drops cache-fresh ones,
//!   and chunks the rest into `getMultipleAccounts`-sized batches
//!   (≤100 keys/call — a 100:1 reduction vs per-account calls).
//! - [`TokenBucket`]: per-provider throttle sized at 80% of the
//!   provider's published limit (clock-drift headroom).
//! - [`backoff_with_jitter`]: exponential, capped, jittered retry delay
//!   (deterministic xorshift — no RNG dependency, replayable in tests).
//!   The cap matters: on a 400ms chain a retry seconds late is stale
//!   data; drop and re-fetch fresh instead of delivering it.

use solana_pubkey::Pubkey;
use std::collections::HashMap;

/// Max keys per `getMultipleAccounts` call.
pub const MAX_KEYS_PER_BATCH: usize = 100;
/// Token-bucket headroom fraction (80% of published limit), in per-mille.
pub const TOKEN_BUCKET_PERMILLE: u64 = 800;

/// One cached account observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachedAccount {
    /// Slot at which the account was observed.
    pub slot: u64,
    /// Write version at observation (0 when the feed supplies none).
    pub write_version: u64,
}

/// Shared slot-keyed snapshot cache (bootstrap/recovery path).
#[derive(Debug, Default)]
pub struct SnapshotCache {
    entries: HashMap<Pubkey, CachedAccount>,
}

impl SnapshotCache {
    /// Create an empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of cached accounts.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// `true` if empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Record a fetched/observed account (monotonic: older slots never
    /// overwrite newer observations).
    pub fn record(&mut self, key: Pubkey, slot: u64, write_version: u64) {
        match self.entries.get(&key) {
            Some(existing) if (existing.slot, existing.write_version) >= (slot, write_version) => {}
            _ => {
                self.entries.insert(
                    key,
                    CachedAccount {
                        slot,
                        write_version,
                    },
                );
            }
        }
    }

    /// Cached observation for `key`, if any.
    pub fn get(&self, key: &Pubkey) -> Option<CachedAccount> {
        self.entries.get(key).copied()
    }

    /// `true` if `key` is cached at a slot within `max_age_slots` of `head_slot`.
    pub fn is_fresh(&self, key: &Pubkey, head_slot: u64, max_age_slots: u64) -> bool {
        match self.entries.get(key) {
            Some(entry) => entry.slot <= head_slot && head_slot - entry.slot <= max_age_slots,
            None => false,
        }
    }

    /// Drop every entry (e.g. after a WS gap — callers re-plan fetches).
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Plan the minimal HTTP fetch for `requested` at `head_slot`:
    /// dedupe, drop cache-fresh keys, chunk the remainder into
    /// ≤[`MAX_KEYS_PER_BATCH`] batches. Returns batches in key order.
    pub fn plan_batches(
        &self,
        requested: &[Pubkey],
        head_slot: u64,
        max_age_slots: u64,
    ) -> Vec<Vec<Pubkey>> {
        let mut missing: Vec<Pubkey> = Vec::new();
        for key in requested {
            if !self.is_fresh(key, head_slot, max_age_slots) && !missing.contains(key) {
                missing.push(*key);
            }
        }
        missing
            .chunks(MAX_KEYS_PER_BATCH)
            .map(|chunk| chunk.to_vec())
            .collect()
    }
}

/// Plan batches without a cache (all requested keys, deduped, chunked).
pub fn plan_batches(requested: &[Pubkey]) -> Vec<Vec<Pubkey>> {
    let mut keys: Vec<Pubkey> = Vec::new();
    for key in requested {
        if !keys.contains(key) {
            keys.push(*key);
        }
    }
    keys.chunks(MAX_KEYS_PER_BATCH)
        .map(|chunk| chunk.to_vec())
        .collect()
}

/// Per-provider token bucket: capacity and refill are both derived at
/// 80% of the published per-second limit.
#[derive(Debug, Clone, Copy)]
pub struct TokenBucket {
    /// Burst capacity in tokens (80% of published limit).
    pub capacity: f64,
    /// Refill rate in tokens/second (80% of published limit).
    pub refill_per_sec: f64,
    tokens: f64,
    last_refill_ms: u64,
}

impl TokenBucket {
    /// New bucket for a provider allowing `limit_per_sec` requests/s;
    /// starts full, clock anchored at `now_ms`.
    pub fn new(limit_per_sec: u64, now_ms: u64) -> Self {
        let scaled = (limit_per_sec as f64) * (TOKEN_BUCKET_PERMILLE as f64) / 1000.0;
        let scaled = scaled.max(1.0);
        Self {
            capacity: scaled,
            refill_per_sec: scaled,
            tokens: scaled,
            last_refill_ms: now_ms,
        }
    }

    fn refill(&mut self, now_ms: u64) {
        if now_ms > self.last_refill_ms {
            let elapsed_s = (now_ms - self.last_refill_ms) as f64 / 1000.0;
            self.tokens = (self.tokens + elapsed_s * self.refill_per_sec).min(self.capacity);
            self.last_refill_ms = now_ms;
        }
    }

    /// Try to consume one token at `now_ms`. `true` = proceed with the call.
    pub fn try_acquire(&mut self, now_ms: u64) -> bool {
        self.refill(now_ms);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// Milliseconds until at least one token is available (0 if ready).
    pub fn wait_ms(&mut self, now_ms: u64) -> u64 {
        self.refill(now_ms);
        if self.tokens >= 1.0 {
            0
        } else if self.refill_per_sec > 0.0 {
            let deficit = 1.0 - self.tokens;
            ((deficit / self.refill_per_sec) * 1000.0).ceil() as u64
        } else {
            u64::MAX
        }
    }
}

/// Exponential backoff with full jitter, capped:
/// `delay = min(cap, base * 2^attempt)` then jittered into `[delay/2, delay]`
/// by a deterministic xorshift seeded from `seed` (mix in `attempt`).
/// Jitter is load-bearing: synchronized retries re-collide instantly.
/// Returns milliseconds.
pub fn backoff_with_jitter(attempt: u32, base_ms: u64, cap_ms: u64, seed: u64) -> u64 {
    let base = base_ms.max(1);
    let cap = cap_ms.max(base);
    // Exponential with saturation (attempt is caller-bounded in practice;
    // saturating shift keeps this total for any input).
    let exp = base.saturating_mul(1u64.checked_shl(attempt.min(63)).unwrap_or(u64::MAX));
    let ceiling = exp.min(cap);
    // xorshift64* — deterministic, no dependency, good enough for jitter.
    let mut x = seed ^ (u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    let hashed = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
    let half = ceiling / 2;
    if half == 0 {
        return ceiling;
    }
    half + (hashed % (half + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(n: usize) -> Vec<Pubkey> {
        (0..n).map(|_| Pubkey::new_unique()).collect()
    }

    #[test]
    fn plan_batches_dedupes_chunks_and_skips_fresh() {
        let ks = keys(250);
        let mut cache = SnapshotCache::new();
        // First 50 are fresh at head slot 100.
        for k in &ks[..50] {
            cache.record(*k, 100, 1);
        }
        let mut requested = ks.clone();
        requested.extend(ks[..10].iter().copied()); // duplicates
        let batches = cache.plan_batches(&requested, 100, 1);
        let planned: usize = batches.iter().map(|b| b.len()).sum();
        assert_eq!(planned, 200);
        assert!(batches.iter().all(|b| b.len() <= MAX_KEYS_PER_BATCH));
        assert_eq!(batches.len(), 2);
        // Stale at head 105 with max age 1 -> re-planned.
        let batches = cache.plan_batches(&ks[..50], 105, 1);
        assert_eq!(batches.iter().map(|b| b.len()).sum::<usize>(), 50);
    }

    #[test]
    fn cache_record_is_monotonic() {
        let mut cache = SnapshotCache::new();
        let k = Pubkey::new_unique();
        cache.record(k, 10, 5);
        cache.record(k, 9, 99); // older slot must not overwrite
        assert_eq!(
            cache.get(&k),
            Some(CachedAccount {
                slot: 10,
                write_version: 5
            })
        );
        cache.record(k, 10, 6);
        assert_eq!(cache.get(&k).expect("cached").write_version, 6);
        assert!(cache.is_fresh(&k, 11, 1));
        assert!(!cache.is_fresh(&k, 12, 1));
        assert!(!cache.is_fresh(&Pubkey::new_unique(), 10, 1));
        cache.clear();
        assert!(cache.is_empty());
    }

    #[test]
    fn token_bucket_enforces_eighty_percent() {
        // Published limit 100/s -> bucket 80.
        let mut bucket = TokenBucket::new(100, 0);
        assert_eq!(bucket.capacity, 80.0);
        for _ in 0..80 {
            assert!(bucket.try_acquire(0));
        }
        assert!(
            !bucket.try_acquire(0),
            "81st call in the same instant must throttle"
        );
        assert!(bucket.wait_ms(0) > 0);
        // +1s refills fully (capped at capacity).
        assert!(bucket.try_acquire(1000));
        assert_eq!(bucket.wait_ms(1000), 0);
        // Zero-limit provider still gets a 1-token bucket (never wedged).
        let mut tiny = TokenBucket::new(0, 0);
        assert_eq!(tiny.capacity, 1.0);
        assert!(tiny.try_acquire(0));
        assert!(!tiny.try_acquire(0));
    }

    #[test]
    fn backoff_is_capped_jittered_and_deterministic() {
        let a = backoff_with_jitter(3, 100, 2_000, 42);
        let b = backoff_with_jitter(3, 100, 2_000, 42);
        assert_eq!(a, b, "same inputs must replay identically");
        // Ceiling at attempt 3: 100*8=800 -> jitter in [400, 800].
        assert!((400..=800).contains(&a), "got {a}");
        for attempt in 0..20 {
            let d = backoff_with_jitter(attempt, 50, 1_000, 7);
            assert!(
                (1..=1_000).contains(&d),
                "attempt {attempt} delay {d} out of cap"
            );
        }
        let huge = backoff_with_jitter(u32::MAX, 100, 5_000, 1);
        assert!(
            (1..=5_000).contains(&huge),
            "saturating attempt must stay capped, got {huge}"
        );
        // Different seeds spread retries (herd avoidance).
        let spread: Vec<u64> = (0..8)
            .map(|s| backoff_with_jitter(2, 100, 10_000, s))
            .collect();
        let mut dedup = spread.clone();
        dedup.sort();
        dedup.dedup();
        assert!(dedup.len() >= 4, "expected jitter spread, got {spread:?}");
    }
}
