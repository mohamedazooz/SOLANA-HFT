//! Cached, program-scoped PDA derivation for Meteora DLMM.
//!
//! Seeds and account layouts are sourced from the pinned Meteora `commons` SDK.
//! This module performs address derivation only; it does not fetch or validate
//! on-chain account data. Account ownership/discriminator checks remain in the
//! adapter's decode path.

use commons::{
    BIN_ARRAY, BIN_ARRAY_BITMAP_SEED, ILM_BASE_KEY, ORACLE, PRESET_PARAMETER2, TOKEN_BADGE,
};
use solana_pubkey::Pubkey;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

const DEFAULT_CACHE_CAPACITY: usize = 16_384;

/// A program-derived address together with the canonical bump used to
/// derive it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DerivedPda {
    /// The derived program-derived address.
    pub address: Pubkey,
    /// The canonical bump byte used to derive `address`.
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
    LbPairWithPreset {
        preset: Pubkey,
        mint_a: Pubkey,
        mint_b: Pubkey,
    },
    CustomizableLbPair {
        mint_a: Pubkey,
        mint_b: Pubkey,
    },
    PermissionLbPair {
        base: Pubkey,
        mint_a: Pubkey,
        mint_b: Pubkey,
        bin_step: u16,
    },
    PresetParameter2 {
        index: u16,
    },
    RewardVault {
        lb_pair: Pubkey,
        index: u64,
    },
    TokenBadge {
        mint: Pubkey,
    },
    Oracle {
        lb_pair: Pubkey,
    },
    Reserve {
        lb_pair: Pubkey,
        mint: Pubkey,
    },
    BinArray {
        lb_pair: Pubkey,
        index: i64,
    },
    BitmapExtension {
        lb_pair: Pubkey,
    },
    EventAuthority,
}

#[derive(Debug, Default)]
struct CacheState {
    entries: HashMap<PdaKey, DerivedPda>,
    insertion_order: VecDeque<PdaKey>,
}

#[derive(Debug, Default)]
struct CacheInner {
    state: RwLock<CacheState>,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
}

/// Lightweight cache counters, useful for benchmarks and operational metrics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PdaCacheStats {
    /// Number of PDA entries currently held in the cache.
    pub entries: usize,
    /// Maximum number of entries the cache will hold (at least 1).
    pub capacity: usize,
    /// Cumulative cache hits since deriver creation or the last clear.
    pub hits: u64,
    /// Cumulative cache misses since deriver creation or the last clear.
    pub misses: u64,
    /// Cumulative oldest-entry evictions caused by the capacity bound.
    pub evictions: u64,
}

/// Derives DLMM PDAs against one explicit program id and shares a bounded cache
/// across clones. The program id is part of the deriver instance, preventing
/// accidental reuse of mainnet addresses for local/test program ids.
#[derive(Debug, Clone)]
pub struct PdaDeriver {
    program_id: Pubkey,
    capacity: usize,
    cache: Arc<CacheInner>,
}

impl PdaDeriver {
    /// Create a deriver bound to `program_id` with the default cache capacity.
    pub fn new(program_id: Pubkey) -> Self {
        Self::with_capacity(program_id, DEFAULT_CACHE_CAPACITY)
    }

    /// Create a deriver bound to `program_id` with an explicit cache
    /// capacity (values below 1 are raised to 1).
    pub fn with_capacity(program_id: Pubkey, capacity: usize) -> Self {
        Self {
            program_id,
            capacity: capacity.max(1),
            cache: Arc::new(CacheInner::default()),
        }
    }

    /// Return the program ID this deriver is bound to.
    pub fn program_id(&self) -> Pubkey {
        self.program_id
    }

