//! WebSocket state bridge: `accountSubscribe` + `slotSubscribe` updates
//! into a pre-allocated, fixed-slot snapshot buffer.
//!
//! Registration (`new`) is the only allocating step: it reserves exactly
//! one slot per subscribed pubkey. Every update method afterwards is a
//! bounded atomic store — no `HashMap` resizing, no allocation on the
//! ingestion or hot-gate path. Per-slot state is atomic so a raw
//! `&MarketSnapshot` can be read by the hot gate while the bridge
//! thread applies updates.
//!
//! Reconnect hygiene: `on_disconnect` / `on_sequence_gap` mark **every**
//! slot `Dirty`. A slot only clears when a fresh account update arrives
//! for it after the gap, so the hot gate can never trade on half-updated
//! state after a reconnect.

use solana_pubkey::Pubkey;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

/// Per-account slot state (atomics; written by the bridge, read by gates).
#[derive(Debug)]
struct SlotEntry {
    last_update_slot: AtomicU64,
    write_version: AtomicU64,
    present: AtomicBool,
    dirty: AtomicBool,
}

impl SlotEntry {
    fn new() -> Self {
        Self {
            last_update_slot: AtomicU64::new(0),
            write_version: AtomicU64::new(0),
            present: AtomicBool::new(false),
            // Slots start Dirty: no update has ever arrived for them.
            dirty: AtomicBool::new(true),
        }
    }
}

/// Fixed-capacity market snapshot keyed by pre-registered pubkey slots.
#[derive(Debug)]
pub struct MarketSnapshot {
    keys: Box<[Pubkey]>,
    entries: Box<[SlotEntry]>,
    index: HashMap<Pubkey, usize>,
    current_slot: AtomicU64,
    /// Monotonic heartbeat instant as elapsed-ms since `created`.
    last_heartbeat_ms: AtomicU64,
    created: Instant,
    ever_heartbeat: AtomicBool,
    updates_applied: AtomicU64,
}

impl MarketSnapshot {
    /// Register `pubkeys` (one fixed slot each). Duplicate pubkeys are
    /// rejected: registration is a cold-path programming error surface,
    /// surfaced as `None` rather than a panic.
    pub fn new(pubkeys: &[Pubkey]) -> Option<Self> {
        let mut index = HashMap::with_capacity(pubkeys.len());
        for (i, key) in pubkeys.iter().enumerate() {
            if index.insert(*key, i).is_some() {
                return None;
            }
        }
        let entries: Vec<SlotEntry> = (0..pubkeys.len()).map(|_| SlotEntry::new()).collect();
        Some(Self {
            keys: pubkeys.into(),
            entries: entries.into_boxed_slice(),
            index,
            current_slot: AtomicU64::new(0),
            last_heartbeat_ms: AtomicU64::new(0),
            created: Instant::now(),
            ever_heartbeat: AtomicBool::new(false),
            updates_applied: AtomicU64::new(0),
        })
    }

    /// Number of registered slots.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// `true` if no slots are registered.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Slot index for `pubkey` (cold/bridge path; hash lookup, no allocation).
    pub fn index_of(&self, pubkey: &Pubkey) -> Option<usize> {
        self.index.get(pubkey).copied()
    }

    /// Pubkey at slot `idx`.
    pub fn key_at(&self, idx: usize) -> Option<&Pubkey> {
        self.keys.get(idx)
    }

    /// Latest slot head seen via `slotSubscribe`.
    pub fn current_slot(&self) -> u64 {
        self.current_slot.load(Ordering::Relaxed)
    }

    /// Total account updates applied.
    pub fn updates_applied(&self) -> u64 {
        self.updates_applied.load(Ordering::Relaxed)
    }

    /// Elapsed milliseconds since the last heartbeat (account or slot
    /// message). `None` until the first heartbeat ever arrives.
    pub fn heartbeat_age_ms(&self) -> Option<u64> {
        if !self.ever_heartbeat.load(Ordering::Relaxed) {
            return None;
        }
        let last = self.last_heartbeat_ms.load(Ordering::Relaxed);
        let now_ms = u64::try_from(self.created.elapsed().as_millis()).unwrap_or(u64::MAX);
        Some(now_ms.saturating_sub(last))
    }

