//! Per-loop discovery key cache.

use arb_state::AccountStore;
use arb_strategy::ArbLoop;
use solana_pubkey::Pubkey;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub(crate) struct DiscoveryCacheEntry {
    pub keys: Vec<Pubkey>,
    pub fingerprint: u64,
}

pub(crate) type PoolBundleCacheKey = (Pubkey, Pubkey, Pubkey);

pub(crate) fn pool_bundle_cache_key(loop_def: &ArbLoop) -> PoolBundleCacheKey {
    (loop_def.flash_reserve, loop_def.pool_a, loop_def.pool_b)
}

#[derive(Debug, Default)]
pub(crate) struct PoolBundleCache {
    entries: HashMap<PoolBundleCacheKey, DiscoveryCacheEntry>,
}

impl PoolBundleCache {
    pub fn keys_if_fresh(&self, key: &PoolBundleCacheKey, fingerprint: u64) -> Option<Vec<Pubkey>> {
        self.entries.get(key).and_then(|entry| {
            if entry.fingerprint == fingerprint {
                Some(entry.keys.clone())
            } else {
                None
            }
        })
    }

    pub fn store(&mut self, key: PoolBundleCacheKey, keys: Vec<Pubkey>, fingerprint: u64) {
        self.entries
            .insert(key, DiscoveryCacheEntry { keys, fingerprint });
    }

    pub fn invalidate(&mut self, key: &PoolBundleCacheKey) -> bool {
        self.entries.remove(key).is_some()
    }
}

pub(crate) fn mix_fingerprint(mut h: u64, value: u64) -> u64 {
    h = h.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^ value.rotate_left(17)
}

pub(crate) fn loop_discovery_fingerprint(store: &AccountStore, loop_def: &ArbLoop) -> u64 {
    let mut fp = 0u64;
    for key in [loop_def.flash_reserve, loop_def.pool_a, loop_def.pool_b] {
        if let Some(snap) = store.get(&key) {
            fp = mix_fingerprint(fp, snap.slot.0);
            fp = mix_fingerprint(fp, snap.write_version.0);
            fp = mix_fingerprint(fp, snap.data_digest());
        }
    }
    fp
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_ingestion::AccountUpdate;
    use arb_types::{ProviderId, UnixTimestampNs};
    use std::sync::Arc;

    fn store_update(store: &AccountStore, pubkey: Pubkey, slot: u64, write_version: u64, byte: u8) {
        store
            .apply(AccountUpdate {
                pubkey,
                owner: Pubkey::new_unique(),
                data: Arc::from([byte; 8]),
                slot,
                write_version,
                provider: ProviderId::new("test"),
                received_at_ns: UnixTimestampNs(1),
            })
            .expect("test store update");
    }

    #[test]
    fn mix_fingerprint_is_deterministic_and_sensitive() {
        let a = mix_fingerprint(mix_fingerprint(0, 1), 2);
        let b = mix_fingerprint(mix_fingerprint(0, 1), 2);
        assert_eq!(a, b);
        assert_ne!(a, mix_fingerprint(mix_fingerprint(0, 1), 3));
    }

    #[test]
    fn loop_discovery_fingerprint_tracks_layout_changes() {
        let loop_def = ArbLoop {
            flash_reserve: Pubkey::new_unique(),
            loan_mint: Pubkey::new_unique(),
            pool_a: Pubkey::new_unique(),
            pool_b: Pubkey::new_unique(),
        };
        let store = AccountStore::new();
        let fp_empty = loop_discovery_fingerprint(&store, &loop_def);

        store_update(&store, loop_def.pool_a, 10, 1, 1);
        let fp_one = loop_discovery_fingerprint(&store, &loop_def);
        assert_ne!(fp_empty, fp_one);

        store_update(&store, loop_def.pool_a, 10, 2, 1);
        let fp_bump = loop_discovery_fingerprint(&store, &loop_def);
        assert_ne!(fp_one, fp_bump);
    }

    #[test]
    fn pool_bundle_cache_honors_fingerprint() {
        let key = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let mut cache = PoolBundleCache::default();
        let keys = vec![Pubkey::new_unique()];
        cache.store(key, keys.clone(), 42);
        assert_eq!(cache.keys_if_fresh(&key, 42), Some(keys));
        assert_eq!(cache.keys_if_fresh(&key, 43), None);
    }
}
