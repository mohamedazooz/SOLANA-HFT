//! Yellowstone gRPC / multi-source feed normalization and relative latency
//! tracking (Plan Phase 4 §9.1–§9.2).

use crate::AccountUpdate;
use arb_errors::{ArbError, ArbResult, ConfigError};
use arb_types::{now_unix_ns, ProviderId};
use solana_pubkey::Pubkey;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
/// Kind of upstream stream an update arrived from, used for dedup and
/// authority decisions in [`MultiSourceNormalizer`].
pub enum StreamSourceKind {
    /// Yellowstone/Geyser gRPC stream; its `write_version` is the on-chain chain version.
    YellowstoneGrpc,
    /// Standard Solana RPC WebSocket subscription; authoritative for account
    /// state, keyed by feed-local write versions.
    RpcWebSocket,
    /// Best-effort shred-derived stream; never admitted as authoritative
    /// account state on its own.
    ShredStream,
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// Connection settings for a Yellowstone gRPC subscription.
pub struct YellowstoneGrpcConfig {
    /// gRPC endpoint URL; must start with `http://` or `https://`
    /// (enforced by `validate`).
    pub endpoint: String,
    /// Optional access token sent with the subscription, for providers that require one.
    pub x_token: Option<String>,
    /// Commitment level requested for streamed account state.
    pub commitment: String,
}

impl YellowstoneGrpcConfig {
    /// Reject configs whose endpoint is not an `http://` or `https://` URL.
    pub fn validate(&self) -> ArbResult<()> {
        if !(self.endpoint.starts_with("https://") || self.endpoint.starts_with("http://")) {
            return Err(ArbError::Config(ConfigError::InvalidValue {
                field: "GRPC_ENDPOINT",
                reason: "Yellowstone endpoint must start with http:// or https://".into(),
            }));
        }
        Ok(())
    }
}

/// Raw account payload emitted by a Yellowstone Geyser subscription.
#[derive(Debug, Clone)]
pub struct YellowstoneAccountNotice {
    /// Account that changed.
    pub pubkey: Pubkey,
    /// Program that owns the account.
    pub owner: Pubkey,
    /// Raw account data bytes notified by the stream.
    pub data: Arc<[u8]>,
    /// Bank slot of the notified account state.
    pub slot: u64,
    /// On-chain Geyser write (chain) version of this account state.
    pub write_version: u64,
    /// Name of the provider that emitted this notice; becomes the normalized update's provider identity.
    pub provider_name: String,
}

/// Returns true when `write_version` is the on-chain Geyser chain version (not
/// a bot-local PubSub sequence). Used for cross-provider merge and dedup keys
/// (`docs/adr/0004-multi-source-write-version-and-feed-merge.md`).
pub fn is_chain_provider(provider: &ProviderId) -> bool {
    matches!(provider.0.as_ref(), "yellowstone-grpc" | "geyser")
}

/// Convert a raw Yellowstone notice into a normalized [`AccountUpdate`],
/// stamping it with the current receive time.
pub fn normalize_yellowstone_update(notice: YellowstoneAccountNotice) -> AccountUpdate {
    AccountUpdate {
        pubkey: notice.pubkey,
        owner: notice.owner,
        data: notice.data,
        slot: notice.slot,
        write_version: notice.write_version,
        provider: ProviderId::new(&notice.provider_name),
        received_at_ns: now_unix_ns(),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
/// Per-provider arrival counters maintained by [`MultiSourceNormalizer`].
pub struct ProviderArrivalStats {
    /// Events that were the first arrival of their dedup key across all sources.
    pub first_arrivals: u64,
    /// Total events ingested from this provider, duplicates included.
    pub total_events: u64,
    /// Sum, over later duplicate arrivals, of the nanoseconds elapsed since
    /// the same dedup key first arrived from any source.
    pub cumulative_lag_ns: u64,
}

/// Dedup identity for multi-source normalization (`docs/adr/0004` §2).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum NormalizerDedupKey {
    Chain {
        pubkey: Pubkey,
        slot: u64,
        write_version: u64,
    },
    Local {
        pubkey: Pubkey,
        slot: u64,
        provider: ProviderId,
        write_version: u64,
    },
}

fn normalizer_dedup_key(update: &AccountUpdate) -> NormalizerDedupKey {
    if is_chain_provider(&update.provider) {
        NormalizerDedupKey::Chain {
            pubkey: update.pubkey,
            slot: update.slot,
            write_version: update.write_version,
        }
    } else {
        NormalizerDedupKey::Local {
            pubkey: update.pubkey,
            slot: update.slot,
            provider: update.provider.clone(),
            write_version: update.write_version,
        }
    }
}

/// Normalizes updates across concurrent streams (Yellowstone gRPC + WS fallback),
/// deduplicating by domain-aware keys and measuring first-arrival lead.
#[derive(Default)]
pub struct MultiSourceNormalizer {
    seen_keys: HashSet<NormalizerDedupKey>,
    first_seen_ns: HashMap<NormalizerDedupKey, u64>,
    stats: HashMap<String, ProviderArrivalStats>,
}

impl MultiSourceNormalizer {
    /// Create an empty normalizer with no seen keys or arrival statistics.
    pub fn new() -> Self {
        Self::default()
    }

    /// Normalizes one incoming update. Returns `Some(update)` only if it is new
    /// for `(pubkey, slot, write_version)` and came from a full-state source
    /// (`YellowstoneGrpc` or `RpcWebSocket`). `ShredStream` is best-effort and
    /// never admitted as authoritative account state on its own.
    pub fn ingest(
        &mut self,
        source: StreamSourceKind,
        update: AccountUpdate,
    ) -> Option<AccountUpdate> {
        const MAX_NORMALIZER_CACHE_ENTRIES: usize = 100_000;
        let key = normalizer_dedup_key(&update);
        let entry = if let Some(existing) = self.stats.get_mut(update.provider.0.as_ref()) {
            existing
        } else {
            self.stats.entry(update.provider.0.to_string()).or_default()
        };
        entry.total_events = entry.total_events.saturating_add(1);

        if let Some(&first_ns) = self.first_seen_ns.get(&key) {
            let lag = update.received_at_ns.0.saturating_sub(first_ns);
            entry.cumulative_lag_ns = entry.cumulative_lag_ns.saturating_add(lag);
        } else {
            if self.first_seen_ns.len() >= MAX_NORMALIZER_CACHE_ENTRIES {
                self.first_seen_ns.clear();
            }
            self.first_seen_ns
                .insert(key.clone(), update.received_at_ns.0);
            entry.first_arrivals = entry.first_arrivals.saturating_add(1);
        }

        if source == StreamSourceKind::ShredStream {
            return None;
        }
        if self.seen_keys.len() >= MAX_NORMALIZER_CACHE_ENTRIES {
            self.seen_keys.clear();
        }
        if !self.seen_keys.insert(key) {
            return None;
        }
        Some(update)
    }

    /// Per-provider arrival statistics keyed by provider name.
    pub fn stats(&self) -> &HashMap<String, ProviderArrivalStats> {
        &self.stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::UnixTimestampNs;

    #[test]
    fn normalizer_dedupes_across_sources_and_tracks_first_arrival() {
        let mut norm = MultiSourceNormalizer::new();
        let key = Pubkey::new_unique();
        let grpc = AccountUpdate {
            pubkey: key,
            owner: Pubkey::default(),
            data: Arc::from(&[1u8; 4][..]),
            slot: 100,
            write_version: 5,
            provider: ProviderId::new("yellowstone-grpc"),
            received_at_ns: UnixTimestampNs(1_000_000),
        };
        let ws = AccountUpdate {
            provider: ProviderId::new("ws"),
            received_at_ns: UnixTimestampNs(2_500_000),
            ..grpc.clone()
        };

        assert!(norm
            .ingest(StreamSourceKind::YellowstoneGrpc, grpc.clone())
            .is_some());
        assert!(norm
            .ingest(StreamSourceKind::RpcWebSocket, ws.clone())
            .is_some());

        let ws_dup = AccountUpdate {
            received_at_ns: UnixTimestampNs(3_000_000),
            ..ws
        };
        assert!(norm
            .ingest(StreamSourceKind::RpcWebSocket, ws_dup)
            .is_none());

        let shred = AccountUpdate {
            slot: 101,
            write_version: 1,
            provider: ProviderId::new("shred"),
            received_at_ns: UnixTimestampNs(3_000_000),
            ..grpc
        };
        assert!(norm.ingest(StreamSourceKind::ShredStream, shred).is_none());
        let stats = norm.stats();
        assert_eq!(stats["yellowstone-grpc"].first_arrivals, 1);
        assert_eq!(stats["ws"].first_arrivals, 1);
        assert_eq!(stats["ws"].total_events, 2);
        assert_eq!(stats["ws"].cumulative_lag_ns, 500_000);
    }
}
