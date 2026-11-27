//! State: canonical account store, freshness, fork guard, coherent snapshots.

use arb_errors::{ArbError, ArbResult, StateError};
use arb_ingestion::AccountUpdate;
use arb_types::{AccountSnapshot, ClockContext, SnapshotRejection, SnapshotView};
use solana_pubkey::Pubkey;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, RwLock};
use tracing::warn;

/// Canonical store of account snapshots with fork guard and uncertainty flag.
pub struct AccountStore {
    snapshots: RwLock<HashMap<Pubkey, AccountSnapshot>>,
    uncertain: AtomicBool,
    uncertain_reason: Mutex<Option<String>>,
    head_slot: RwLock<u64>,
}

impl Default for AccountStore {
    fn default() -> Self {
        Self::new()
    }
}

impl AccountStore {
    pub fn new() -> Self {
        Self {
            snapshots: RwLock::new(HashMap::new()),
            uncertain: AtomicBool::new(false),
            uncertain_reason: Mutex::new(None),
            head_slot: RwLock::new(0),
        }
    }

    /// Highest slot observed across all accepted updates.
    pub fn head_slot(&self) -> u64 {
        *self.head_slot.read().expect("head slot lock")
    }

    pub fn is_uncertain(&self) -> bool {
        self.uncertain.load(Ordering::SeqCst)
    }

    pub fn uncertainty_reason(&self) -> Option<String> {
        self.uncertain_reason
            .lock()
            .expect("uncertainty lock")
            .clone()
    }

    fn mark_uncertain(&self, reason: String) {
        self.uncertain.store(true, Ordering::SeqCst);
        {
            let mut guard = self.uncertain_reason.lock().expect("uncertainty lock");
            if guard.is_none() {
                *guard = Some(reason.clone());
            }
        }
        warn!(reason = %reason, "state marked uncertain");
    }

    /// Rebuild flag reset; the caller must repopulate from a fresh snapshot
    /// before quoting again.
    pub fn begin_rebuild(&self) {
        self.uncertain.store(false, Ordering::SeqCst);
        *self.uncertain_reason.lock().expect("uncertainty lock") = None;
    }

    /// Apply one update with fork-guard and monotonicity semantics.
    pub fn apply(&self, update: AccountUpdate) -> ArbResult<()> {
        if self.is_uncertain() {
            return Err(ArbError::State(StateError::Uncertain));
        }
        let key = update.pubkey;
        let new_snapshot = update.clone().into_snapshot();
        let fork_info: Option<(u64, u64)> = {
            let mut store = self.snapshots.write().expect("store lock");
            match store.get(&key) {
                Some(existing) if update.slot < existing.slot.0 => {
                    Some((existing.slot.0, update.slot))
                }
                Some(existing)
                    if (update.slot, update.write_version)
                        <= (existing.slot.0, existing.write_version.0) =>
                {
                    return Ok(());
                }
                _ => {
                    store.insert(key, new_snapshot);
                    None
                }
            }
        };
        if let Some((from, to)) = fork_info {
            self.mark_uncertain(format!("fork: {key} regressed from slot {from} to {to}"));
            return Err(ArbError::State(StateError::ForkDetected {
                key: key.to_string(),
                from,
                to,
            }));
        }
        let mut head = self.head_slot.write().expect("head slot lock");
        if update.slot > *head {
            *head = update.slot;
        }
        Ok(())
    }

    pub fn get(&self, key: &Pubkey) -> Option<AccountSnapshot> {
        self.snapshots.read().expect("store lock").get(key).cloned()
    }

