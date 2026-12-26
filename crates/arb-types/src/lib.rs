#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Shared foundational types: slots, provenance, snapshots, directions, fee ledger.
//!
//! Rules (see AGENTS.md):
//! - Raw integer token units only in financial paths; no floating point.
//! - Every quote carries slot/provenance.
//! - No protocol math in this crate.

pub mod opportunity;
pub use opportunity::{OpportunityStage, ProfitBreakdown};

use serde::{Deserialize, Serialize};
use solana_pubkey::Pubkey;
use std::collections::HashMap;
use std::sync::Arc;
use thiserror::Error;

/// Solana slot height.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Slot(pub u64);

/// Source ordering version. For standard JSON-RPC PubSub this is a local
/// arrival-order sequence, not an on-chain Geyser write version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct WriteVersion(pub u64);

/// Identity of a data provider (RPC node, WebSocket feed, replay file).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProviderId(pub Arc<str>);

impl ProviderId {
    pub fn new(name: &str) -> Self {
        Self(Arc::from(name))
    }
}

impl std::fmt::Display for ProviderId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Monotonic receive timestamp in nanoseconds since unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct UnixTimestampNs(pub u64);

/// Immutable snapshot of one on-chain account as observed by one provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountSnapshot {
    pub pubkey: Pubkey,
    pub owner: Pubkey,
    pub data: Arc<[u8]>,
    pub slot: Slot,
    pub write_version: WriteVersion,
    pub provider: ProviderId,
    pub received_at_ns: UnixTimestampNs,
}

impl AccountSnapshot {
    /// FNV-1a 64-bit digest over the raw account bytes.
    /// Used for provenance and quote-parity comparisons; not a security hash.
    pub fn data_digest(&self) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in self.data.iter() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    /// Returns the payload after the 8-byte Anchor discriminator, if long enough.
    pub fn payload_after_discriminator(&self) -> Option<&[u8]> {
        self.data.get(8..)
    }

    pub fn is_newer_than(&self, other: &AccountSnapshot) -> bool {
        (self.slot, self.write_version) > (other.slot, other.write_version)
    }
}

/// Swap direction relative to the canonical X/Y ordering of a pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SwapForY(pub bool);

impl SwapForY {
    /// `true` means X -> Y ("buy Y"), `false` means Y -> X.
    pub const X_TO_Y: SwapForY = SwapForY(true);
    pub const Y_TO_X: SwapForY = SwapForY(false);

    pub fn invert(self) -> Self {
        SwapForY(!self.0)
    }
}

/// A canonical, order-fixed token pair (x, y).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TokenPair {
    pub x: Pubkey,
    pub y: Pubkey,
}

impl TokenPair {
    pub fn new(x: Pubkey, y: Pubkey) -> Self {
        Self { x, y }
    }

    pub fn contains(&self, mint: &Pubkey) -> bool {
        self.x == *mint || self.y == *mint
    }

    pub fn other(&self, mint: &Pubkey) -> Option<Pubkey> {
        if *mint == self.x {
            Some(self.y)
        } else if *mint == self.y {
            Some(self.x)
        } else {
            None
        }
    }
}

/// Wall-clock/consensus context captured with a snapshot.
/// Epoch sensitivity matters for Token-2022 transfer-fee evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockContext {
    pub slot: Slot,
    pub epoch: u64,
    pub unix_timestamp: i64,
}

/// Rejection categories produced by snapshot coherence validation.
/// These are policy outcomes, not transport errors.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotRejection {
    #[error("missing snapshot for {pubkey}")]
    Missing {
        #[allow(dead_code)]
        pubkey: Pubkey,
    },
    #[error("snapshot stale: age {age_slots} slots")]
    Stale { age_slots: u64 },
    #[error("snapshot incoherent: spread {spread_slots} slots")]
    Incoherent { spread_slots: u64 },
    #[error("snapshot view empty")]
    Empty,
}

/// A coherent, immutable bundle of account snapshots used to compute one quote.
///
/// Coherence invariant (checked by [`SnapshotView::coherent`]): the slot spread
/// across all member snapshots must be within the configured bound; otherwise
/// the bundle must be rejected, never silently used.
#[derive(Debug, Clone)]
pub struct SnapshotView {
    pub clock: ClockContext,
    entries: HashMap<Pubkey, AccountSnapshot>,
}

