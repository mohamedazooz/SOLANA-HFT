//! Cached, program-scoped PDA derivation for Meteora DLMM.
//!
//! Seeds and account layouts are sourced from the pinned Meteora `commons` SDK.
//! This module performs address derivation only; it does not fetch or validate
//! on-chain account data. Account ownership/discriminator checks remain in the
//! adapter's decode path.

use commons::{BIN_ARRAY, BIN_ARRAY_BITMAP_SEED, ORACLE};
use solana_pubkey::Pubkey;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

const DEFAULT_CACHE_CAPACITY: usize = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DerivedPda {
    pub address: Pubkey,
    pub bump: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PdaKey {
    LbPairV2 {
        mint_a: Pubkey,
        mint_b: Pubkey,
        bin_step: u16,
        base_factor: u16,
    },
    Oracle { lb_pair: Pubkey },
    Reserve { lb_pair: Pubkey, mint: Pubkey },
    BinArray { lb_pair: Pubkey, index: i64 },
    BitmapExtension { lb_pair: Pubkey },
    EventAuthority,
}

#[derive(Debug, Default)]
struct CacheState {
    entries: HashMap<PdaKey, DerivedPda>,
    insertion_order: VecDeque<PdaKey>,
    hits: u64,
    misses: u64,
    evictions: u64,
}

/// Lightweight cache counters, useful for benchmarks and operational metrics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PdaCacheStats {
    pub entries: usize,
    pub capacity: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

/// Derives DLMM PDAs against one explicit program id and shares a bounded cache
/// across clones. The program id is part of the deriver instance, preventing
/// accidental reuse of mainnet addresses for local/test program ids.
#[derive(Debug, Clone)]
pub struct PdaDeriver {
    program_id: Pubkey,
    capacity: usize,
    cache: Arc<Mutex<CacheState>>,
}

impl PdaDeriver {
    pub fn new(program_id: Pubkey) -> Self {
        Self::with_capacity(program_id, DEFAULT_CACHE_CAPACITY)
    }

    pub fn with_capacity(program_id: Pubkey, capacity: usize) -> Self {
        Self {
            program_id,
            capacity: capacity.max(1),
            cache: Arc::new(Mutex::new(CacheState::default())),
        }
    }

    pub fn program_id(&self) -> Pubkey {
        self.program_id
    }

    fn get_or_derive(&self, key: PdaKey, seeds: &[&[u8]]) -> DerivedPda {
        let mut cache = self.cache.lock().expect("DLMM PDA cache lock poisoned");
        if let Some(value) = cache.entries.get(&key).copied() {
            cache.hits = cache.hits.saturating_add(1);
            return value;
        }

        cache.misses = cache.misses.saturating_add(1);
        let (address, bump) = Pubkey::find_program_address(seeds, &self.program_id);
        let value = DerivedPda { address, bump };

        if cache.entries.len() >= self.capacity {
            if let Some(oldest) = cache.insertion_order.pop_front() {
                cache.entries.remove(&oldest);
                cache.evictions = cache.evictions.saturating_add(1);
            }
        }
        cache.entries.insert(key, value);
        cache.insertion_order.push_back(key);
        value
    }

    /// Permissionless pair v2: sorted mint bytes followed by LE bin_step and
    /// base_factor. Sorting is raw Pubkey order, never token-symbol order.
    pub fn lb_pair_v2(
        &self,
        mint_x: Pubkey,
        mint_y: Pubkey,
        bin_step: u16,
        base_factor: u16,
    ) -> DerivedPda {
        let (mint_a, mint_b) = if mint_x <= mint_y {
            (mint_x, mint_y)
        } else {
            (mint_y, mint_x)
        };
        let bin_step_le = bin_step.to_le_bytes();
        let base_factor_le = base_factor.to_le_bytes();
        self.get_or_derive(
            PdaKey::LbPairV2 {
                mint_a,
                mint_b,
                bin_step,
                base_factor,
            },
            &[
                mint_a.as_ref(),
                mint_b.as_ref(),
                &bin_step_le,
                &base_factor_le,
            ],
        )
    }

    pub fn oracle(&self, lb_pair: Pubkey) -> DerivedPda {
        self.get_or_derive(
            PdaKey::Oracle { lb_pair },
            &[ORACLE, lb_pair.as_ref()],
        )
    }

    pub fn reserve(&self, lb_pair: Pubkey, mint: Pubkey) -> DerivedPda {
        self.get_or_derive(
            PdaKey::Reserve { lb_pair, mint },
            &[lb_pair.as_ref(), mint.as_ref()],
        )
    }

    pub fn bin_array(&self, lb_pair: Pubkey, index: i64) -> DerivedPda {
        let index_le = index.to_le_bytes();
        self.get_or_derive(
            PdaKey::BinArray { lb_pair, index },
            &[BIN_ARRAY, lb_pair.as_ref(), &index_le],
        )
    }

    pub fn bitmap_extension(&self, lb_pair: Pubkey) -> DerivedPda {
        self.get_or_derive(
            PdaKey::BitmapExtension { lb_pair },
            &[BIN_ARRAY_BITMAP_SEED, lb_pair.as_ref()],
        )
    }

    pub fn event_authority(&self) -> DerivedPda {
        self.get_or_derive(PdaKey::EventAuthority, &[b"__event_authority"])
    }

    pub fn cache_stats(&self) -> PdaCacheStats {
        let cache = self.cache.lock().expect("DLMM PDA cache lock poisoned");
        PdaCacheStats {
            entries: cache.entries.len(),
            capacity: self.capacity,
            hits: cache.hits,
            misses: cache.misses,
            evictions: cache.evictions,
        }
    }

    /// Clear cached addresses and reset counters. Safe because derivation is
    /// deterministic and cache entries contain no account-state assumptions.
    pub fn clear_cache(&self) {
        *self.cache.lock().expect("DLMM PDA cache lock poisoned") = CacheState::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use commons::{
        derive_bin_array_bitmap_extension, derive_bin_array_pda, derive_event_authority_pda,
        derive_lb_pair_pda2, derive_oracle_pda, derive_reserve_pda,
    };

    #[test]
    fn matches_pinned_commons_sdk_for_account_pdas() {
        let deriver = PdaDeriver::new(commons::dlmm::ID);
        let pair = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();

        assert_eq!(deriver.oracle(pair).address, derive_oracle_pda(pair).0);
        assert_eq!(
            deriver.lb_pair_v2(mint, mint_y, 25, 100).address,
            derive_lb_pair_pda2(mint, mint_y, 25, 100).0
        );
        assert_eq!(
            deriver.reserve(pair, mint).address,
            derive_reserve_pda(mint, pair).0
        );
        assert_eq!(
            deriver.bin_array(pair, -17).address,
            derive_bin_array_pda(pair, -17).0
        );
        assert_eq!(
            deriver.bitmap_extension(pair).address,
            derive_bin_array_bitmap_extension(pair).0
        );
        assert_eq!(
            deriver.event_authority().address,
            derive_event_authority_pda().0
        );
    }

    #[test]
    fn cache_hits_and_evicts_oldest_entry_at_capacity() {
        let deriver = PdaDeriver::with_capacity(commons::dlmm::ID, 2);
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let c = Pubkey::new_unique();

        let first = deriver.oracle(a);
        assert_eq!(first, deriver.oracle(a));
        deriver.oracle(b);
        deriver.oracle(c);

        let stats = deriver.cache_stats();
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.capacity, 2);
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 3);
        assert_eq!(stats.evictions, 1);
    }

    #[test]
    fn program_id_isolated_between_derivers() {
        let pair = Pubkey::new_unique();
        let a = PdaDeriver::new(commons::dlmm::ID).oracle(pair);
        let b = PdaDeriver::new(Pubkey::new_unique()).oracle(pair);
        assert_ne!(a.address, b.address);
    }

    #[test]
    fn pair_v2_sorts_mints_independently_of_argument_order() {
        let deriver = PdaDeriver::new(commons::dlmm::ID);
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        assert_eq!(
            deriver.lb_pair_v2(a, b, 25, 100).address,
            deriver.lb_pair_v2(b, a, 25, 100).address
        );
    }
}
