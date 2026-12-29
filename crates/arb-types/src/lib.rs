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
    /// Creates an identifier from a provider name (e.g. an RPC endpoint or feed label).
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
    /// Address of the observed account.
    pub pubkey: Pubkey,
    /// Program that owns the account.
    pub owner: Pubkey,
    /// Raw account bytes, shared immutably across snapshots of the same data.
    pub data: Arc<[u8]>,
    /// Slot at which the account state was observed.
    pub slot: Slot,
    /// Ordering version used to rank snapshots from the same slot/provider.
    pub write_version: WriteVersion,
    /// Provider that supplied this snapshot.
    pub provider: ProviderId,
    /// Local time the snapshot was received, in nanoseconds since the Unix epoch.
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

    /// Returns `true` if this snapshot is strictly newer than `other`,
    /// comparing `(slot, write_version)` lexicographically.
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
    /// `false` means Y -> X ("buy X").
    pub const Y_TO_X: SwapForY = SwapForY(false);

    /// Returns the opposite swap direction.
    pub fn invert(self) -> Self {
        SwapForY(!self.0)
    }
}

/// A canonical, order-fixed token pair (x, y).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TokenPair {
    /// First (canonical X) mint of the pair.
    pub x: Pubkey,
    /// Second (canonical Y) mint of the pair.
    pub y: Pubkey,
}

impl TokenPair {
    /// Creates a pair with `x` and `y` in the given canonical order.
    pub fn new(x: Pubkey, y: Pubkey) -> Self {
        Self { x, y }
    }

    /// Returns `true` if `mint` is either side of the pair.
    pub fn contains(&self, mint: &Pubkey) -> bool {
        self.x == *mint || self.y == *mint
    }

    /// Returns the mint opposite `mint`, or `None` if `mint` is not in the pair.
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
    /// Slot at which the context was captured.
    pub slot: Slot,
    /// Epoch at capture; relevant to epoch-sensitive fees (e.g. Token-2022 transfer fees).
    pub epoch: u64,
    /// Unix timestamp in seconds at capture.
    pub unix_timestamp: i64,
}

/// Rejection categories produced by snapshot coherence validation.
/// These are policy outcomes, not transport errors.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotRejection {
    /// No snapshot was present for a required account.
    #[error("missing snapshot for {pubkey}")]
    Missing {
        /// Address for which no snapshot was present.
        #[allow(dead_code)]
        pubkey: Pubkey,
    },
    /// A snapshot was older than the allowed slot age.
    #[error("snapshot stale: age {age_slots} slots")]
    Stale {
        /// Age of the stale snapshot, in slots.
        age_slots: u64,
    },
    /// Snapshots in the view span more slots than the coherence bound allows.
    #[error("snapshot incoherent: spread {spread_slots} slots")]
    Incoherent {
        /// Slot spread (`max - min` slot) across the view's snapshots and clock.
        spread_slots: u64,
    },
    /// The snapshot view contained no entries.
    #[error("snapshot view empty")]
    Empty,
}

/// A coherent, immutable bundle of account snapshots used to compute one quote.
///
/// Coherence invariant (checked by [`SnapshotView::coherent`]): the slot spread
/// across all member snapshots plus the captured clock must be within the
/// configured bound. Provider/source policy is enforced by the snapshot builder:
/// static accounts may use HTTP while dynamic route accounts require one coherent
/// live source.
#[derive(Debug, Clone)]
pub struct SnapshotView {
    /// Clock context captured for this bundle of snapshots.
    pub clock: ClockContext,
    entries: HashMap<Pubkey, AccountSnapshot>,
}

impl SnapshotView {
    /// Creates a view from a clock context and snapshots keyed by account address.
    pub fn new(clock: ClockContext, entries: HashMap<Pubkey, AccountSnapshot>) -> Self {
        Self { clock, entries }
    }

    /// Returns the snapshot for `pubkey`, if present in the view.
    pub fn get(&self, pubkey: &Pubkey) -> Option<&AccountSnapshot> {
        self.entries.get(pubkey)
    }

