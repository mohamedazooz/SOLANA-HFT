#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! State: canonical account store, freshness, fork guard, coherent snapshots.

use arb_errors::{ArbError, ArbResult, StateError};
use arb_ingestion::{is_chain_provider, AccountUpdate};
use arb_types::{AccountSnapshot, ClockContext, SnapshotRejection, SnapshotView};
use solana_pubkey::Pubkey;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use tracing::warn;

const CLOCK_SYSVAR_ID: Pubkey =
    Pubkey::from_str_const("SysvarC1ock11111111111111111111111111111111");

pub mod reconcile;

/// Ordering telemetry counters recorded by [`AccountStore`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AccountStoreOrderingStats {
    /// Updates accepted and applied to the store.
    pub applied_updates: u64,
    /// Same-slot identical or older-version updates safely ignored.
    pub duplicate_updates_ignored: u64,
    /// Out-of-order (lower-slot) updates safely ignored without overwriting newer state.
    pub out_of_order_updates_ignored: u64,
    /// Same-provider deep rewind fork rejections.
    pub fork_rejections: u64,
    /// Same-slot cross-provider byte/owner conflicts.
    pub cross_provider_conflicts: u64,
}

/// Canonical store of account snapshots with fork guard and uncertainty flag.
pub struct AccountStore {
    snapshots: RwLock<HashMap<Pubkey, AccountSnapshot>>,
    uncertain: AtomicBool,
    uncertain_reason: Mutex<Option<String>>,
    head_slot: AtomicU64,
    live_feed_active: AtomicBool,
    applied_updates: AtomicU64,
    duplicate_updates_ignored: AtomicU64,
    out_of_order_updates_ignored: AtomicU64,
    fork_rejections: AtomicU64,
    cross_provider_conflicts: AtomicU64,
}

enum ApplyRejection {
    Fork { key: Pubkey, from: u64, to: u64 },
    CrossProviderConflict { key: Pubkey, slot: u64 },
}

enum ApplyOutcome {
    Applied,
    DuplicateIgnored,
    OutOfOrderIgnored,
}

impl Default for AccountStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether a provider id denotes an HTTP snapshot source rather than a
/// live subscription. Production HTTP ids are `scanner-http-snapshot`
/// (scan_multi snapshot fetch) and `http-rpc-failover` (rpc.rs); test
/// fixtures use the `http:` prefix. WS/gRPC ids (`ws:*`, `ws-shard-*`,
/// `yellowstone-grpc`) contain none of these markers.
fn provider_id_is_http(provider_id: &str) -> bool {
    provider_id.starts_with("http") || provider_id.contains("-http-")
}

impl AccountStore {
    /// Create an empty, certain store with no snapshots and head slot 0.
    pub fn new() -> Self {
        Self {
            snapshots: RwLock::new(HashMap::new()),
            uncertain: AtomicBool::new(false),
            uncertain_reason: Mutex::new(None),
            head_slot: AtomicU64::new(0),
            live_feed_active: AtomicBool::new(false),
            applied_updates: AtomicU64::new(0),
            duplicate_updates_ignored: AtomicU64::new(0),
            out_of_order_updates_ignored: AtomicU64::new(0),
            fork_rejections: AtomicU64::new(0),
            cross_provider_conflicts: AtomicU64::new(0),
        }
    }

    /// Snapshot of monotonic update-ordering telemetry counters.
    pub fn ordering_stats(&self) -> AccountStoreOrderingStats {
        AccountStoreOrderingStats {
            applied_updates: self.applied_updates.load(Ordering::Acquire),
            duplicate_updates_ignored: self.duplicate_updates_ignored.load(Ordering::Acquire),
            out_of_order_updates_ignored: self.out_of_order_updates_ignored.load(Ordering::Acquire),
            fork_rejections: self.fork_rejections.load(Ordering::Acquire),
            cross_provider_conflicts: self.cross_provider_conflicts.load(Ordering::Acquire),
        }
    }

    /// Highest slot observed across all accepted updates.
    pub fn head_slot(&self) -> u64 {
        self.head_slot.load(Ordering::Acquire)
    }

    /// True when the store has been marked uncertain (fork, conflict,
    /// disconnect, or rebuild) and must not serve quotes.
    pub fn is_uncertain(&self) -> bool {
        self.uncertain.load(Ordering::SeqCst)
    }