    fn touch_heartbeat(&self) {
        let now_ms = u64::try_from(self.created.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_heartbeat_ms.store(now_ms, Ordering::Relaxed);
        self.ever_heartbeat.store(true, Ordering::Relaxed);
    }

    /// Apply a `slotSubscribe` notification.
    pub fn on_slot(&self, slot: u64) {
        // Monotonic head: never move backwards on a late/replayed message.
        let mut cur = self.current_slot.load(Ordering::Relaxed);
        while slot > cur {
            match self.current_slot.compare_exchange_weak(
                cur,
                slot,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        self.touch_heartbeat();
    }

    /// Apply one decoded `accountSubscribe` update.
    ///
    /// Returns `false` (and applies nothing) for an unregistered pubkey.
    /// A fresh update clears the Dirty flag for that slot — including
    /// after a reconnect gap — and advances slot/write-version only
    /// monotonically (out-of-order older messages are ignored).
    pub fn on_account_update(
        &self,
        pubkey: &Pubkey,
        slot: u64,
        write_version: Option<u64>,
    ) -> bool {
        let Some(&idx) = self.index.get(pubkey) else {
            return false;
        };
        self.on_account_update_at(idx, slot, write_version)
    }

    /// Index-based variant for bridges that already resolved the slot.
    pub fn on_account_update_at(&self, idx: usize, slot: u64, write_version: Option<u64>) -> bool {
        let Some(entry) = self.entries.get(idx) else {
            return false;
        };
        let cur_slot = entry.last_update_slot.load(Ordering::Relaxed);
        let cur_wv = entry.write_version.load(Ordering::Relaxed);
        let incoming_wv = write_version.unwrap_or(0);
        // Apply only if strictly newer in (slot, write_version) order, or
        // the slot has never been present (first post-gap refresh must be
        // accepted even at an equal slot so Dirty can clear — but only
        // when the incoming slot is not older than what we had).
        let newer = (slot, incoming_wv) > (cur_slot, cur_wv);
        let first = !entry.present.load(Ordering::Relaxed);
        // A post-gap refresh at the same slot must clear Dirty: a
        // resubscribe replays current state even if no tx landed since.
        let post_gap_refresh = entry.dirty.load(Ordering::Relaxed) && slot >= cur_slot;
        if newer || (first && slot >= cur_slot) || post_gap_refresh {
            entry.last_update_slot.store(slot, Ordering::Relaxed);
            entry
                .write_version
                .store(write_version.unwrap_or(cur_wv), Ordering::Relaxed);
            entry.present.store(true, Ordering::Relaxed);
            entry.dirty.store(false, Ordering::Relaxed);
            let _ = self.updates_applied.fetch_add(1, Ordering::Relaxed);
        }
        self.touch_heartbeat();
        true
    }

    /// Mark every slot Dirty (disconnect / sequence gap / resubscribe).
    /// Slots stay Dirty until a fresh account update arrives per slot.
    pub fn mark_all_dirty(&self) {
        for entry in self.entries.iter() {
            entry.dirty.store(true, Ordering::Relaxed);
        }
    }

    /// WebSocket disconnect: all slots Dirty, heartbeat frozen (age grows).
    pub fn on_disconnect(&self) {
        self.mark_all_dirty();
    }

    /// Sequence gap detected (missed messages): same hygiene as disconnect.
    pub fn on_sequence_gap(&self) {
        self.mark_all_dirty();
    }

    /// Per-slot read used by the hot gate.
    pub fn slot_state(&self, idx: usize) -> Option<SlotState> {
        self.entries.get(idx).map(|e| SlotState {
            last_update_slot: e.last_update_slot.load(Ordering::Relaxed),
            write_version: e.write_version.load(Ordering::Relaxed),
            present: e.present.load(Ordering::Relaxed),
            dirty: e.dirty.load(Ordering::Relaxed),
        })
    }

    /// `true` if slot `idx` exists and is Dirty (or never updated).
    pub fn is_dirty(&self, idx: usize) -> bool {
        match self.entries.get(idx) {
            Some(e) => e.dirty.load(Ordering::Relaxed) || !e.present.load(Ordering::Relaxed),
            None => true,
        }
    }

    /// `true` if every registered slot currently has a clean update.
    pub fn all_clean(&self) -> bool {
        self.entries
            .iter()
            .all(|e| e.present.load(Ordering::Relaxed) && !e.dirty.load(Ordering::Relaxed))
    }
}

/// Immutable copy of one slot's state (hot-gate read).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotState {
    /// Slot of the latest account update.
    pub last_update_slot: u64,
    /// Latest write version (0 when the feed does not supply one).
    pub write_version: u64,
    /// At least one update has ever been applied.
    pub present: bool,
    /// Dirty after disconnect/gap until a fresh post-gap update.
    pub dirty: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(n: usize) -> Vec<Pubkey> {
        (0..n).map(|_| Pubkey::new_unique()).collect()
    }

    #[test]
    fn duplicate_registration_rejected() {
        let k = Pubkey::new_unique();
        assert!(MarketSnapshot::new(&[k, k]).is_none());
        let ks = keys(3);
        let snap = MarketSnapshot::new(&ks).expect("unique keys register");
        assert_eq!(snap.len(), 3);
        assert_eq!(snap.index_of(&ks[1]), Some(1));
        assert_eq!(snap.index_of(&Pubkey::new_unique()), None);
    }

    #[test]
    fn starts_dirty_and_never_present() {
        let ks = keys(2);
        let snap = MarketSnapshot::new(&ks).expect("register");
        assert!(snap.is_dirty(0));
        assert!(!snap.all_clean());
        assert_eq!(snap.heartbeat_age_ms(), None, "no heartbeat yet");
        let st = snap.slot_state(0).expect("slot exists");
        assert!(!st.present && st.dirty);
        assert_eq!(snap.slot_state(99), None);
    }

    #[test]
    fn updates_clear_dirty_monotonically() {
        let ks = keys(2);
        let snap = MarketSnapshot::new(&ks).expect("register");
        assert!(snap.on_account_update(&ks[0], 100, Some(7)));
        assert!(!snap.is_dirty(0));
        assert!(snap.is_dirty(1));
        // Older replay must not regress state.
        assert!(snap.on_account_update(&ks[0], 99, Some(99)));
        let st = snap.slot_state(0).expect("slot");
        assert_eq!(st.last_update_slot, 100);
        assert_eq!(st.write_version, 7);
        // Unregistered key applies nothing.
        assert!(!snap.on_account_update(&Pubkey::new_unique(), 100, None));
        snap.on_account_update(&ks[1], 100, None);
        assert!(snap.all_clean());
    }

    #[test]
    fn slot_head_is_monotonic_and_heartbeats() {
        let ks = keys(1);
        let snap = MarketSnapshot::new(&ks).expect("register");
        snap.on_slot(50);
        snap.on_slot(49);
        assert_eq!(snap.current_slot(), 50);
        let age = snap.heartbeat_age_ms().expect("heartbeat seen");
        assert!(age < 1000, "fresh heartbeat age must be small, got {age}");
    }

    #[test]
    fn disconnect_marks_all_dirty_until_fresh_update_per_slot() {
        let ks = keys(2);
        let snap = MarketSnapshot::new(&ks).expect("register");
        snap.on_account_update_at(0, 10, None);
        snap.on_account_update_at(1, 10, None);
        assert!(snap.all_clean());
        snap.on_disconnect();
        assert!(snap.is_dirty(0) && snap.is_dirty(1));
        // One fresh update cleans only its own slot.
        snap.on_account_update_at(0, 11, None);
        assert!(!snap.is_dirty(0));
        assert!(
            snap.is_dirty(1),
            "other leg must stay dirty after reconnect"
        );
        snap.on_sequence_gap();
        assert!(snap.is_dirty(0) && snap.is_dirty(1));
    }
}
