//! Finalized-RPC reconciliation.
//!
//! The local store is fed by confirmed WebSocket notifications and confirmed
//! HTTP snapshots. A separate, lower-frequency loop compares it against
//! finalized RPC state and reports any structural divergence. Comparison rules
//! avoid false positives from the normal confirmed-ahead-of-finalized gap:
//!
//! - local slot == finalized slot: owner and data bytes must match.
//! - local slot < finalized slot: only a *lag* beyond `max_slot_delta` is a
//!   divergence; older local bytes are expected, not a mismatch.
//! - local slot > finalized slot: normal (confirmed leads finalized); skipped.
//!
//! Missing keys in either direction are always divergences.

use crate::AccountStore;
use arb_types::AccountSnapshot;
use solana_pubkey::Pubkey;

/// One structural difference between local and finalized state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Divergence {
    /// Finalized state has an account the local store never saw.
    MissingLocal {
        /// Account present in finalized state but absent locally.
        pubkey: Pubkey,
    },
    /// Local state has an account the finalized fetch did not return.
    MissingRemote {
        /// Account present locally but not returned by the finalized fetch.
        pubkey: Pubkey,
    },
    /// Same slot but different owner or account bytes.
    DataMismatch {
        /// Account whose owner or bytes differ at the shared slot.
        pubkey: Pubkey,
        /// Shared slot at which local and finalized state disagree.
        slot: u64,
    },
    /// Local state is behind finalized state beyond the tolerated gap.
    SlotLag {
        /// Account whose local snapshot lags finalized state.
        pubkey: Pubkey,
        /// Slot of the local snapshot.
        local_slot: u64,
        /// Slot of the finalized snapshot.
        remote_slot: u64,
        /// `remote_slot - local_slot`; reported only when it exceeds the
        /// tolerated `max_slot_delta`.
        delta: u64,
    },
}

/// Result of one reconciliation pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconciliationReport {
    /// Number of finalized (remote) snapshots compared in this pass.
    pub checked: usize,
    /// Structural divergences found, in comparison order.
    pub divergences: Vec<Divergence>,
}

impl ReconciliationReport {
    /// True when the pass found no divergences.
    pub fn is_clean(&self) -> bool {
        self.divergences.is_empty()
    }

    /// Compact one-line summary for logs.
    pub fn summary(&self) -> String {
        match self.divergences.first() {
            None => format!("clean ({} accounts)", self.checked),
            Some(first) => format!(
                "{} divergence(s) over {} accounts; first: {first:?}",
                self.divergences.len(),
                self.checked
            ),
        }
    }
}

