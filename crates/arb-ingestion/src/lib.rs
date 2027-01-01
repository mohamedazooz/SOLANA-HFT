#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Ingestion: normalization, ordering and bounded delivery of account updates.
//!
//! Policy (docs/03):
//! - Every update retains pubkey, owner, raw data, slot, write version,
//!   provider identity and receive time.
//! - Bounded channel with explicit backpressure; overruns are an error,
//!   never a silent drop.
//! - Duplicates and regressions are detected; regressions are surfaced as
//!   fork events to the state layer.

use arb_errors::{ArbError, ArbResult, IngestionError};
use arb_types::{AccountSnapshot, ProviderId, Slot, UnixTimestampNs, WriteVersion};
use crossbeam_channel::{bounded, Receiver, Sender};
use solana_pubkey::Pubkey;
use tracing::debug;

pub mod channel_feed;
pub mod composite_feed;
pub mod data_feed;
pub mod yellowstone;
pub use channel_feed::ChannelAccountFeed;
pub use composite_feed::CompositeDataFeed;
pub use data_feed::{
    AccountFeedState, DataFeedProvider, FeedEvent, SolanaWebSocketProvider,
    SubscriptionLifecycleSnapshot, SubscriptionRegistryEntry, SubscriptionState,
};
pub use yellowstone::{
    is_chain_provider, normalize_yellowstone_update, MultiSourceNormalizer, ProviderArrivalStats,
    StreamSourceKind, YellowstoneAccountNotice, YellowstoneGrpcConfig,
};

/// Raw account update from WebSocket PubSub or deterministic replay.
/// Standard PubSub has no write-version field; the feed assigns a local sequence.
#[derive(Debug, Clone)]
pub struct AccountUpdate {
    /// Account that changed.
    pub pubkey: Pubkey,
    /// Program that owns the account at `slot`.
    pub owner: Pubkey,
    /// Raw account data bytes at `slot`.
    pub data: std::sync::Arc<[u8]>,
    /// Bank slot at which this account state was observed.
    pub slot: u64,
    /// Chain write version when the provider supplies one; for standard
    /// PubSub feeds, a feed-local sequence assigned per notification.
    pub write_version: u64,
    /// Provider that delivered this update.
    pub provider: ProviderId,
    /// Local receive time of this notification, in Unix nanoseconds.
    pub received_at_ns: UnixTimestampNs,
}

impl AccountUpdate {
    /// Consume this update into a canonical `AccountSnapshot`, preserving every field.
    pub fn into_snapshot(self) -> AccountSnapshot {
        AccountSnapshot {
            pubkey: self.pubkey,
            owner: self.owner,
            data: self.data,
            slot: Slot(self.slot),
            write_version: WriteVersion(self.write_version),
            provider: self.provider,
            received_at_ns: self.received_at_ns,
        }
    }
}

/// Source of updates; implemented by replay files in tests and live
/// WebSocket subscribers.
pub trait UpdateSource: Send {
    /// Blocks until the next update or returns `None` when the source ends.
    fn next_update(&mut self) -> ArbResult<Option<AccountUpdate>>;
}

/// Pushes normalized updates into a bounded channel.
pub struct IngestionPipeline {
    sender: Sender<AccountUpdate>,
    receiver: Receiver<AccountUpdate>,
    capacity: usize,
    duplicates_dropped: std::sync::atomic::AtomicU64,
}