impl SnapshotView {
    pub fn new(clock: ClockContext, entries: HashMap<Pubkey, AccountSnapshot>) -> Self {
        Self { clock, entries }
    }

    pub fn get(&self, pubkey: &Pubkey) -> Option<&AccountSnapshot> {
        self.entries.get(pubkey)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn keys(&self) -> impl Iterator<Item = &Pubkey> + '_ {
        self.entries.keys()
    }

    /// Validate the slot spread across all snapshots.
    /// `max_slot_skew = 0` requires a single-slot coherent view.
    pub fn coherent(&self, max_slot_skew: u64) -> Result<(), SnapshotRejection> {
        let mut min_slot: Option<Slot> = None;
        let mut max_slot: Option<Slot> = None;
        for snap in self.entries.values() {
            min_slot = Some(match min_slot {
                Some(cur) if cur <= snap.slot => cur,
                _ => snap.slot,
            });
            max_slot = Some(match max_slot {
                Some(cur) if cur >= snap.slot => cur,
                _ => snap.slot,
            });
        }
        let (min_slot, max_slot) = match (min_slot, max_slot) {
            (Some(a), Some(b)) => (a, b),
            _ => return Err(SnapshotRejection::Empty),
        };
        let spread = max_slot.0.saturating_sub(min_slot.0);
        if spread > max_slot_skew {
            return Err(SnapshotRejection::Incoherent {
                spread_slots: spread,
            });
        }
        Ok(())
    }

    /// Required-account access that fails loudly on missing keys.
    pub fn require(&self, pubkey: &Pubkey) -> Result<&AccountSnapshot, SnapshotRejection> {
        self.entries
            .get(pubkey)
            .ok_or(SnapshotRejection::Missing { pubkey: *pubkey })
    }
}

/// Fee/cost categories recorded for reconciliation (docs/04).
/// Some entries describe fees already embedded in a protocol quote's net
/// output; only independent external costs may be subtracted from profit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FeeComponent {
    KaminoPrincipal,
    KaminoOriginationFee,
    KaminoReferrerFee,
    NetworkFeeLamports,
    PriorityFeeLamports,
    JitoTipLamports,
    DexFee,
    DexProtocolFee,
    /// Pool creator fee, denominated in the actual creator-fee mint.
    DexCreatorFee,
    /// Token-2022 transfer fee withheld on an input or output transfer.
    TokenTransferFee,
    Other,
}

/// One counted cost, in raw units of `mint` (lamports for network fees).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeeEntry {
    pub component: FeeComponent,
    pub raw: u128,
    pub mint: Pubkey,
}

impl FeeEntry {
    pub fn new(component: FeeComponent, raw: u64, mint: Pubkey) -> Self {
        Self {
            component,
            raw: u128::from(raw),
            mint,
        }
    }
}

/// Explicit cost ledger. Costs must be counted once and never omitted.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FeeLedger {
    entries: Vec<FeeEntry>,
}

impl FeeLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, entry: FeeEntry) {
        self.entries.push(entry);
    }

    pub fn add(&mut self, component: FeeComponent, raw: u64, mint: Pubkey) {
        if raw > 0 {
            self.entries.push(FeeEntry::new(component, raw, mint));
        }
    }

    pub fn entries(&self) -> &[FeeEntry] {
        &self.entries
    }

    pub fn total_for(&self, mint: &Pubkey) -> u128 {
        // Saturating accumulation: an overflowing ledger must clamp at
        // u128::MAX (fail-visible in callers' comparisons), never wrap
        // around to a small total that looks cheap.
        self.entries
            .iter()
            .filter(|e| &e.mint == mint)
            .fold(0u128, |acc, e| acc.saturating_add(e.raw))
    }

    pub fn total_lamports(&self) -> u128 {
        self.entries
            .iter()
            .filter(|e| e.component.lamports_denominated())
            .fold(0u128, |acc, e| acc.saturating_add(e.raw))
    }

    /// Remove only lamport-denominated entries so external costs can be
    /// repriced without touching the already-computed protocol fee ledger.
    /// This is used when a dynamic Jito bid changes after quote optimization.
    pub fn retain_non_lamport_denominated(&mut self) {
        self.entries
            .retain(|entry| !entry.component.lamports_denominated());
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl FeeComponent {
    pub fn lamports_denominated(&self) -> bool {
        matches!(
            self,
            FeeComponent::NetworkFeeLamports
                | FeeComponent::PriorityFeeLamports
                | FeeComponent::JitoTipLamports
        )
    }
}

/// Provenance attached to every quote: which slot, which provider, which bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteProvenance {
    pub slot: Slot,
    pub provider: ProviderId,
    pub account_digests: Vec<(Pubkey, u64)>,
    pub computed_at_ns: UnixTimestampNs,
}