    pub fn len(&self) -> usize {
        self.snapshots.read().expect("store lock").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Build a coherent [`SnapshotView`] over the requested keys.
    ///
    /// Rejects when any key is missing, any snapshot is stale relative to the
    /// head slot, or the slot spread across the bundle exceeds `max_slot_skew`.
    pub fn bundle(
        &self,
        keys: &[Pubkey],
        clock: ClockContext,
        max_slot_skew: u64,
        max_staleness_slots: u64,
    ) -> ArbResult<SnapshotView> {
        if self.is_uncertain() {
            return Err(ArbError::State(StateError::Uncertain));
        }
        let store = self.snapshots.read().expect("store lock");
        let head = self.head_slot();
        let mut entries = HashMap::with_capacity(keys.len());
        let mut min_slot: Option<u64> = None;
        let mut max_slot: Option<u64> = None;
        for key in keys {
            let snap = store
                .get(key)
                .ok_or(ArbError::Snapshot(SnapshotRejection::Missing {
                    pubkey: *key,
                }))?;
            let age = head.saturating_sub(snap.slot.0);
            if age > max_staleness_slots {
                return Err(ArbError::Snapshot(SnapshotRejection::Stale {
                    age_slots: age,
                }));
            }
            min_slot = Some(match min_slot {
                Some(cur) => cur.min(snap.slot.0),
                None => snap.slot.0,
            });
            max_slot = Some(match max_slot {
                Some(cur) => cur.max(snap.slot.0),
                None => snap.slot.0,
            });
            entries.insert(*key, snap.clone());
        }
        let spread = max_slot.unwrap_or(0).saturating_sub(min_slot.unwrap_or(0));
        if spread > max_slot_skew {
            return Err(ArbError::Snapshot(SnapshotRejection::Incoherent {
                spread_slots: spread,
            }));
        }
        let view = SnapshotView::new(clock, entries);
        view.coherent(max_slot_skew).map_err(ArbError::Snapshot)?;
        Ok(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::{ProviderId, Slot, UnixTimestampNs};

    fn update(pubkey: Pubkey, slot: u64, wv: u64) -> AccountUpdate {
        AccountUpdate {
            pubkey,
            owner: Pubkey::default(),
            data: std::sync::Arc::from(vec![7u8; 8].into_boxed_slice()),
            slot,
            write_version: wv,
            provider: ProviderId::new("test"),
            received_at_ns: UnixTimestampNs(0),
        }
    }

    fn clock(slot: u64) -> ClockContext {
        ClockContext {
            slot: Slot(slot),
            epoch: 0,
            unix_timestamp: 0,
        }
    }

    #[test]
    fn apply_and_bundle_coherent() {
        let store = AccountStore::new();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        store.apply(update(a, 10, 1)).unwrap();
        store.apply(update(b, 10, 1)).unwrap();
        let view = store.bundle(&[a, b], clock(10), 0, 2).unwrap();
        assert_eq!(view.len(), 2);
        assert!(view.get(&a).is_some());
    }

    #[test]
    fn staleness_rejected() {
        let store = AccountStore::new();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        store.apply(update(a, 10, 1)).unwrap();
        store.apply(update(b, 20, 1)).unwrap();
        assert!(matches!(
            store.bundle(&[a, b], clock(20), 0, 2),
            Err(ArbError::Snapshot(SnapshotRejection::Stale {
                age_slots: 10
            }))
        ));
    }

    #[test]
    fn spread_incoherence_rejected() {
        let store = AccountStore::new();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        store.apply(update(a, 10, 1)).unwrap();
        store.apply(update(b, 13, 1)).unwrap();
        assert!(matches!(
            store.bundle(&[a, b], clock(13), 0, 10),
            Err(ArbError::Snapshot(SnapshotRejection::Incoherent {
                spread_slots: 3
            }))
        ));
    }

    #[test]
    fn fork_guard_marks_uncertain() {
        let store = AccountStore::new();
        let a = Pubkey::new_unique();
        store.apply(update(a, 20, 1)).unwrap();
        assert!(matches!(
            store.apply(update(a, 15, 9)),
            Err(ArbError::State(StateError::ForkDetected { .. }))
        ));
        assert!(store.is_uncertain());
        assert!(store
            .uncertainty_reason()
            .expect("reason")
            .contains("regressed"));
        // While uncertain, all writes and bundles are rejected.
        let b = Pubkey::new_unique();
        assert!(matches!(
            store.apply(update(b, 21, 1)),
            Err(ArbError::State(StateError::Uncertain))
        ));
        assert!(matches!(
            store.bundle(&[a], clock(21), 0, 5),
            Err(ArbError::State(StateError::Uncertain))
        ));
        // Rebuild clears uncertainty.
        store.begin_rebuild();
        assert!(!store.is_uncertain());
        store.apply(update(a, 21, 1)).unwrap();
        assert!(store.bundle(&[a], clock(21), 0, 2).is_ok());
    }

    #[test]
    fn stale_replays_keep_newer_snapshot() {
        let store = AccountStore::new();
        let a = Pubkey::new_unique();
        store.apply(update(a, 20, 5)).unwrap();
        store.apply(update(a, 20, 3)).unwrap();
        let snap = store.get(&a).unwrap();
        assert_eq!(snap.slot, Slot(20));
        assert_eq!(snap.write_version.0, 5);
    }
}