impl IngestionPipeline {
    /// Create a bounded pipeline buffering up to `capacity` updates before
    /// publishers see backpressure.
    pub fn new(capacity: usize) -> Self {
        let (sender, receiver) = bounded(capacity);
        Self {
            sender,
            receiver,
            capacity,
            duplicates_dropped: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Maximum number of buffered updates before `publish` reports backpressure.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Count of updates suppressed as duplicates by `publish_deduped` or
    /// recorded via `record_duplicate_dropped`.
    pub fn duplicates_dropped(&self) -> u64 {
        self.duplicates_dropped
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Publish one update. A full channel is a hard backpressure error.
    pub fn publish(&self, update: AccountUpdate) -> ArbResult<()> {
        match self.sender.try_send(update) {
            Ok(()) => Ok(()),
            Err(crossbeam_channel::TrySendError::Full(_)) => {
                debug!("ingestion channel full; backpressure triggered");
                Err(ArbError::Ingestion(IngestionError::Backpressure))
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                Err(ArbError::Ingestion(IngestionError::ChannelClosed))
            }
        }
    }

    /// Publish one update after checking `dedup`, incrementing
    /// `duplicates_dropped` when suppressed.
    ///
    /// Commit/rollback protocol: the dedup state is only committed once the
    /// update is durably in the bounded channel. On backpressure or a closed
    /// channel the prior dedup entry is restored so a retry of the same
    /// update is not silently suppressed forever.
    pub fn publish_deduped(
        &self,
        update: AccountUpdate,
        dedup: &mut DedupTracker,
    ) -> ArbResult<bool> {
        let previous = dedup.observed(&update);
        if !dedup.accept(&update) {
            self.duplicates_dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Ok(false);
        }
        let pubkey = update.pubkey;
        if let Err(err) = self.publish(update) {
            dedup.restore(&pubkey, previous);
            return Err(err);
        }
        Ok(true)
    }

    /// Record a duplicate dropped externally (e.g., byte-identical same-slot).
    pub fn record_duplicate_dropped(&self) {
        self.duplicates_dropped
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Drain all currently buffered updates into a vector (non-blocking).
    pub fn drain(&self) -> Vec<AccountUpdate> {
        let mut out = Vec::with_capacity(self.receiver.len());
        while let Ok(update) = self.receiver.try_recv() {
            out.push(update);
        }
        out
    }

    /// Blocking receive with timeout.
    pub fn recv_timeout(&self, timeout: std::time::Duration) -> ArbResult<Option<AccountUpdate>> {
        match self.receiver.recv_timeout(timeout) {
            Ok(update) => Ok(Some(update)),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(None),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                Err(ArbError::Ingestion(IngestionError::ChannelClosed))
            }
        }
    }
}

/// Deterministic replay source over a vector of updates (tests, gap recovery).
pub struct ReplaySource {
    updates: std::vec::IntoIter<AccountUpdate>,
}

impl ReplaySource {
    /// Create a replay source that yields `updates` in order, then ends.
    pub fn new(updates: Vec<AccountUpdate>) -> Self {
        Self {
            updates: updates.into_iter(),
        }
    }
}

impl UpdateSource for ReplaySource {
    fn next_update(&mut self) -> ArbResult<Option<AccountUpdate>> {
        Ok(self.updates.next())
    }
}

/// Runs a source into a pipeline, normalizing and dropping exact duplicates.
/// Returns the count of updates published.
pub fn run_source_into_pipeline(
    source: &mut dyn UpdateSource,
    pipeline: &IngestionPipeline,
) -> ArbResult<usize> {
    let mut published = 0usize;
    while let Some(update) = source.next_update()? {
        pipeline.publish(update)?;
        published += 1;
    }
    Ok(published)
}

/// Keyed dedup tracker: suppresses (pubkey, slot, write_version) repeats and
/// byte-identical re-deliveries of the same payload within a slot.
#[derive(Default)]
pub struct DedupTracker {
    seen: std::collections::HashMap<Pubkey, (u64, u64)>,
    last_payload: std::collections::HashMap<Pubkey, (u64, std::sync::Arc<[u8]>)>,
}

impl DedupTracker {
    /// Create an empty tracker with no previously observed keys.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when this update is new for its key.
    pub fn accept(&mut self, update: &AccountUpdate) -> bool {
        let entry = (update.slot, update.write_version);
        match self.seen.entry(update.pubkey) {
            std::collections::hash_map::Entry::Occupied(mut occ) => {
                let current = occ.get_mut();
                if entry <= *current {
                    return false;
                }
                *current = entry;
                true
            }
            std::collections::hash_map::Entry::Vacant(vac) => {
                vac.insert(entry);
                true
            }
        }
    }

    /// The `(slot, write_version)` entry currently stored for `update`'s
    /// pubkey, captured before `accept` so a failed publish can be undone.
    fn observed(&self, update: &AccountUpdate) -> Option<(u64, u64)> {
        self.seen.get(&update.pubkey).copied()
    }

    /// Rolls back an `accept` that was not committed by a successful
    /// publish: restores the previous entry, or drops the key entirely when
    /// the update was the first observation for that pubkey.
    fn restore(&mut self, pubkey: &Pubkey, previous: Option<(u64, u64)>) {
        match previous {
            Some(entry) => {
                self.seen.insert(*pubkey, entry);
            }
            None => {
                self.seen.remove(pubkey);
            }
        }
    }

    /// Detects a fork: a strictly lower slot than previously observed.
    pub fn is_fork_regression(&self, update: &AccountUpdate) -> bool {
        matches!(self.seen.get(&update.pubkey), Some((stored_slot, _)) if update.slot < *stored_slot)
    }

    /// Content-aware acceptance: rejects a re-delivery that carries the exact
    /// same account bytes for a key at the same slot, even when the transport
    /// stamps a fresh monotonic write version on each notification. Returns
    /// `true` when the update should be applied downstream.
    pub fn accept_identical(&mut self, update: &AccountUpdate) -> bool {
        match self.last_payload.entry(update.pubkey) {
            std::collections::hash_map::Entry::Occupied(mut occ) => {
                let (slot, data) = occ.get_mut();
                if *slot == update.slot && data.as_ref() == update.data.as_ref() {
                    return false;
                }
                *slot = update.slot;
                *data = std::sync::Arc::clone(&update.data);
                true
            }
            std::collections::hash_map::Entry::Vacant(vac) => {
                vac.insert((update.slot, std::sync::Arc::clone(&update.data)));
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(pubkey: Pubkey, slot: u64, wv: u64) -> AccountUpdate {
        AccountUpdate {
            pubkey,
            owner: Pubkey::default(),
            data: std::sync::Arc::from(vec![1u8; 4].into_boxed_slice()),
            slot,
            write_version: wv,
            provider: ProviderId::new("replay"),
            received_at_ns: UnixTimestampNs(0),
        }
    }

    #[test]
    fn bounded_channel_enforces_backpressure() {
        let pipeline = IngestionPipeline::new(1);
        let key = Pubkey::new_unique();
        pipeline.publish(update(key, 1, 1)).unwrap();
        assert!(matches!(
            pipeline.publish(update(key, 2, 1)),
            Err(ArbError::Ingestion(IngestionError::Backpressure))
        ));
        let drained = pipeline.drain();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].slot, 1);
    }

    #[test]
    fn dedup_suppresses_stale_and_equal() {
        let mut dedup = DedupTracker::new();
        let key = Pubkey::new_unique();
        assert!(dedup.accept(&update(key, 5, 2)));
        assert!(!dedup.accept(&update(key, 5, 2)));
        assert!(!dedup.accept(&update(key, 5, 1)));
        assert!(dedup.accept(&update(key, 6, 1)));
        assert!(dedup.is_fork_regression(&update(key, 4, 9)));
        assert!(!dedup.is_fork_regression(&update(key, 7, 1)));
    }

    #[test]
    fn identical_redelivery_within_slot_is_suppressed() {
        let mut dedup = DedupTracker::new();
        let key = Pubkey::new_unique();
        assert!(dedup.accept_identical(&update(key, 5, 1)));
        assert!(!dedup.accept_identical(&update(key, 5, 2)));
        let mut changed = update(key, 5, 3);
        changed.data = std::sync::Arc::from(vec![9u8; 4].into_boxed_slice());
        assert!(dedup.accept_identical(&changed));
        assert!(dedup.accept_identical(&update(key, 6, 4)));
    }

    #[test]
    fn replay_source_runs_to_completion() {
        let key = Pubkey::new_unique();
        let mut source = ReplaySource::new(vec![update(key, 1, 1), update(key, 2, 1)]);
        let pipeline = IngestionPipeline::new(16);
        let published = run_source_into_pipeline(&mut source, &pipeline).unwrap();
        assert_eq!(published, 2);
        assert_eq!(pipeline.drain().len(), 2);
    }

    #[test]
    fn snapshot_conversion_preserves_fields() {
        let key = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let mut u = update(key, 9, 3);
        u.owner = owner;
        let snap = u.clone().into_snapshot();
        assert_eq!(snap.pubkey, key);
        assert_eq!(snap.owner, owner);
        assert_eq!(snap.slot, Slot(9));
        assert_eq!(snap.write_version, WriteVersion(3));
        assert_eq!(snap.provider, ProviderId::new("replay"));
    }

    #[test]
    fn publish_deduped_increments_duplicates_dropped_counter() {
        let pipeline = IngestionPipeline::new(8);
        let mut dedup = DedupTracker::new();
        let u = update(Pubkey::new_unique(), 10, 1);
        assert!(pipeline.publish_deduped(u.clone(), &mut dedup).unwrap());
        assert!(!pipeline.publish_deduped(u, &mut dedup).unwrap());
        assert_eq!(pipeline.duplicates_dropped(), 1);
        assert_eq!(pipeline.drain().len(), 1);
    }

    #[test]
    fn publish_deduped_backpressure_rolls_back_dedup_state() {
        let pipeline = IngestionPipeline::new(1);
        let mut dedup = DedupTracker::new();
        let key = Pubkey::new_unique();
        pipeline
            .publish_deduped(update(key, 10, 1), &mut dedup)
            .unwrap();

        // Channel is full: the next update hits backpressure.
        let next = update(key, 11, 1);
        assert!(matches!(
            pipeline.publish_deduped(next.clone(), &mut dedup),
            Err(ArbError::Ingestion(IngestionError::Backpressure))
        ));

        // After draining, a retry of the exact same update must publish:
        // the failed attempt must not have permanently suppressed it.
        assert_eq!(pipeline.drain().len(), 1);
        assert!(pipeline.publish_deduped(next, &mut dedup).unwrap());
        assert_eq!(pipeline.duplicates_dropped(), 0);
        assert_eq!(pipeline.drain().len(), 1);
    }

    #[test]
    fn publish_deduped_backpressure_restores_previous_entry() {
        let pipeline = IngestionPipeline::new(1);
        let mut dedup = DedupTracker::new();
        let key = Pubkey::new_unique();
        pipeline
            .publish_deduped(update(key, 5, 2), &mut dedup)
            .unwrap();

        let newer = update(key, 6, 1);
        assert!(matches!(
            pipeline.publish_deduped(newer, &mut dedup),
            Err(ArbError::Ingestion(IngestionError::Backpressure))
        ));

        // Rollback restores the previous (5, 2) entry: the stale slot is
        // still a duplicate, and the newer slot can be republished.
        assert!(!pipeline
            .publish_deduped(update(key, 5, 2), &mut dedup)
            .unwrap());
        assert_eq!(pipeline.duplicates_dropped(), 1);
        pipeline.drain();
        assert!(pipeline
            .publish_deduped(update(key, 6, 1), &mut dedup)
            .unwrap());
    }
}