    fn get_or_derive(&self, key: PdaKey, seeds: &[&[u8]]) -> DerivedPda {
        // Hot path: concurrent readers do not serialize with one another.
        if let Some(value) = self
            .cache
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get(&key)
            .copied()
        {
            self.cache.hits.fetch_add(1, Ordering::Relaxed);
            return value;
        }

        self.cache.misses.fetch_add(1, Ordering::Relaxed);
        // Do the curve/PDA search outside the write lock. A racing thread may
        // derive the same value; the write-side recheck below deduplicates it.
        let (address, bump) = Pubkey::find_program_address(seeds, &self.program_id);
        let derived = DerivedPda { address, bump };

        let mut state = self
            .cache
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = state.entries.get(&key).copied() {
            return existing;
        }

        if state.entries.len() >= self.capacity {
            if let Some(oldest) = state.insertion_order.pop_front() {
                state.entries.remove(&oldest);
                self.cache.evictions.fetch_add(1, Ordering::Relaxed);
            }
        }
        state.entries.insert(key, derived);
        state.insertion_order.push_back(key);
        derived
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

    /// Current permissionless pool PDA using a PresetParameter2 account.
    pub fn lb_pair_with_preset(
        &self,
        preset: Pubkey,
        mint_x: Pubkey,
        mint_y: Pubkey,
    ) -> DerivedPda {
        let (mint_a, mint_b) = if mint_x <= mint_y {
            (mint_x, mint_y)
        } else {
            (mint_y, mint_x)
        };
        self.get_or_derive(
            PdaKey::LbPairWithPreset {
                preset,
                mint_a,
                mint_b,
            },
            &[preset.as_ref(), mint_a.as_ref(), mint_b.as_ref()],
        )
    }

    /// Customizable permissionless pool PDA.
    pub fn customizable_lb_pair(&self, mint_x: Pubkey, mint_y: Pubkey) -> DerivedPda {
        let (mint_a, mint_b) = if mint_x <= mint_y {
            (mint_x, mint_y)
        } else {
            (mint_y, mint_x)
        };
        self.get_or_derive(
            PdaKey::CustomizableLbPair { mint_a, mint_b },
            &[ILM_BASE_KEY.as_ref(), mint_a.as_ref(), mint_b.as_ref()],
        )
    }

    /// Permissioned pool PDA; the base signer is part of the seed tuple.
    pub fn permission_lb_pair(
        &self,
        base: Pubkey,
        mint_x: Pubkey,
        mint_y: Pubkey,
        bin_step: u16,
    ) -> DerivedPda {
        let (mint_a, mint_b) = if mint_x <= mint_y {
            (mint_x, mint_y)
        } else {
            (mint_y, mint_x)
        };
        let bin_step_le = bin_step.to_le_bytes();
        self.get_or_derive(
            PdaKey::PermissionLbPair {
                base,
                mint_a,
                mint_b,
                bin_step,
            },
            &[
                base.as_ref(),
                mint_a.as_ref(),
                mint_b.as_ref(),
                &bin_step_le,
            ],
        )
    }

    /// Derive the `PresetParameter2` PDA for preset `index`.
    pub fn preset_parameter_v2(&self, index: u16) -> DerivedPda {
        let index_le = index.to_le_bytes();
        self.get_or_derive(
            PdaKey::PresetParameter2 { index },
            &[PRESET_PARAMETER2, &index_le],
        )
    }

    /// Derive the reward vault PDA for reward `index` of `lb_pair`.
    pub fn reward_vault(&self, lb_pair: Pubkey, index: u64) -> DerivedPda {
        let index_le = index.to_le_bytes();
        self.get_or_derive(
            PdaKey::RewardVault { lb_pair, index },
            &[lb_pair.as_ref(), &index_le],
        )
    }

    /// Derive the token badge PDA for `mint`.
    pub fn token_badge(&self, mint: Pubkey) -> DerivedPda {
        self.get_or_derive(PdaKey::TokenBadge { mint }, &[TOKEN_BADGE, mint.as_ref()])
    }

    /// Derive the oracle PDA for the classic DLMM bin pair `lb_pair`.
    pub fn oracle(&self, lb_pair: Pubkey) -> DerivedPda {
        self.get_or_derive(PdaKey::Oracle { lb_pair }, &[ORACLE, lb_pair.as_ref()])
    }

    /// Derive the reserve PDA holding `mint` for the classic DLMM bin pair
    /// `lb_pair`.
    pub fn reserve(&self, lb_pair: Pubkey, mint: Pubkey) -> DerivedPda {
        self.get_or_derive(
            PdaKey::Reserve { lb_pair, mint },
            &[lb_pair.as_ref(), mint.as_ref()],
        )
    }

    /// Derive the bin-array PDA for bin array `index` of the classic DLMM
    /// bin pair `lb_pair`.
    pub fn bin_array(&self, lb_pair: Pubkey, index: i64) -> DerivedPda {
        let index_le = index.to_le_bytes();
        self.get_or_derive(
            PdaKey::BinArray { lb_pair, index },
            &[BIN_ARRAY, lb_pair.as_ref(), &index_le],
        )
    }

    /// Derive the bin-array bitmap extension PDA for the classic DLMM bin
    /// pair `lb_pair`.
    pub fn bitmap_extension(&self, lb_pair: Pubkey) -> DerivedPda {
        self.get_or_derive(
            PdaKey::BitmapExtension { lb_pair },
            &[BIN_ARRAY_BITMAP_SEED, lb_pair.as_ref()],
        )
    }

    /// Derive the event authority PDA for this deriver's program.
    pub fn event_authority(&self) -> DerivedPda {
        self.get_or_derive(PdaKey::EventAuthority, &[b"__event_authority"])
    }

    /// Snapshot the current cache entry count, capacity, and cumulative
    /// hit, miss, and eviction counters.
    pub fn cache_stats(&self) -> PdaCacheStats {
        let entries = self
            .cache
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .len();
        PdaCacheStats {
            entries,
            capacity: self.capacity,
            hits: self.cache.hits.load(Ordering::Relaxed),
            misses: self.cache.misses.load(Ordering::Relaxed),
            evictions: self.cache.evictions.load(Ordering::Relaxed),
        }
    }

    /// Clear cached addresses and reset counters. Safe because derivation is
    /// deterministic and cache entries contain no account-state assumptions.
    pub fn clear_cache(&self) {
        *self
            .cache
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = CacheState::default();
        self.cache.hits.store(0, Ordering::Relaxed);
        self.cache.misses.store(0, Ordering::Relaxed);
        self.cache.evictions.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use commons::{
        derive_bin_array_bitmap_extension, derive_bin_array_pda,
        derive_customizable_permissionless_lb_pair, derive_event_authority_pda,
        derive_lb_pair_pda2, derive_lb_pair_with_preset_parameter_key, derive_oracle_pda,
        derive_permission_lb_pair_pda, derive_preset_parameter_pda_v2, derive_reserve_pda,
        derive_reward_vault_pda, derive_token_badge_pda,
    };

    #[test]
    fn matches_pinned_commons_sdk_for_account_pdas() {
        let deriver = PdaDeriver::new(commons::dlmm::ID);
        let pair = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();

        let preset = Pubkey::new_unique();
        let (preset_pair, preset_pair_bump) =
            derive_lb_pair_with_preset_parameter_key(preset, mint, mint_y);
        assert_eq!(
            deriver.lb_pair_with_preset(preset, mint, mint_y),
            DerivedPda {
                address: preset_pair,
                bump: preset_pair_bump
            }
        );
        let (custom_pair, custom_pair_bump) =
            derive_customizable_permissionless_lb_pair(mint, mint_y);
        assert_eq!(
            deriver.customizable_lb_pair(mint, mint_y),
            DerivedPda {
                address: custom_pair,
                bump: custom_pair_bump
            }
        );
        let base = Pubkey::new_unique();
        let (permission_pair, permission_pair_bump) =
            derive_permission_lb_pair_pda(base, mint, mint_y, 25);
        assert_eq!(
            deriver.permission_lb_pair(base, mint, mint_y, 25),
            DerivedPda {
                address: permission_pair,
                bump: permission_pair_bump
            }
        );
        let (preset2, preset2_bump) = derive_preset_parameter_pda_v2(7);
        assert_eq!(
            deriver.preset_parameter_v2(7),
            DerivedPda {
                address: preset2,
                bump: preset2_bump
            }
        );
        let (reward, reward_bump) = derive_reward_vault_pda(pair, 1);
        assert_eq!(
            deriver.reward_vault(pair, 1),
            DerivedPda {
                address: reward,
                bump: reward_bump
            }
        );
        let (badge, badge_bump) = derive_token_badge_pda(mint);
        assert_eq!(
            deriver.token_badge(mint),
            DerivedPda {
                address: badge,
                bump: badge_bump
            }
        );

        let (oracle, oracle_bump) = derive_oracle_pda(pair);
        assert_eq!(
            deriver.oracle(pair),
            DerivedPda {
                address: oracle,
                bump: oracle_bump,
            }
        );
        let (pair_v2, pair_bump) = derive_lb_pair_pda2(mint, mint_y, 25, 100);
        assert_eq!(
            deriver.lb_pair_v2(mint, mint_y, 25, 100),
            DerivedPda {
                address: pair_v2,
                bump: pair_bump,
            }
        );
        let (reserve, reserve_bump) = derive_reserve_pda(mint, pair);
        assert_eq!(
            deriver.reserve(pair, mint),
            DerivedPda {
                address: reserve,
                bump: reserve_bump,
            }
        );
        let (bin_array, bin_array_bump) = derive_bin_array_pda(pair, -17);
        assert_eq!(
            deriver.bin_array(pair, -17),
            DerivedPda {
                address: bin_array,
                bump: bin_array_bump,
            }
        );
        let (bitmap, bitmap_bump) = derive_bin_array_bitmap_extension(pair);
        assert_eq!(
            deriver.bitmap_extension(pair),
            DerivedPda {
                address: bitmap,
                bump: bitmap_bump,
            }
        );
        let (event_authority, event_bump) = derive_event_authority_pda();
        assert_eq!(
            deriver.event_authority(),
            DerivedPda {
                address: event_authority,
                bump: event_bump,
            }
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
    fn cloned_derivers_share_cache_and_clear_resets_all_counters() {
        let deriver = PdaDeriver::with_capacity(commons::dlmm::ID, 4);
        let clone = deriver.clone();
        let pair = Pubkey::new_unique();

        let first = deriver.oracle(pair);
        assert_eq!(clone.oracle(pair), first);
        assert_eq!(deriver.cache_stats().entries, 1);
        assert_eq!(deriver.cache_stats().hits, 1);

        clone.clear_cache();
        let stats = deriver.cache_stats();
        assert_eq!(stats.entries, 0);
        assert_eq!(stats.hits, 0);
        assert_eq!(stats.misses, 0);
        assert_eq!(stats.evictions, 0);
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