    /// Reason recorded when the store first became uncertain in the
    /// current epoch, or `None` while the store is certain.
    pub fn uncertainty_reason(&self) -> Option<String> {
        self.uncertain_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Marks the live feed as healthy only after a complete HTTP snapshot has
    /// been installed. While healthy, unchanged subscribed accounts remain
    /// valid across slots; disconnects must disable this before any quote.
    pub fn set_live_feed_active(&self, active: bool) {
        self.live_feed_active.store(active, Ordering::SeqCst);
    }

    /// Public transport boundary for feed disconnects and delivery failures.
    pub fn mark_uncertain_external(&self, reason: impl Into<String>) {
        self.set_live_feed_active(false);
        self.mark_uncertain(reason.into());
    }

    /// Advance the state watermark only from a slot source whose commitment
    /// matches the account subscriptions. Do not pass processed `slotSubscribe`
    /// notifications when account subscriptions use confirmed commitment.
    pub fn observe_slot(&self, slot: u64) {
        self.head_slot.fetch_max(slot, Ordering::AcqRel);
    }

    /// Atomically replaces the canonical state with a fresh HTTP recovery
    /// snapshot. Uncertainty is cleared only after the replacement is complete.
    pub fn replace_all(&self, updates: Vec<AccountUpdate>) -> ArbResult<()> {
        if updates.is_empty() {
            return Err(ArbError::State(StateError::Uncertain));
        }
        // Serialize full replacement with concurrent uncertainty notifications.
        // A feed fault arriving during recovery must not be cleared by this snapshot.
        let mut uncertainty_guard = self
            .uncertain_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut replacement: HashMap<Pubkey, AccountSnapshot> =
            HashMap::with_capacity(updates.len());
        let mut head = 0u64;
        for update in updates {
            head = head.max(update.slot);
            let key = update.pubkey;
            let snapshot = update.into_snapshot();
            match replacement.get(&key) {
                Some(existing)
                    if (
                        snapshot.slot,
                        snapshot.write_version,
                        snapshot.received_at_ns,
                    ) <= (
                        existing.slot,
                        existing.write_version,
                        existing.received_at_ns,
                    ) => {}
                _ => {
                    replacement.insert(key, snapshot);
                }
            }
        }
        if replacement.is_empty() {
            return Err(ArbError::State(StateError::Uncertain));
        }
        let mut store_guard = self
            .snapshots
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *store_guard = replacement;
        self.head_slot.store(head, Ordering::Release);
        drop(store_guard);
        *uncertainty_guard = None;
        self.uncertain.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn mark_uncertain(&self, reason: String) {
        // Lock before publishing the flag so a concurrent replace_all cannot
        // clear a newer fault after it has installed an older recovery snapshot.
        let mut guard = self
            .uncertain_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.live_feed_active.store(false, Ordering::SeqCst);
        let newly_uncertain = guard.is_none();
        if newly_uncertain {
            *guard = Some(reason.clone());
        }
        self.uncertain.store(true, Ordering::SeqCst);
        // Emit one warning per uncertain epoch. During a prolonged WebSocket
        // outage many queued batches can arrive while unhealthy; repeating the
        // same warning for every batch creates avoidable disk and CPU pressure.
        if newly_uncertain {
            warn!(reason = %reason, "state marked uncertain");
        }
    }

    /// Enter recovery without making the existing snapshots quoteable.
    /// Uncertainty is cleared only by replace_all, after a complete HTTP
    /// snapshot has been assembled and atomically installed.
    pub fn begin_rebuild(&self) {
        self.mark_uncertain("state rebuild in progress".to_string());
    }

    /// Later packets this many slots behind the stored slot are RPC lag, not a fork.
    const RPC_SLOT_LAG_TOLERANCE: u64 = 16;
    fn snapshots_content_equal(a: &AccountSnapshot, b: &AccountUpdate) -> bool {
        a.owner == b.owner && a.data.as_ref() == b.data.as_ref()
    }

    fn same_provider_tie_break(existing: &AccountSnapshot, update: &AccountUpdate) -> bool {
        (update.received_at_ns, update.write_version)
            > (existing.received_at_ns, existing.write_version.0)
    }

    /// Cross-provider same-slot merge (`docs/adr/0004` §2).
    ///
    /// Returns `Ok(false)` to keep the stored snapshot, `Ok(true)` to apply the
    /// update, or `Err` when the store must become uncertain.
    fn merge_same_slot_cross_provider(
        existing: &AccountSnapshot,
        update: &AccountUpdate,
    ) -> ArbResult<bool> {
        if Self::snapshots_content_equal(existing, update) {
            return Ok(false);
        }

        let existing_chain = is_chain_provider(&existing.provider);
        let update_chain = is_chain_provider(&update.provider);
        if existing_chain != update_chain {
            return Ok(update_chain);
        }
        if existing_chain && update_chain {
            return Err(ArbError::State(StateError::Uncertain));
        }

        // Standard accountSubscribe updates are continuous live observations;
        // HTTP getMultipleAccounts snapshots are point-in-time recovery/quote
        // material. At the same slot, prefer WS over HTTP irrespective of local
        // receive timestamps (an HTTP response may finish after a newer WS event).
        let existing_ws = existing.provider.0.starts_with("ws:");
        let update_ws = update.provider.0.starts_with("ws:");
        if existing_ws != update_ws {
            return Ok(update_ws);
        }
        if existing_ws && update_ws && existing.provider != update.provider {
            return Err(ArbError::State(StateError::Uncertain));
        }

        let existing_key = (existing.received_at_ns, existing.write_version.0);
        let update_key = (update.received_at_ns, update.write_version);
        match update_key.cmp(&existing_key) {
            std::cmp::Ordering::Greater => Ok(true),
            std::cmp::Ordering::Less => Ok(false),
            // Identical timestamps from two non-chain feeds are not enough to
            // choose between different same-slot account bytes.
            std::cmp::Ordering::Equal => Err(ArbError::State(StateError::Uncertain)),
        }
    }

    fn apply_locked(
        store: &mut HashMap<Pubkey, AccountSnapshot>,
        update: AccountUpdate,
        max_slot: &mut u64,
    ) -> Result<ApplyOutcome, ApplyRejection> {
        let key = update.pubkey;
        match store.entry(key) {
            Entry::Occupied(mut occ) => {
                let existing = occ.get();
                if update.slot < existing.slot.0 {
                    let gap = existing.slot.0.saturating_sub(update.slot);
                    // A lower slot from another provider is a lagging source,
                    // not proof that the already-observed higher slot is a fork.
                    // Keep the higher snapshot; source coherence is enforced when
                    // a route bundle is assembled. Same-provider deep rewinds
                    // remain fork signals.
                    if update.provider != existing.provider
                        || update.received_at_ns <= existing.received_at_ns
                        || gap <= Self::RPC_SLOT_LAG_TOLERANCE
                    {
                        return Ok(ApplyOutcome::OutOfOrderIgnored);
                    }
                    return Err(ApplyRejection::Fork {
                        key,
                        from: existing.slot.0,
                        to: update.slot,
                    });
                }
                if update.slot == existing.slot.0 {
                    if update.provider == existing.provider {
                        if !Self::same_provider_tie_break(existing, &update) {
                            return Ok(ApplyOutcome::DuplicateIgnored);
                        }
                    } else {
                        match Self::merge_same_slot_cross_provider(existing, &update) {
                            Ok(false) => return Ok(ApplyOutcome::DuplicateIgnored),
                            Ok(true) => {}
                            Err(_) => {
                                return Err(ApplyRejection::CrossProviderConflict {
                                    key,
                                    slot: update.slot,
                                });
                            }
                        }
                    }
                }
                *max_slot = (*max_slot).max(update.slot);
                *occ.get_mut() = update.into_snapshot();
            }
            Entry::Vacant(vac) => {
                *max_slot = (*max_slot).max(update.slot);
                vac.insert(update.into_snapshot());
            }
        }
        Ok(ApplyOutcome::Applied)
    }

    /// Apply a batch of updates under a single write lock and head-slot update.
    pub fn apply_batch(&self, updates: impl IntoIterator<Item = AccountUpdate>) -> ArbResult<()> {
        if self.is_uncertain() {
            return Err(ArbError::State(StateError::Uncertain));
        }
        let mut max_slot = 0u64;
        let mut applied = 0u64;
        let mut dup_ignored = 0u64;
        let mut ooo_ignored = 0u64;
        let rejection = {
            let mut store = self
                .snapshots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut rejection = None;
            for update in updates {
                match Self::apply_locked(&mut store, update, &mut max_slot) {
                    Ok(ApplyOutcome::Applied) => applied = applied.saturating_add(1),
                    Ok(ApplyOutcome::DuplicateIgnored) => {
                        dup_ignored = dup_ignored.saturating_add(1);
                    }
                    Ok(ApplyOutcome::OutOfOrderIgnored) => {
                        ooo_ignored = ooo_ignored.saturating_add(1);
                    }
                    Err(err) => {
                        rejection = Some(err);
                        break;
                    }
                }
            }
            rejection
        };
        if applied > 0 {
            self.applied_updates.fetch_add(applied, Ordering::AcqRel);
        }
        if dup_ignored > 0 {
            self.duplicate_updates_ignored
                .fetch_add(dup_ignored, Ordering::AcqRel);
        }
        if ooo_ignored > 0 {
            self.out_of_order_updates_ignored
                .fetch_add(ooo_ignored, Ordering::AcqRel);
        }
        if max_slot > 0 {
            self.head_slot.fetch_max(max_slot, Ordering::AcqRel);
        }
        if let Some(err) = rejection {
            match err {
                ApplyRejection::Fork { key, from, to } => {
                    self.fork_rejections.fetch_add(1, Ordering::AcqRel);
                    self.mark_uncertain(format!("fork: {key} regressed from slot {from} to {to}"));
                    return Err(ArbError::State(StateError::ForkDetected {
                        key: key.to_string(),
                        from,
                        to,
                    }));
                }
                ApplyRejection::CrossProviderConflict { key, slot } => {
                    self.cross_provider_conflicts.fetch_add(1, Ordering::AcqRel);
                    self.mark_uncertain(format!(
                        "same-slot multi-provider conflict for {key} at slot {slot}"
                    ));
                    return Err(ArbError::State(StateError::Uncertain));
                }
            }
        }
        Ok(())
    }

    /// Apply a single update; equivalent to `apply_batch` with a
    /// one-element batch.
    pub fn apply(&self, update: AccountUpdate) -> ArbResult<()> {
        self.apply_batch(std::iter::once(update))
    }

    /// Return a clone of the stored snapshot for `key`, if one is present.
    pub fn get(&self, key: &Pubkey) -> Option<AccountSnapshot> {
        self.snapshots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    /// Remove snapshots only after the corresponding live subscriptions have
    /// been acknowledged as unsubscribed. The head slot remains monotonic.
    pub fn remove_many(&self, keys: &[Pubkey]) -> usize {
        let mut snapshots = self
            .snapshots
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        keys.iter()
            .filter(|key| snapshots.remove(key).is_some())
            .count()
    }

    /// Snapshot of all tracked keys (used by finalized reconciliation).
    pub fn keys(&self) -> Vec<Pubkey> {
        self.snapshots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }

    /// Number of account snapshots currently stored.
    pub fn len(&self) -> usize {
        self.snapshots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// True when the store holds no snapshots.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns true only when every required route dependency already has a
    /// canonical snapshot in the store. Subscription acknowledgements alone
    /// are not evidence that the initial account notification was received.
    pub fn contains_all_snapshots(&self, keys: &[Pubkey]) -> bool {
        let snapshots = self
            .snapshots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        keys.iter().all(|key| snapshots.contains_key(key))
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
        let store = self
            .snapshots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let live_feed_active = self.live_feed_active.load(Ordering::SeqCst);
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
            if !live_feed_active && age > max_staleness_slots {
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
        // A live feed does not make snapshots from different slots atomic.
        // max_slot_skew is a hard consistency bound in every transport mode.
        view.coherent(max_slot_skew).map_err(ArbError::Snapshot)?;
        Ok(view)
    }

    /// Return keys from `keys` that are missing or whose stored slot lags
    /// `target_slot` by more than `max_slot_skew`.
    pub fn lagging_keys(
        &self,
        keys: &[Pubkey],
        target_slot: arb_types::Slot,
        max_slot_skew: u64,
    ) -> Vec<Pubkey> {
        let min_acceptable_slot = target_slot.0.saturating_sub(max_slot_skew);
        let guard = self
            .snapshots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut lagging = Vec::new();
        for key in keys {
            match guard.get(key) {
                Some(snap) if snap.slot.0 >= min_acceptable_slot => {}
                _ => lagging.push(*key),
            }
        }
        lagging
    }

    /// Reject an RPC snapshot that cannot safely represent the current live
    /// state. RPC account responses do not expose write_version, so a same-slot
    /// disagreement with a chain-provider update is ambiguous and must fail
    /// closed rather than overwrite or quote against the RPC copy.
    pub fn validate_rpc_snapshot_view(&self, view: &SnapshotView) -> ArbResult<()> {
        let max_head_lag = if self.live_feed_active.load(Ordering::SeqCst) {
            0
        } else {
            Self::RPC_SLOT_LAG_TOLERANCE
        };
        self.validate_rpc_snapshot_view_with_head_lag(view, max_head_lag)
    }

    /// Validate a coherent HTTP fallback for a route. The RPC response is a
    /// point-in-time snapshot; live WS updates that arrive after its context
    /// slot are acceptable only inside the same configured staleness window.
    /// Same-slot disagreement remains ambiguous (RPC has no write_version)
    /// and is always rejected.
    pub fn validate_rpc_snapshot_view_for_route(
        &self,
        view: &SnapshotView,
        max_staleness_slots: u64,
        _route_dependencies_fully_observed: bool,
    ) -> ArbResult<()> {
        self.validate_rpc_snapshot_view_with_head_lag(view, max_staleness_slots)
    }

    fn validate_rpc_snapshot_view_with_head_lag(
        &self,
        view: &SnapshotView,
        max_head_lag: u64,
    ) -> ArbResult<()> {
        if self.is_uncertain() {
            return Err(ArbError::State(StateError::Uncertain));
        }
        let head = self.head_slot();
        let rpc_slot = view.clock.slot.0;
        if rpc_slot.saturating_add(max_head_lag) < head {
            return Err(ArbError::Snapshot(SnapshotRejection::Stale {
                age_slots: head.saturating_sub(rpc_slot),
            }));
        }

        let snapshots = self
            .snapshots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for key in view.keys() {
            let Some(rpc_snapshot) = view.get(key) else {
                continue;
            };
            let Some(live_snapshot) = snapshots.get(key) else {
                continue;
            };
            if live_snapshot.slot.0 > rpc_slot {
                let account_lag = live_snapshot.slot.0.saturating_sub(rpc_slot);
                if account_lag > max_head_lag {
                    return Err(ArbError::Snapshot(SnapshotRejection::Stale {
                        age_slots: account_lag,
                    }));
                }
            }
            if live_snapshot.slot.0 == rpc_slot
                && (live_snapshot.owner != rpc_snapshot.owner
                    || live_snapshot.data_digest() != rpc_snapshot.data_digest())
            {
                // RPC does not expose write_version. A same-slot disagreement
                // is therefore ambiguous even if the WS provider also omitted
                // write_version; never choose one copy heuristically.
                return Err(ArbError::State(StateError::Uncertain));
            }
        }
        if self.is_uncertain() {
            return Err(ArbError::State(StateError::Uncertain));
        }
        Ok(())
    }

    /// Cache a coherent RPC snapshot without replacing unrelated routes.
    /// Older snapshots are left out when the live head has advanced beyond the
    /// bounded RPC-lag window; they must never overwrite newer WS state.
    pub fn cache_snapshot_view(&self, view: &SnapshotView) -> ArbResult<()> {
        if self.is_uncertain() {
            return Err(ArbError::State(StateError::Uncertain));
        }
        let head = self.head_slot();
        let updates = view
            .keys()
            .filter_map(|key| view.get(key))
            .filter(|snapshot| snapshot.slot.0.saturating_add(Self::RPC_SLOT_LAG_TOLERANCE) >= head)
            .map(|snapshot| AccountUpdate {
                pubkey: snapshot.pubkey,
                owner: snapshot.owner,
                data: std::sync::Arc::clone(&snapshot.data),
                slot: snapshot.slot.0,
                write_version: snapshot.write_version.0,
                provider: snapshot.provider.clone(),
                received_at_ns: snapshot.received_at_ns,
            })
            .collect::<Vec<_>>();
        if updates.is_empty() {
            return Ok(());
        }
        self.apply_batch(updates)
    }

    /// Replace the store after a complete same-context RPC recovery snapshot.
    pub fn replace_from_snapshot_view(&self, view: &SnapshotView) -> ArbResult<()> {
        let observed_head = self.head_slot();
        if view.clock.slot.0 < observed_head {
            return Err(ArbError::Snapshot(SnapshotRejection::Stale {
                age_slots: observed_head.saturating_sub(view.clock.slot.0),
            }));
        }
        let updates = view
            .keys()
            .filter_map(|key| view.get(key))
            .map(|snapshot| AccountUpdate {
                pubkey: snapshot.pubkey,
                owner: snapshot.owner,
                data: std::sync::Arc::clone(&snapshot.data),
                slot: snapshot.slot.0,
                write_version: snapshot.write_version.0,
                provider: snapshot.provider.clone(),
                received_at_ns: snapshot.received_at_ns,
            })
            .collect::<Vec<_>>();
        self.replace_all(updates)
    }

    /// Replace the store while allowing a bounded difference between the RPC
    /// context and the newest account update observed across WS providers.
    /// This is used only for watermark recovery; route snapshots still enforce
    /// per-account freshness and exact same-slot coherence before quoting.
    pub fn replace_from_snapshot_view_with_max_head_lag(
        &self,
        view: &SnapshotView,
        max_head_lag: u64,
    ) -> ArbResult<()> {
        let clock_key = CLOCK_SYSVAR_ID;
        let clock_snapshot =
            view.get(&clock_key)
                .ok_or(ArbError::Snapshot(SnapshotRejection::Missing {
                    pubkey: clock_key,
                }))?;
        if view.len() != 1 || clock_snapshot.data.len() < 8 {
            return Err(ArbError::State(StateError::Uncertain));
        }
        let sysvar_slot = u64::from_le_bytes(
            clock_snapshot.data[..8]
                .try_into()
                .map_err(|_| ArbError::State(StateError::Uncertain))?,
        );
        if sysvar_slot != view.clock.slot.0 || clock_snapshot.slot.0 != view.clock.slot.0 {
            return Err(ArbError::State(StateError::Uncertain));
        }
        let observed_head = self.head_slot();
        if view.clock.slot.0.saturating_add(max_head_lag) < observed_head {
            return Err(ArbError::Snapshot(SnapshotRejection::Stale {
                age_slots: observed_head.saturating_sub(view.clock.slot.0),
            }));
        }
        let updates = view
            .keys()
            .filter_map(|key| view.get(key))
            .map(|snapshot| AccountUpdate {
                pubkey: snapshot.pubkey,
                owner: snapshot.owner,
                data: std::sync::Arc::clone(&snapshot.data),
                slot: snapshot.slot.0,
                write_version: snapshot.write_version.0,
                provider: snapshot.provider.clone(),
                received_at_ns: snapshot.received_at_ns,
            })
            .collect::<Vec<_>>();
        self.replace_all(updates)
    }

    /// Build a same-slot immutable view from live state only when every key
    /// has delivered an actual accountNotification in the current healthy WS
    /// epoch. Subscription acknowledgements alone are insufficient: the
    /// initial payload establishes the baseline, and continuous delivery then
    /// proves unchanged accounts have not missed an intervening write.
    pub fn bundle_live(
        &self,
        keys: &[Pubkey],
        optional_keys: &[Pubkey],
        clock_sysvar: &Pubkey,
        observed_account_notifications: &HashSet<Pubkey>,
        max_staleness_slots: u64,
    ) -> ArbResult<SnapshotView> {
        if self.is_uncertain() || !self.live_feed_active.load(Ordering::SeqCst) {
            return Err(ArbError::State(StateError::Uncertain));
        }
        let optional = optional_keys.iter().copied().collect::<HashSet<_>>();
        if keys.is_empty()
            || !keys.contains(clock_sysvar)
            || optional.contains(clock_sysvar)
            || !observed_account_notifications.contains(clock_sysvar)
        {
            return Err(ArbError::State(StateError::Uncertain));
        }
        let store = self
            .snapshots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let clock_snapshot =
            store
                .get(clock_sysvar)
                .ok_or(ArbError::Snapshot(SnapshotRejection::Missing {
                    pubkey: *clock_sysvar,
                }))?;
        if clock_snapshot.data.len() < 40 {
            return Err(ArbError::Decode(arb_errors::DecodeError::TooShort {
                need: 40,
                got: clock_snapshot.data.len(),
            }));
        }
        let clock_slot = clock_snapshot.slot.0;
        let sysvar_slot =
            u64::from_le_bytes(clock_snapshot.data[0..8].try_into().map_err(|_| {
                ArbError::Decode(arb_errors::DecodeError::Malformed {
                    field: "clock.slot",
                    reason: "expected 8-byte little-endian slot".into(),
                })
            })?);
        // The store head may be a newer update from another WS shard/provider.
        // Keep the Clock payload internally consistent and bound its lag from
        // that global watermark; route accounts must still align to this Clock
        // slot exactly below.
        let head_slot = self.head_slot();
        let clock_age = head_slot.saturating_sub(clock_slot);
        if sysvar_slot != clock_slot {
            tracing::debug!(
                clock_slot,
                sysvar_slot,
                "Clock sysvar payload disagrees with its account update slot"
            );
            return Err(ArbError::State(StateError::Uncertain));
        }
        if clock_age > max_staleness_slots {
            return Err(ArbError::Snapshot(SnapshotRejection::Stale {
                age_slots: clock_age,
            }));
        }
        let epoch = u64::from_le_bytes(clock_snapshot.data[16..24].try_into().map_err(|_| {
            ArbError::Decode(arb_errors::DecodeError::Malformed {
                field: "clock.epoch",
                reason: "expected 8-byte little-endian epoch".into(),
            })
        })?);
        let unix_timestamp =
            i64::from_le_bytes(clock_snapshot.data[32..40].try_into().map_err(|_| {
                ArbError::Decode(arb_errors::DecodeError::Malformed {
                    field: "clock.unix_timestamp",
                    reason: "expected 8-byte little-endian unix_timestamp".into(),
                })
            })?);
        let clock = ClockContext {
            slot: arb_types::Slot(clock_slot),
            epoch,
            unix_timestamp,
        };
        let mut entries = HashMap::with_capacity(keys.len());
        for key in keys {
            let is_optional = optional.contains(key);
            if is_optional && !observed_account_notifications.contains(key) {
                continue;
            }
            let Some(mut snapshot) = store.get(key).cloned() else {
                if is_optional {
                    continue;
                }
                return Err(ArbError::Snapshot(SnapshotRejection::Missing {
                    pubkey: *key,
                }));
            };
            if !observed_account_notifications.contains(key) {
                if is_optional {
                    continue;
                }
                return Err(ArbError::State(StateError::Uncertain));
            }
            // Defense-in-depth (RUN14): an HTTP-fetched snapshot is not a
            // live accountNotification, even if a caller mistakenly seeded
            // the observed set from subscriptions/hydration. Likewise a
            // snapshot from *after* the clock slot cannot be restamped
            // backwards. Both fall back to the slot-spread-checked
            // `bundle` path in the engine instead of a fake 0-skew view.
            let provider_is_http = provider_id_is_http(&snapshot.provider.0);
            if provider_is_http || snapshot.slot.0 > clock.slot.0 {
                if is_optional {
                    continue;
                }
                tracing::debug!(
                    pubkey = %key,
                    provider = %snapshot.provider.0,
                    snapshot_slot = snapshot.slot.0,
                    clock_slot = clock.slot.0,
                    "bundle_live: snapshot is not a live-notification payload at or before clock slot"
                );
                return Err(ArbError::State(StateError::Uncertain));
            }
            snapshot.slot = clock.slot;
            entries.insert(*key, snapshot);
        }
        let view = SnapshotView::new(clock, entries);
        view.coherent(0).map_err(ArbError::Snapshot)?;
        Ok(view)
    }

    /// Like [`AccountStore::bundle_live`], but keys present in `static_keys`
    /// (immutable accounts such as SPL Token mints or `AmmConfig`/`Global`
    /// config accounts, as classified by the caller) may be satisfied by an
    /// HTTP-fetched snapshot at or before the Clock slot, without a live
    /// accountNotification in `observed_account_notifications`.
    ///
    /// Every other (dynamic) key — pool state, vaults, tick/bin arrays,
    /// Kamino reserves, and the Clock sysvar itself — keeps the exact
    /// `bundle_live` contract: observed live notification, non-HTTP
    /// provider, snapshot slot at or before the Clock slot. The Clock
    /// sysvar is always dynamic here, even if a caller mistakenly lists it
    /// in `static_keys`. Static snapshots are restamped to the Clock slot
    /// exactly like live ones; that is only sound because the caller
    /// asserts the account bytes are immutable, so an older snapshot proves
    /// the current bytes. Misclassifying a mutable account as static would
    /// therefore be a caller bug and must never be done for pool/reserve/
    /// vault/array accounts.
    pub fn bundle_live_with_static(
        &self,
        keys: &[Pubkey],
        optional_keys: &[Pubkey],
        clock_sysvar: &Pubkey,
        observed_account_notifications: &HashSet<Pubkey>,
        static_keys: &HashSet<Pubkey>,
        max_staleness_slots: u64,
    ) -> ArbResult<SnapshotView> {
        if self.is_uncertain() || !self.live_feed_active.load(Ordering::SeqCst) {
            return Err(ArbError::State(StateError::Uncertain));
        }
        let optional = optional_keys.iter().copied().collect::<HashSet<_>>();
        if keys.is_empty()
            || !keys.contains(clock_sysvar)
            || optional.contains(clock_sysvar)
            || !observed_account_notifications.contains(clock_sysvar)
        {
            return Err(ArbError::State(StateError::Uncertain));
        }
        let store = self
            .snapshots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let clock_snapshot =
            store
                .get(clock_sysvar)
                .ok_or(ArbError::Snapshot(SnapshotRejection::Missing {
                    pubkey: *clock_sysvar,
                }))?;
        if clock_snapshot.data.len() < 40 {
            return Err(ArbError::Decode(arb_errors::DecodeError::TooShort {
                need: 40,
                got: clock_snapshot.data.len(),
            }));
        }
        let clock_slot = clock_snapshot.slot.0;
        let sysvar_slot =
            u64::from_le_bytes(clock_snapshot.data[0..8].try_into().map_err(|_| {
                ArbError::Decode(arb_errors::DecodeError::Malformed {
                    field: "clock.slot",
                    reason: "expected 8-byte little-endian slot".into(),
                })
            })?);
        let head_slot = self.head_slot();
        let clock_age = head_slot.saturating_sub(clock_slot);
        if sysvar_slot != clock_slot {
            tracing::debug!(
                clock_slot,
                sysvar_slot,
                "Clock sysvar payload disagrees with its account update slot"
            );
            return Err(ArbError::State(StateError::Uncertain));
        }
        if clock_age > max_staleness_slots {
            return Err(ArbError::Snapshot(SnapshotRejection::Stale {
                age_slots: clock_age,
            }));
        }
        let epoch = u64::from_le_bytes(clock_snapshot.data[16..24].try_into().map_err(|_| {
            ArbError::Decode(arb_errors::DecodeError::Malformed {
                field: "clock.epoch",
                reason: "expected 8-byte little-endian epoch".into(),
            })
        })?);
        let unix_timestamp =
            i64::from_le_bytes(clock_snapshot.data[32..40].try_into().map_err(|_| {
                ArbError::Decode(arb_errors::DecodeError::Malformed {
                    field: "clock.unix_timestamp",
                    reason: "expected 8-byte little-endian unix_timestamp".into(),
                })
            })?);
        let clock = ClockContext {
            slot: arb_types::Slot(clock_slot),
            epoch,
            unix_timestamp,
        };
        let mut entries = HashMap::with_capacity(keys.len());
        for key in keys {
            let is_optional = optional.contains(key);
            // The Clock sysvar is dynamic by definition (see doc comment).
            let is_static = key != clock_sysvar && static_keys.contains(key);
            if is_optional && !is_static && !observed_account_notifications.contains(key) {
                continue;
            }
            let Some(mut snapshot) = store.get(key).cloned() else {
                if is_optional {
                    continue;
                }
                return Err(ArbError::Snapshot(SnapshotRejection::Missing {
                    pubkey: *key,
                }));
            };
            if !is_static && !observed_account_notifications.contains(key) {
                if is_optional {
                    continue;
                }
                return Err(ArbError::State(StateError::Uncertain));
            }
            if is_static {
                // HTTP snapshots are admissible only for static keys, and
                // never from after the Clock slot (no restamping the future).
                if snapshot.slot.0 > clock.slot.0 {
                    if is_optional {
                        continue;
                    }
                    tracing::debug!(
                        pubkey = %key,
                        snapshot_slot = snapshot.slot.0,
                        clock_slot = clock.slot.0,
                        "bundle_live_with_static: static snapshot is after clock slot"
                    );
                    return Err(ArbError::State(StateError::Uncertain));
                }
            } else {
                // Dynamic keys mirror bundle_live exactly: an HTTP-fetched
                // snapshot is not a live accountNotification, and a snapshot
                // from after the clock slot cannot be restamped backwards.
                let provider_is_http = provider_id_is_http(&snapshot.provider.0);
                if provider_is_http || snapshot.slot.0 > clock.slot.0 {
                    if is_optional {
                        continue;
                    }
                    tracing::debug!(
                        pubkey = %key,
                        provider = %snapshot.provider.0,
                        snapshot_slot = snapshot.slot.0,
                        clock_slot = clock.slot.0,
                        "bundle_live_with_static: dynamic snapshot is not a live-notification payload at or before clock slot"
                    );
                    return Err(ArbError::State(StateError::Uncertain));
                }
            }
            snapshot.slot = clock.slot;
            entries.insert(*key, snapshot);
        }
        let view = SnapshotView::new(clock, entries);
        view.coherent(0).map_err(ArbError::Snapshot)?;
        Ok(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::{ProviderId, Slot, UnixTimestampNs, WriteVersion};

    fn update_with_provider(
        pubkey: Pubkey,
        slot: u64,
        wv: u64,
        provider: &str,
        data_byte: u8,
        received_at_ns: u64,
    ) -> AccountUpdate {
        AccountUpdate {
            pubkey,
            owner: Pubkey::default(),
            data: std::sync::Arc::from(vec![data_byte; 8].into_boxed_slice()),
            slot,
            write_version: wv,
            provider: ProviderId::new(provider),
            received_at_ns: UnixTimestampNs(received_at_ns),
        }
    }

    fn update(pubkey: Pubkey, slot: u64, wv: u64) -> AccountUpdate {
        update_with_provider(pubkey, slot, wv, "test", 7, 0)
    }

    fn clock(slot: u64) -> ClockContext {
        ClockContext {
            slot: Slot(slot),
            epoch: 0,
            unix_timestamp: 0,
        }
    }

    #[test]
    fn contains_all_snapshots_requires_every_required_route_dependency() {
        let store = AccountStore::new();
        let first = Pubkey::new_unique();
        let second = Pubkey::new_unique();

        assert!(!store.contains_all_snapshots(&[first, second]));
        store.apply(update(first, 10, 1)).unwrap();
        assert!(!store.contains_all_snapshots(&[first, second]));
        store.apply(update(second, 10, 1)).unwrap();
        assert!(store.contains_all_snapshots(&[first, second]));
        assert!(store.contains_all_snapshots(&[first]));
        assert!(store.contains_all_snapshots(&[]));
    }

    #[test]
    fn remove_many_releases_only_requested_snapshots_without_rewinding_head() {
        let store = AccountStore::new();
        let keep = Pubkey::new_unique();
        let release_a = Pubkey::new_unique();
        let release_b = Pubkey::new_unique();
        store.apply(update(keep, 40, 1)).unwrap();
        store.apply(update(release_a, 45, 1)).unwrap();
        store.apply(update(release_b, 50, 1)).unwrap();

        assert_eq!(store.remove_many(&[release_a, release_b, release_b]), 2);
        assert!(store.get(&keep).is_some());
        assert!(store.get(&release_a).is_none());
        assert!(store.get(&release_b).is_none());
        assert_eq!(store.head_slot(), 50);
        assert!(matches!(
            store.bundle(&[release_a], clock(50), 0, 0),
            Err(ArbError::Snapshot(SnapshotRejection::Missing { pubkey })) if pubkey == release_a
        ));
        assert_eq!(store.remove_many(&[release_a, release_b]), 0);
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
        store.apply(update(a, 40, 1)).unwrap();
        let mut regression = update(a, 10, 9);
        // A lower-slot notification received after the current snapshot is a
        // fork signal; one received earlier is a delayed PubSub delivery and
        // is intentionally ignored (covered by the test below).
        regression.received_at_ns = UnixTimestampNs(1);
        assert!(matches!(
            store.apply(regression),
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
        // Entering rebuild keeps old state unquoteable. Only a complete
        // replacement snapshot may clear uncertainty.
        store.begin_rebuild();
        assert!(store.is_uncertain());
        assert!(matches!(
            store.apply(update(a, 41, 2)),
            Err(ArbError::State(StateError::Uncertain))
        ));
        assert!(matches!(
            store.bundle(&[a], clock(41), 0, 5),
            Err(ArbError::State(StateError::Uncertain))
        ));
        store
            .replace_all(vec![update_with_provider(a, 41, 2, "http:recovery", 8, 2)])
            .unwrap();
        assert!(!store.is_uncertain());
        assert!(store.bundle(&[a], clock(41), 0, 0).is_ok());
    }

    #[test]
    fn lower_slot_from_another_provider_is_ignored_as_lagging_data() {
        let store = AccountStore::new();
        let account = Pubkey::new_unique();
        store
            .apply(update_with_provider(account, 40, 1, "ws:primary", 7, 10))
            .unwrap();

        store
            .apply(update_with_provider(
                account,
                10,
                2,
                "http:lagging-fallback",
                9,
                11,
            ))
            .unwrap();

        assert!(!store.is_uncertain());
        assert_eq!(store.head_slot(), 40);
        let current = store.get(&account).expect("higher-slot snapshot remains");
        assert_eq!(current.slot, Slot(40));
        assert_eq!(current.data.as_ref(), &[7; 8]);
    }

    #[test]
    fn live_feed_never_bypasses_zero_slot_skew() {
        let store = AccountStore::new();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        store.apply(update(a, 10, 1)).unwrap();
        store.apply(update(b, 10, 1)).unwrap();
        store.set_live_feed_active(true);
        store.apply(update(a, 100, 2)).unwrap();

        // A subscribed but unchanged account can still have an older update
        // slot. Live-feed health must not misrepresent that mixed-slot bundle
        // as a same-slot snapshot.
        assert!(matches!(
            store.bundle(&[a, b], clock(100), 0, 0),
            Err(ArbError::Snapshot(SnapshotRejection::Incoherent {
                spread_slots: 90
            }))
        ));

        // A caller may explicitly permit a bounded spread, but zero remains
        // strict even while the WebSocket feed is active.
        assert!(store.bundle(&[a, b], clock(100), 90, 0).is_ok());
    }

    #[test]
    fn begin_rebuild_keeps_old_snapshots_unquoteable_until_replace_all() {
        let store = AccountStore::new();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        store.apply(update(a, 10, 1)).unwrap();
        store.apply(update(b, 10, 1)).unwrap();
        store.set_live_feed_active(true);

        store.mark_uncertain_external("detected fork");
        store.begin_rebuild();

        assert!(store.is_uncertain());
        assert_eq!(
            store.uncertainty_reason().as_deref(),
            Some("detected fork"),
            "the original failure reason must survive recovery entry"
        );
        assert!(matches!(
            store.bundle(&[a, b], clock(10), 0, u64::MAX),
            Err(ArbError::State(StateError::Uncertain))
        ));

        store
            .replace_all(vec![
                update_with_provider(a, 11, 2, "http:recovery", 8, 11),
                update_with_provider(b, 11, 2, "http:recovery", 9, 11),
            ])
            .unwrap();
        assert!(!store.is_uncertain());
        assert!(!store.live_feed_active.load(Ordering::SeqCst));
        let view = store.bundle(&[a, b], clock(11), 0, 0).unwrap();
        assert_eq!(view.get(&a).unwrap().slot.0, 11);
        assert_eq!(view.get(&b).unwrap().slot.0, 11);
    }

    #[test]
    fn replace_all_recovers_uncertain_state_atomically() {
        let store = AccountStore::new();
        let a = Pubkey::new_unique();
        store.apply(update(a, 20, 1)).unwrap();
        store.mark_uncertain_external("WebSocket disconnected");
        assert!(store.is_uncertain());
        store.replace_all(vec![update(a, 25, 1)]).unwrap();
        assert!(!store.is_uncertain());
        assert_eq!(store.head_slot(), 25);
        store.set_live_feed_active(true);
        assert!(store.bundle(&[a], clock(25), 0, 0).is_ok());
    }

    #[test]
    fn delayed_lower_slot_update_is_ignored_but_newer_regression_is_a_fork() {
        let store = AccountStore::new();
        let a = Pubkey::new_unique();
        let mut current = update(a, 20, 1);
        current.received_at_ns = UnixTimestampNs(20);
        store.apply(current).unwrap();

        let mut delayed = update(a, 19, 99);
        delayed.received_at_ns = UnixTimestampNs(19);
        assert!(store.apply(delayed).is_ok());
        assert_eq!(store.get(&a).unwrap().slot, Slot(20));

        let mut lag = update(a, 19, 100);
        lag.received_at_ns = UnixTimestampNs(21);
        assert!(store.apply(lag).is_ok());
        assert!(!store.is_uncertain());
        assert_eq!(store.get(&a).unwrap().slot, Slot(20));

        let mut regression = update(a, 3, 101);
        regression.received_at_ns = UnixTimestampNs(22);
        assert!(matches!(
            store.apply(regression),
            Err(ArbError::State(StateError::ForkDetected { .. }))
        ));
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

    #[test]
    fn chain_provider_wins_over_local_at_same_slot_despite_higher_local_seq() {
        let store = AccountStore::new();
        let key = Pubkey::new_unique();
        store
            .apply(update_with_provider(
                key,
                100,
                1_000,
                "yellowstone-grpc",
                1,
                10,
            ))
            .unwrap();
        let ws_newer_bytes = update_with_provider(key, 100, 2, "ws-shard-0", 9, 20);
        assert!(store.apply(ws_newer_bytes).is_ok());
        let snap = store.get(&key).unwrap();
        assert_eq!(snap.write_version.0, 1_000);
        assert_eq!(snap.provider.0.as_ref(), "yellowstone-grpc");
        assert_eq!(
            snap.data_digest(),
            AccountSnapshot {
                pubkey: key,
                owner: Pubkey::default(),
                data: std::sync::Arc::from(vec![1u8; 8].into_boxed_slice()),
                slot: Slot(100),
                write_version: WriteVersion(1_000),
                provider: ProviderId::new("yellowstone-grpc"),
                received_at_ns: UnixTimestampNs(10),
            }
            .data_digest()
        );
    }

    #[test]
    fn identical_cross_provider_same_slot_is_duplicate() {
        let store = AccountStore::new();
        let key = Pubkey::new_unique();
        store
            .apply(update_with_provider(key, 50, 7, "yellowstone-grpc", 3, 1))
            .unwrap();
        assert!(store
            .apply(update_with_provider(key, 50, 99, "ws-shard-1", 3, 2))
            .is_ok());
        assert_eq!(store.get(&key).unwrap().write_version.0, 7);
    }

    #[test]
    fn same_slot_websocket_update_wins_over_later_http_snapshot_timestamp() {
        let store = AccountStore::new();
        let key = Pubkey::new_unique();
        store
            .apply(update_with_provider(key, 12, 0, "ws:helius", 7, 10))
            .unwrap();
        // HTTP completed later, but it is not a continuous account feed and
        // must not overwrite the already observed same-slot WebSocket state.
        store
            .apply(update_with_provider(
                key,
                12,
                0,
                "scanner-http-snapshot",
                3,
                99,
            ))
            .unwrap();
        let snapshot = store.get(&key).unwrap();
        assert_eq!(snapshot.data.as_ref(), &[7; 8]);
        assert_eq!(snapshot.provider.0.as_ref(), "ws:helius");
        assert!(!store.is_uncertain());
    }

    #[test]
    fn same_slot_websocket_update_replaces_http_bootstrap_snapshot() {
        let store = AccountStore::new();
        let key = Pubkey::new_unique();
        store
            .apply(update_with_provider(
                key,
                12,
                0,
                "scanner-http-snapshot",
                3,
                99,
            ))
            .unwrap();
        store
            .apply(update_with_provider(key, 12, 0, "ws:helius", 7, 10))
            .unwrap();
        let snapshot = store.get(&key).unwrap();
        assert_eq!(snapshot.data.as_ref(), &[7; 8]);
        assert_eq!(snapshot.provider.0.as_ref(), "ws:helius");
        assert!(!store.is_uncertain());
    }

    #[test]
    fn conflicting_same_slot_updates_from_two_websocket_providers_fail_closed() {
        let store = AccountStore::new();
        let key = Pubkey::new_unique();
        store
            .apply(update_with_provider(key, 12, 0, "ws:helius", 3, 1))
            .unwrap();
        assert!(matches!(
            store.apply(update_with_provider(key, 12, 1, "ws:alchemy", 4, 2)),
            Err(ArbError::State(StateError::Uncertain))
        ));
        assert!(store.is_uncertain());
    }

    #[test]
    fn dual_chain_same_slot_conflict_marks_uncertain() {
        let store = AccountStore::new();
        let key = Pubkey::new_unique();
        store
            .apply(update_with_provider(key, 12, 1, "yellowstone-grpc", 1, 1))
            .unwrap();
        let geyser = update_with_provider(key, 12, 2, "geyser", 2, 2);
        assert!(matches!(
            store.apply(geyser),
            Err(ArbError::State(StateError::Uncertain))
        ));
        assert!(store.is_uncertain());
    }

    #[test]
    fn observe_slot_advances_head_slot_monotonically() {
        let store = AccountStore::new();
        store.observe_slot(100);
        assert_eq!(store.head_slot(), 100);
        store.observe_slot(95);
        assert_eq!(store.head_slot(), 100);
        store.observe_slot(105);
        assert_eq!(store.head_slot(), 105);
    }

    #[test]
    fn repeated_external_faults_preserve_the_first_uncertainty_reason() {
        let store = AccountStore::new();
        store.mark_uncertain_external("first WebSocket disconnect");
        store.mark_uncertain_external("repeated unhealthy batch");
        assert!(store.is_uncertain());
        assert_eq!(
            store.uncertainty_reason().as_deref(),
            Some("first WebSocket disconnect")
        );
    }

    #[test]
    fn recovery_snapshot_cannot_roll_back_observed_ws_head() {
        let store = AccountStore::new();
        store.observe_slot(101);
        let key = Pubkey::new_unique();
        let stale_snapshot = AccountSnapshot {
            pubkey: key,
            owner: Pubkey::default(),
            data: std::sync::Arc::from(vec![7u8; 8].into_boxed_slice()),
            slot: Slot(100),
            write_version: WriteVersion(0),
            provider: ProviderId::new("rpc"),
            received_at_ns: UnixTimestampNs(1),
        };
        let stale_view = SnapshotView::new(clock(100), HashMap::from([(key, stale_snapshot)]));
        assert!(store.replace_from_snapshot_view(&stale_view).is_err());
        assert_eq!(store.head_slot(), 101);

        let current_snapshot = AccountSnapshot {
            pubkey: key,
            owner: Pubkey::default(),
            data: std::sync::Arc::from(vec![8u8; 8].into_boxed_slice()),
            slot: Slot(101),
            write_version: WriteVersion(0),
            provider: ProviderId::new("rpc"),
            received_at_ns: UnixTimestampNs(2),
        };
        let current_view = SnapshotView::new(clock(101), HashMap::from([(key, current_snapshot)]));
        assert!(store.replace_from_snapshot_view(&current_view).is_ok());
        assert_eq!(store.head_slot(), 101);
        assert!(!store.is_uncertain());
    }

    #[test]
    fn live_bundle_restamps_unchanged_observed_accounts_at_clock_slot() {
        let store = AccountStore::new();
        let clock_key = Pubkey::new_unique();
        let pool_key = Pubkey::new_unique();

        let mut pool_update = update(pool_key, 10, 1);
        pool_update.received_at_ns = UnixTimestampNs(10);
        let mut clock_update = update(clock_key, 12, 1);
        let mut clock_data = vec![0u8; 40];
        clock_data[..8].copy_from_slice(&12u64.to_le_bytes());
        clock_data[16..24].copy_from_slice(&7u64.to_le_bytes());
        clock_data[32..40].copy_from_slice(&1_700_000_012i64.to_le_bytes());
        clock_update.data = std::sync::Arc::from(clock_data.into_boxed_slice());
        store.apply_batch([pool_update, clock_update]).unwrap();
        store.set_live_feed_active(true);

        // These keys represent accepted accountNotification payloads,
        // not merely successful subscription acknowledgements.
        let observed = HashSet::from([clock_key, pool_key]);
        let view = store
            .bundle_live(&[clock_key, pool_key], &[], &clock_key, &observed, 0)
            .unwrap();
        assert_eq!(view.clock.slot, Slot(12));
        assert_eq!(view.clock.epoch, 7);
        assert_eq!(view.clock.unix_timestamp, 1_700_000_012);
        assert_eq!(view.get(&pool_key).unwrap().slot, Slot(12));
        assert_eq!(view.get(&clock_key).unwrap().slot, Slot(12));
        assert!(view.coherent(0).is_ok());

        let incomplete = HashSet::from([clock_key]);
        assert!(store
            .bundle_live(&[clock_key, pool_key], &[], &clock_key, &incomplete, 0)
            .is_err());

        let absent_optional = Pubkey::new_unique();
        let optional_view = store
            .bundle_live(
                &[clock_key, pool_key, absent_optional],
                &[absent_optional],
                &clock_key,
                &observed,
                0,
            )
            .unwrap();
        assert!(optional_view.get(&absent_optional).is_none());
    }

    #[test]
    fn live_bundle_allows_bounded_global_head_lag_when_route_accounts_are_coherent() {
        let store = AccountStore::new();
        let clock_key = Pubkey::new_unique();
        let pool_key = Pubkey::new_unique();
        let unrelated_key = Pubkey::new_unique();
        let mut clock_update = update(clock_key, 100, 1);
        let mut clock_data = vec![0u8; 40];
        clock_data[..8].copy_from_slice(&100u64.to_le_bytes());
        clock_data[16..24].copy_from_slice(&7u64.to_le_bytes());
        clock_data[32..40].copy_from_slice(&1_700_000_100i64.to_le_bytes());
        clock_update.data = std::sync::Arc::from(clock_data.into_boxed_slice());
        store
            .apply_batch([
                update(pool_key, 100, 1),
                clock_update,
                update(unrelated_key, 104, 1),
            ])
            .unwrap();
        store.set_live_feed_active(true);
        let observed = HashSet::from([clock_key, pool_key]);

        let coherent = store
            .bundle_live(&[clock_key, pool_key], &[], &clock_key, &observed, 4)
            .unwrap();
        assert_eq!(coherent.clock.slot, Slot(100));
        assert!(coherent.coherent(0).is_ok());
        assert!(matches!(
            store.bundle_live(&[clock_key, pool_key], &[], &clock_key, &observed, 0),
            Err(ArbError::Snapshot(SnapshotRejection::Stale {
                age_slots: 4
            }))
        ));
    }

    #[test]
    fn live_bundle_rejects_http_provider_snapshot_even_if_observed() {
        // RUN14 regression: a caller seeding the observed set from
        // subscriptions/HTTP hydration must not get a fake 0-skew live
        // bundle for HTTP-fetched snapshots; they fall back to the
        // slot-spread-checked `bundle` path.
        let store = AccountStore::new();
        let clock_key = Pubkey::new_unique();
        let pool_key = Pubkey::new_unique();
        let mut pool_update = update_with_provider(pool_key, 10, 1, "http:rpc.example", 7, 0);
        pool_update.received_at_ns = UnixTimestampNs(10);
        let mut clock_update = update(clock_key, 12, 1);
        let mut clock_data = vec![0u8; 40];
        clock_data[..8].copy_from_slice(&12u64.to_le_bytes());
        clock_data[16..24].copy_from_slice(&7u64.to_le_bytes());
        clock_data[32..40].copy_from_slice(&1_700_000_012i64.to_le_bytes());
        clock_update.data = std::sync::Arc::from(clock_data.into_boxed_slice());
        store.apply_batch([pool_update, clock_update]).unwrap();
        store.set_live_feed_active(true);
        let observed = HashSet::from([clock_key, pool_key]);
        assert!(matches!(
            store.bundle_live(&[clock_key, pool_key], &[], &clock_key, &observed, 0),
            Err(ArbError::State(StateError::Uncertain))
        ));
    }

    fn clock_update_with_provider(key: Pubkey, slot: u64, provider: &str) -> AccountUpdate {
        let mut update = update_with_provider(key, slot, 1, provider, 0, 0);
        let mut data = vec![0u8; 40];
        data[..8].copy_from_slice(&slot.to_le_bytes());
        data[16..24].copy_from_slice(&7u64.to_le_bytes());
        data[32..40].copy_from_slice(&1_700_000_012i64.to_le_bytes());
        update.data = std::sync::Arc::from(data.into_boxed_slice());
        update
    }

    #[test]
    fn live_bundle_with_static_allows_http_static_but_not_dynamic() {
        let store = AccountStore::new();
        let clock_key = Pubkey::new_unique();
        let pool_key = Pubkey::new_unique();
        let mint_key = Pubkey::new_unique();

        let mut mint_update = update_with_provider(mint_key, 10, 1, "http:rpc.example", 7, 5);
        mint_update.received_at_ns = UnixTimestampNs(5);
        let mut pool_update = update(pool_key, 10, 1);
        pool_update.received_at_ns = UnixTimestampNs(10);
        store
            .apply_batch([
                mint_update,
                pool_update,
                clock_update_with_provider(clock_key, 12, "test"),
            ])
            .unwrap();
        store.set_live_feed_active(true);

        let observed_without_mint = HashSet::from([clock_key, pool_key]);
        let static_keys = HashSet::from([mint_key]);

        // Plain bundle_live still rejects the HTTP mint snapshot.
        assert!(store
            .bundle_live(
                &[clock_key, pool_key, mint_key],
                &[],
                &clock_key,
                &observed_without_mint,
                0
            )
            .is_err());
        // With the mint classified static, its older HTTP snapshot is
        // admissible and restamped to the clock slot like live accounts.
        let view = store
            .bundle_live_with_static(
                &[clock_key, pool_key, mint_key],
                &[],
                &clock_key,
                &observed_without_mint,
                &static_keys,
                0,
            )
            .unwrap();
        assert_eq!(view.get(&mint_key).unwrap().slot, Slot(12));
        assert!(view.coherent(0).is_ok());

        // The dynamic pool must still be WS-observed.
        let observed_without_pool = HashSet::from([clock_key]);
        assert!(store
            .bundle_live_with_static(
                &[clock_key, pool_key, mint_key],
                &[],
                &clock_key,
                &observed_without_pool,
                &static_keys,
                0,
            )
            .is_err());

        // An HTTP dynamic pool is rejected even though the static mint passes.
        let http_pool_store = AccountStore::new();
        let mut http_pool = update_with_provider(pool_key, 10, 1, "http:rpc.example", 7, 10);
        http_pool.received_at_ns = UnixTimestampNs(10);
        let mut http_mint = update_with_provider(mint_key, 10, 1, "http:rpc.example", 7, 5);
        http_mint.received_at_ns = UnixTimestampNs(5);
        http_pool_store
            .apply_batch([
                http_mint,
                http_pool,
                clock_update_with_provider(clock_key, 12, "test"),
            ])
            .unwrap();
        http_pool_store.set_live_feed_active(true);
        let observed_both = HashSet::from([clock_key, pool_key]);
        assert!(http_pool_store
            .bundle_live_with_static(
                &[clock_key, pool_key, mint_key],
                &[],
                &clock_key,
                &observed_both,
                &static_keys,
                0,
            )
            .is_err());
    }

    #[test]
    fn live_bundle_with_static_rejects_future_static_and_static_clock() {
        let store = AccountStore::new();
        let clock_key = Pubkey::new_unique();
        let mint_key = Pubkey::new_unique();
        let mut future_mint = update_with_provider(mint_key, 13, 1, "http:rpc.example", 7, 5);
        future_mint.received_at_ns = UnixTimestampNs(5);
        store
            .apply_batch([
                future_mint,
                clock_update_with_provider(clock_key, 12, "test"),
            ])
            .unwrap();
        store.set_live_feed_active(true);
        let observed = HashSet::from([clock_key]);
        assert!(matches!(
            store.bundle_live_with_static(
                &[clock_key, mint_key],
                &[],
                &clock_key,
                &observed,
                &HashSet::from([mint_key]),
                // Head slot 13 vs clock 12 would otherwise fail the
                // staleness gate before the future-static check.
                4,
            ),
            Err(ArbError::State(StateError::Uncertain))
        ));

        // The Clock sysvar stays dynamic even when listed as static.
        let http_clock_store = AccountStore::new();
        http_clock_store
            .apply(clock_update_with_provider(
                clock_key,
                12,
                "http:rpc.example",
            ))
            .unwrap();
        http_clock_store.set_live_feed_active(true);
        assert!(http_clock_store
            .bundle_live_with_static(
                &[clock_key],
                &[],
                &clock_key,
                &observed,
                &HashSet::from([clock_key]),
                0,
            )
            .is_err());
    }

    #[test]
    fn rpc_snapshot_validation_rejects_old_head_and_same_slot_write_conflict() {
        let store = AccountStore::new();
        let key = Pubkey::new_unique();
        store
            .apply(update_with_provider(key, 100, 5, "ws-shard-0", 7, 10))
            .unwrap();

        let rpc_snapshot = AccountSnapshot {
            pubkey: key,
            owner: Pubkey::default(),
            data: std::sync::Arc::from(vec![8u8; 8].into_boxed_slice()),
            slot: Slot(100),
            write_version: WriteVersion(0),
            provider: ProviderId::new("scanner-http-snapshot"),
            received_at_ns: UnixTimestampNs(11),
        };
        let same_slot = SnapshotView::new(clock(100), HashMap::from([(key, rpc_snapshot)]));
        assert!(matches!(
            store.validate_rpc_snapshot_view(&same_slot),
            Err(ArbError::State(StateError::Uncertain))
        ));

        let stale = SnapshotView::new(clock(70), HashMap::new());
        assert!(matches!(
            store.validate_rpc_snapshot_view(&stale),
            Err(ArbError::Snapshot(SnapshotRejection::Stale {
                age_slots: 30
            }))
        ));

        store.set_live_feed_active(true);
        let behind_live_head = SnapshotView::new(clock(99), HashMap::new());
        assert!(matches!(
            store.validate_rpc_snapshot_view(&behind_live_head),
            Err(ArbError::Snapshot(SnapshotRejection::Stale {
                age_slots: 1
            }))
        ));
        store.set_live_feed_active(false);

        store.mark_uncertain_external("feed disconnected");
        assert!(matches!(
            store.validate_rpc_snapshot_view(&SnapshotView::new(clock(100), HashMap::new())),
            Err(ArbError::State(StateError::Uncertain))
        ));
    }

    #[test]
    fn route_rpc_fallback_allows_only_bounded_global_and_account_lag() {
        let store = AccountStore::new();
        let clock_key = Pubkey::new_unique();
        let pool_key = Pubkey::new_unique();
        store
            .apply(update_with_provider(clock_key, 100, 1, "ws-clock", 7, 10))
            .unwrap();
        store.set_live_feed_active(true);

        let rpc_snapshot = |slot| AccountSnapshot {
            pubkey: pool_key,
            owner: Pubkey::default(),
            data: std::sync::Arc::from(vec![8u8; 8].into_boxed_slice()),
            slot: Slot(slot),
            write_version: WriteVersion(0),
            provider: ProviderId::new("scanner-http-snapshot"),
            received_at_ns: UnixTimestampNs(11),
        };
        let within_limit =
            SnapshotView::new(clock(96), HashMap::from([(pool_key, rpc_snapshot(96))]));
        assert!(store
            .validate_rpc_snapshot_view_for_route(&within_limit, 4, false)
            .is_ok());
        assert!(store
            .validate_rpc_snapshot_view_for_route(&within_limit, 4, true)
            .is_ok());

        let beyond_limit = SnapshotView::new(clock(95), HashMap::new());
        assert!(matches!(
            store.validate_rpc_snapshot_view_for_route(&beyond_limit, 4, false),
            Err(ArbError::Snapshot(SnapshotRejection::Stale {
                age_slots: 5
            }))
        ));

        // A WS account update that arrives after the HTTP context is allowed
        // only within the configured staleness window. The quote is from one
        // coherent RPC slot; the transaction's closing min-out remains the
        // on-chain guard against adverse movement after that slot.
        store
            .apply(update_with_provider(pool_key, 99, 2, "ws-pool", 9, 12))
            .unwrap();
        let bounded_account_lag =
            SnapshotView::new(clock(98), HashMap::from([(pool_key, rpc_snapshot(98))]));
        assert!(store
            .validate_rpc_snapshot_view_for_route(&bounded_account_lag, 4, false)
            .is_ok());
    }

    #[test]
    fn clock_watermark_recovery_allows_configured_cross_provider_head_lag() {
        let store = AccountStore::new();
        let old_pool_key = Pubkey::new_unique();
        store.apply(update(old_pool_key, 100, 1)).unwrap();
        store.mark_uncertain_external("WS shard gap");

        let clock_slot = 96u64;
        let mut clock_data = vec![0u8; 40];
        clock_data[..8].copy_from_slice(&clock_slot.to_le_bytes());
        clock_data[16..24].copy_from_slice(&7u64.to_le_bytes());
        clock_data[32..40].copy_from_slice(&1_700_000_096i64.to_le_bytes());
        let clock_snapshot = AccountSnapshot {
            pubkey: CLOCK_SYSVAR_ID,
            owner: Pubkey::from_str_const("Sysvar1111111111111111111111111111111111111"),
            data: std::sync::Arc::from(clock_data.into_boxed_slice()),
            slot: Slot(clock_slot),
            write_version: WriteVersion(0),
            provider: ProviderId::new("scanner-http-primary"),
            received_at_ns: UnixTimestampNs(12),
        };
        let view = SnapshotView::new(
            clock(clock_slot),
            HashMap::from([(CLOCK_SYSVAR_ID, clock_snapshot)]),
        );

        store
            .replace_from_snapshot_view_with_max_head_lag(&view, 4)
            .unwrap();
        assert!(!store.is_uncertain());
        assert_eq!(store.head_slot(), clock_slot);
        assert!(store.get(&old_pool_key).is_none());
    }

    #[test]
    fn clock_watermark_recovery_rejects_lag_beyond_configured_bound() {
        let store = AccountStore::new();
        store.apply(update(Pubkey::new_unique(), 100, 1)).unwrap();
        store.mark_uncertain_external("WS shard gap");

        let clock_slot = 95u64;
        let mut clock_data = vec![0u8; 40];
        clock_data[..8].copy_from_slice(&clock_slot.to_le_bytes());
        let clock_snapshot = AccountSnapshot {
            pubkey: CLOCK_SYSVAR_ID,
            owner: Pubkey::from_str_const("Sysvar1111111111111111111111111111111111111"),
            data: std::sync::Arc::from(clock_data.into_boxed_slice()),
            slot: Slot(clock_slot),
            write_version: WriteVersion(0),
            provider: ProviderId::new("scanner-http-primary"),
            received_at_ns: UnixTimestampNs(12),
        };
        let view = SnapshotView::new(
            clock(clock_slot),
            HashMap::from([(CLOCK_SYSVAR_ID, clock_snapshot)]),
        );

        assert!(matches!(
            store.replace_from_snapshot_view_with_max_head_lag(&view, 4),
            Err(ArbError::Snapshot(SnapshotRejection::Stale {
                age_slots: 5
            }))
        ));
        assert!(store.is_uncertain());
    }

    #[test]
    fn lagging_keys_identifies_missing_and_skewed_accounts_only() {
        let store = AccountStore::new();
        let fresh = Pubkey::new_unique();
        let boundary = Pubkey::new_unique();
        let skewed = Pubkey::new_unique();
        let missing = Pubkey::new_unique();

        store.apply(update(fresh, 100, 1)).unwrap();
        store.apply(update(boundary, 98, 2)).unwrap();
        store.apply(update(skewed, 97, 3)).unwrap();

        let lagging =
            store.lagging_keys(&[fresh, boundary, skewed, missing], arb_types::Slot(100), 2);
        assert_eq!(lagging, vec![skewed, missing]);
    }

    #[test]
    fn apply_batch_updates_atomically_and_fails_closed_on_fork() {
        let store = AccountStore::new();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();

        store
            .apply_batch([update(a, 50, 1), update(b, 55, 1)])
            .unwrap();
        assert_eq!(store.head_slot(), 55);
        assert_eq!(store.get(&a).unwrap().slot, Slot(50));
        assert_eq!(store.get(&b).unwrap().slot, Slot(55));

        let mut fork = update(a, 10, 2);
        fork.received_at_ns = UnixTimestampNs(10);
        let err = store.apply_batch([update(b, 60, 2), fork]).unwrap_err();
        assert!(matches!(
            err,
            ArbError::State(StateError::ForkDetected { .. })
        ));
        assert!(store.is_uncertain());
        assert_eq!(store.head_slot(), 60);
        let stats = store.ordering_stats();
        assert_eq!(stats.fork_rejections, 1);
        assert!(stats.applied_updates >= 3);
    }

    #[test]
    fn fault_injection_ordering_stats_track_duplicates_and_out_of_order() {
        let store = AccountStore::new();
        let key = Pubkey::new_unique();
        let u1 = update(key, 100, 1);
        store.apply(u1.clone()).unwrap();
        // Same slot + same timestamp/write_version => duplicate ignored.
        store.apply(u1).unwrap();
        // Older slot within lag window => out-of-order ignored, slot 100 preserved.
        store.apply(update(key, 95, 2)).unwrap();
        assert_eq!(store.get(&key).unwrap().slot, Slot(100));
        let stats = store.ordering_stats();
        assert_eq!(stats.applied_updates, 1);
        assert_eq!(stats.duplicate_updates_ignored, 1);
        assert_eq!(stats.out_of_order_updates_ignored, 1);
    }
}