impl QuoteProvenance {
    pub fn from_snapshots<'a>(
        clock: &ClockContext,
        computed_at_ns: UnixTimestampNs,
        snapshots: impl IntoIterator<Item = &'a AccountSnapshot>,
    ) -> Self {
        let mut account_digests: Vec<(Pubkey, u64)> = snapshots
            .into_iter()
            .map(|s| (s.pubkey, s.data_digest()))
            .collect();
        account_digests.sort();
        Self {
            slot: clock.slot,
            provider: ProviderId::new("snapshot-view"),
            account_digests,
            computed_at_ns,
        }
    }
}

pub fn now_unix_ns() -> UnixTimestampNs {
    UnixTimestampNs(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(pubkey: &Pubkey, slot: u64, data: &[u8]) -> AccountSnapshot {
        AccountSnapshot {
            pubkey: *pubkey,
            owner: Pubkey::new_unique(),
            data: Arc::from(data),
            slot: Slot(slot),
            write_version: WriteVersion(1),
            provider: ProviderId::new("test"),
            received_at_ns: UnixTimestampNs(0),
        }
    }

    #[test]
    fn digest_is_stable() {
        let p = Pubkey::new_unique();
        let a = snap(&p, 1, b"hello");
        let b = snap(&p, 2, b"hello");
        assert_eq!(a.data_digest(), b.data_digest());
        assert!(b.is_newer_than(&a));
    }

    #[test]
    fn coherence_rejects_spread() {
        let p1 = Pubkey::new_unique();
        let p2 = Pubkey::new_unique();
        let view = SnapshotView::new(
            ClockContext {
                slot: Slot(10),
                epoch: 0,
                unix_timestamp: 0,
            },
            HashMap::from([(p1, snap(&p1, 10, b"a")), (p2, snap(&p2, 12, b"b"))]),
        );
        assert_eq!(
            view.coherent(0),
            Err(SnapshotRejection::Incoherent { spread_slots: 2 })
        );
        assert!(view.coherent(2).is_ok());
        let missing = Pubkey::new_unique();
        assert!(matches!(
            view.require(&missing),
            Err(SnapshotRejection::Missing { .. })
        ));
    }

    #[test]
    fn empty_view_is_rejected() {
        let view = SnapshotView::new(
            ClockContext {
                slot: Slot(1),
                epoch: 0,
                unix_timestamp: 0,
            },
            HashMap::new(),
        );
        assert_eq!(view.coherent(5), Err(SnapshotRejection::Empty));
    }

    #[test]
    fn fee_ledger_counts_once_per_component() {
        let mint = Pubkey::new_unique();
        let mut ledger = FeeLedger::new();
        ledger.add(FeeComponent::KaminoPrincipal, 1_000, mint);
        ledger.add(FeeComponent::KaminoOriginationFee, 1, mint);
        ledger.add(FeeComponent::PriorityFeeLamports, 5_000, Pubkey::default());
        assert_eq!(ledger.total_for(&mint), 1_001);
        assert_eq!(ledger.total_lamports(), 5_000);
    }

    #[test]
    fn fee_ledger_totals_saturate_instead_of_wrapping() {
        // Two near-max raw entries must clamp at u128::MAX, never wrap to a
        // small total that downstream profit math would read as "cheap".
        let mint = Pubkey::new_unique();
        let mut ledger = FeeLedger::new();
        ledger.push(FeeEntry {
            component: FeeComponent::Other,
            raw: u128::MAX,
            mint,
        });
        ledger.push(FeeEntry {
            component: FeeComponent::Other,
            raw: 1,
            mint,
        });
        ledger.push(FeeEntry {
            component: FeeComponent::NetworkFeeLamports,
            raw: u128::MAX,
            mint: Pubkey::default(),
        });
        ledger.push(FeeEntry {
            component: FeeComponent::NetworkFeeLamports,
            raw: u128::MAX,
            mint: Pubkey::default(),
        });
        assert_eq!(ledger.total_for(&mint), u128::MAX);
        assert_eq!(ledger.total_lamports(), u128::MAX);
    }
}