/// Compares the local store against finalized snapshots.
pub fn reconcile(
    local: &AccountStore,
    remote: &[AccountSnapshot],
    max_slot_delta: u64,
) -> ReconciliationReport {
    let mut report = ReconciliationReport {
        checked: remote.len(),
        ..ReconciliationReport::default()
    };
    let remote_keys: std::collections::HashSet<Pubkey> =
        remote.iter().map(|snapshot| snapshot.pubkey).collect();

    let store = local
        .snapshots
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    for remote_snapshot in remote {
        let Some(local_snapshot) = store.get(&remote_snapshot.pubkey) else {
            report.divergences.push(Divergence::MissingLocal {
                pubkey: remote_snapshot.pubkey,
            });
            continue;
        };

        if local_snapshot.slot.0 < remote_snapshot.slot.0 {
            let identical_state = local_snapshot.owner == remote_snapshot.owner
                && local_snapshot.data_digest() == remote_snapshot.data_digest();
            if !identical_state {
                let delta = remote_snapshot.slot.0 - local_snapshot.slot.0;
                if delta > max_slot_delta {
                    report.divergences.push(Divergence::SlotLag {
                        pubkey: remote_snapshot.pubkey,
                        local_slot: local_snapshot.slot.0,
                        remote_slot: remote_snapshot.slot.0,
                        delta,
                    });
                }
            }
        } else if local_snapshot.slot == remote_snapshot.slot
            && (local_snapshot.owner != remote_snapshot.owner
                || local_snapshot.data_digest() != remote_snapshot.data_digest())
        {
            report.divergences.push(Divergence::DataMismatch {
                pubkey: remote_snapshot.pubkey,
                slot: local_snapshot.slot.0,
            });
        }
    }

    for key in store.keys() {
        if !remote_keys.contains(key) {
            report
                .divergences
                .push(Divergence::MissingRemote { pubkey: *key });
        }
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_ingestion::AccountUpdate;
    use arb_types::{ProviderId, Slot, UnixTimestampNs, WriteVersion};
    use std::sync::Arc;

    fn update(pubkey: Pubkey, slot: u64, data: &[u8]) -> AccountUpdate {
        AccountUpdate {
            pubkey,
            owner: Pubkey::default(),
            data: Arc::from(data),
            slot,
            write_version: 1,
            provider: ProviderId::new("test"),
            received_at_ns: UnixTimestampNs(0),
        }
    }

    fn snapshot(pubkey: Pubkey, slot: u64, data: &[u8]) -> AccountSnapshot {
        AccountSnapshot {
            pubkey,
            owner: Pubkey::default(),
            data: Arc::from(data),
            slot: Slot(slot),
            write_version: WriteVersion(1),
            provider: ProviderId::new("finalized"),
            received_at_ns: UnixTimestampNs(0),
        }
    }

    #[test]
    fn equal_slot_matching_data_is_clean() {
        let key = Pubkey::new_unique();
        let store = AccountStore::new();
        store.apply(update(key, 10, b"abc")).unwrap();
        let report = reconcile(&store, &[snapshot(key, 10, b"abc")], 0);
        assert!(report.is_clean(), "{:?}", report.divergences);
    }

    #[test]
    fn equal_slot_data_mismatch_is_reported() {
        let key = Pubkey::new_unique();
        let store = AccountStore::new();
        store.apply(update(key, 10, b"abc")).unwrap();
        let report = reconcile(&store, &[snapshot(key, 10, b"xyz")], 0);
        assert_eq!(
            report.divergences,
            vec![Divergence::DataMismatch {
                pubkey: key,
                slot: 10
            }]
        );
    }

    #[test]
    fn local_ahead_of_finalized_is_not_a_divergence() {
        let key = Pubkey::new_unique();
        let store = AccountStore::new();
        store.apply(update(key, 12, b"new")).unwrap();
        let report = reconcile(&store, &[snapshot(key, 10, b"old")], 0);
        assert!(report.is_clean(), "{:?}", report.divergences);
    }

    #[test]
    fn local_lag_beyond_delta_is_reported() {
        let key = Pubkey::new_unique();
        let store = AccountStore::new();
        store.apply(update(key, 10, b"old")).unwrap();
        let report = reconcile(&store, &[snapshot(key, 20, b"new")], 5);
        assert_eq!(
            report.divergences,
            vec![Divergence::SlotLag {
                pubkey: key,
                local_slot: 10,
                remote_slot: 20,
                delta: 10,
            }]
        );
        // Within the tolerated gap is fine.
        assert!(reconcile(&store, &[snapshot(key, 14, b"new")], 5).is_clean());
    }

    #[test]
    fn unchanged_account_at_newer_finalized_slot_is_not_slot_lag() {
        let key = Pubkey::new_unique();
        let store = AccountStore::new();
        store.apply(update(key, 10, b"unchanged")).unwrap();
        let report = reconcile(&store, &[snapshot(key, 200, b"unchanged")], 5);
        assert!(report.is_clean(), "{:?}", report.divergences);
    }

    #[test]
    fn missing_keys_in_either_direction_are_reported() {
        let local_only = Pubkey::new_unique();
        let remote_only = Pubkey::new_unique();
        let store = AccountStore::new();
        store.apply(update(local_only, 10, b"a")).unwrap();
        let report = reconcile(&store, &[snapshot(remote_only, 10, b"b")], 0);
        assert!(report.divergences.contains(&Divergence::MissingLocal {
            pubkey: remote_only
        }));
        assert!(report
            .divergences
            .contains(&Divergence::MissingRemote { pubkey: local_only }));
    }
}