    /// Returns the number of snapshots in the view.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if the view contains no snapshots.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterates over the account addresses present in the view.
    pub fn keys(&self) -> impl Iterator<Item = &Pubkey> + '_ {
        self.entries.keys()
    }

    /// Validate the slot spread across all snapshots and the captured clock.
    /// Provider/source policy is enforced by the builder that knows which
    /// accounts are static and which are dynamic. `max_slot_skew = 0` requires
    /// a single-slot coherent view.
    pub fn coherent(&self, max_slot_skew: u64) -> Result<(), SnapshotRejection> {
        if self.entries.is_empty() {
            return Err(SnapshotRejection::Empty);
        }

        let mut min_slot = self.clock.slot;
        let mut max_slot = self.clock.slot;
        for snap in self.entries.values() {
            min_slot = min_slot.min(snap.slot);
            max_slot = max_slot.max(snap.slot);
        }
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
    /// Flash-loan principal borrowed from Kamino (counted for ledger completeness, not a fee).
    KaminoPrincipal,
    /// Kamino flash-loan origination fee.
    KaminoOriginationFee,
    /// Referrer share of the Kamino flash-loan fee.
    KaminoReferrerFee,
    /// Base network fee, denominated in lamports.
    NetworkFeeLamports,
    /// Priority (compute-unit price) fee, denominated in lamports.
    PriorityFeeLamports,
    /// Jito tip, denominated in lamports.
    JitoTipLamports,
    /// DEX swap fee charged by the venue on a swap leg.
    DexFee,
    /// Protocol fee retained by the DEX venue, separate from the swap fee.
    DexProtocolFee,
    /// Pool creator fee, denominated in the actual creator-fee mint.
    DexCreatorFee,
    /// Token-2022 transfer fee withheld on an input or output transfer.
    TokenTransferFee,
    /// Any other counted cost not covered by the categories above.
    Other,
}

/// One counted cost, in raw units of `mint` (lamports for network fees).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeeEntry {
    /// Category of this cost.
    pub component: FeeComponent,
    /// Amount in raw units of `mint` (lamports for lamport-denominated components).
    pub raw: u128,
    /// Mint the amount is denominated in.
    pub mint: Pubkey,
}

impl FeeEntry {
    /// Creates an entry from a `u64` raw amount, widened to `u128`.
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
    /// Creates an empty ledger.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends an existing [`FeeEntry`] to the ledger.
    pub fn push(&mut self, entry: FeeEntry) {
        self.entries.push(entry);
    }

    /// Records a cost of `raw` units of `mint`; zero amounts are ignored.
    pub fn add(&mut self, component: FeeComponent, raw: u64, mint: Pubkey) {
        if raw > 0 {
            self.entries.push(FeeEntry::new(component, raw, mint));
        }
    }

    /// Returns all ledger entries in insertion order.
    pub fn entries(&self) -> &[FeeEntry] {
        &self.entries
    }

    /// Returns the saturating (`u128::MAX`-clamped) total of entries denominated in `mint`.
    pub fn total_for(&self, mint: &Pubkey) -> u128 {
        // Saturating accumulation: an overflowing ledger must clamp at
        // u128::MAX (fail-visible in callers' comparisons), never wrap
        // around to a small total that looks cheap.
        self.entries
            .iter()
            .filter(|e| &e.mint == mint)
            .fold(0u128, |acc, e| acc.saturating_add(e.raw))
    }

    /// Returns the saturating total of lamport-denominated entries (network/priority fees, Jito tips).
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

    /// Returns `true` if the ledger contains no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl FeeComponent {
    /// Returns `true` if this component is denominated in lamports (SOL), not a loan/quote mint.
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
    /// Slot (from the clock context) at which the quote was computed.
    pub slot: Slot,
    /// Provider that supplied the underlying snapshots.
    pub provider: ProviderId,
    /// `(account, data_digest)` pairs for every snapshot the quote was computed from, sorted by account.
    pub account_digests: Vec<(Pubkey, u64)>,
    /// Local time the quote finished computing, in nanoseconds since the Unix epoch.
    pub computed_at_ns: UnixTimestampNs,
}

impl QuoteProvenance {
    /// Builds provenance from a clock context and the snapshots a quote was computed from.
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

/// Returns the current system time as nanoseconds since the Unix epoch (0 if before the epoch).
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
    fn coherence_includes_clock_slot_in_the_spread() {
        let pool = Pubkey::new_unique();
        let view = SnapshotView::new(
            ClockContext {
                slot: Slot(12),
                epoch: 0,
                unix_timestamp: 0,
            },
            HashMap::from([(pool, snap(&pool, 10, b"pool"))]),
        );
        assert_eq!(
            view.coherent(1),
            Err(SnapshotRejection::Incoherent { spread_slots: 2 })
        );
        assert!(view.coherent(2).is_ok());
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
