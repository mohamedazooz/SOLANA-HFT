//! Provider abstraction: account fetching with health tracking and failover.
//!
//! Only ingestion/provider layers own external connections (AGENTS.md #4).

use arb_errors::{ArbError, ArbResult, ProviderError};
use arb_types::{AccountSnapshot, ClockContext, ProviderId, Slot, UnixTimestampNs, WriteVersion};
use solana_pubkey::Pubkey;
use tracing::warn;

/// Fetches account snapshots and cluster clock context.
pub trait AccountFetcher: Send + Sync {
    fn provider_id(&self) -> &ProviderId;

    fn fetch_accounts(&self, keys: &[Pubkey]) -> ArbResult<Vec<AccountSnapshot>>;

    fn fetch_clock(&self) -> ArbResult<ClockContext>;

    /// Fetch clock and account snapshots through the same provider instance.
    /// Providers with context-aware batch APIs should override this method.
    fn fetch_clock_and_accounts(
        &self,
        keys: &[Pubkey],
    ) -> ArbResult<(ClockContext, Vec<AccountSnapshot>)> {
        let clock = self.fetch_clock()?;
        let accounts = self.fetch_accounts(keys)?;
        Ok((clock, accounts))
    }
}

#[derive(Debug)]
struct HealthState {
    consecutive_failures: u32,
    unavailable_until_ms: u64,
}

impl HealthState {
    fn new() -> Self {
        Self {
            consecutive_failures: 0,
            unavailable_until_ms: 0,
        }
    }
}

const MAX_FAILURES_BEFORE_COOLDOWN: u32 = 3;
const COOLDOWN_MS: u64 = 1_000;

/// Ordered provider registry with health-based failover.
pub struct ProviderRegistry {
    providers: Vec<Box<dyn AccountFetcher>>,
    health: Vec<HealthState>,
}

impl ProviderRegistry {
    pub fn new(providers: Vec<Box<dyn AccountFetcher>>) -> ArbResult<Self> {
        if providers.is_empty() {
            return Err(ArbError::Provider(ProviderError::NoProvider));
        }
        let health = providers.iter().map(|_| HealthState::new()).collect();
        Ok(Self { providers, health })
    }

    pub fn len(&self) -> usize {
        self.providers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn mark_success(&mut self, idx: usize) {
        self.health[idx] = HealthState::new();
    }

    fn mark_failure(&mut self, idx: usize) {
        let state = &mut self.health[idx];
        state.consecutive_failures += 1;
        if state.consecutive_failures >= MAX_FAILURES_BEFORE_COOLDOWN {
            state.unavailable_until_ms = Self::now_ms() + COOLDOWN_MS;
            warn!(
                provider = %self.providers[idx].provider_id(),
                failures = state.consecutive_failures,
                "provider cooled down"
            );
        }
    }

    fn available(&self, idx: usize) -> bool {
        self.health[idx].unavailable_until_ms <= Self::now_ms()
    }

    /// Fetch accounts with failover; returns snapshots from the first healthy
    /// provider that answers.
    pub fn fetch_accounts(&mut self, keys: &[Pubkey]) -> ArbResult<Vec<AccountSnapshot>> {
        for idx in 0..self.providers.len() {
            if !self.available(idx) {
                continue;
            }
            match self.providers[idx].fetch_accounts(keys) {
                Ok(snaps) => {
                    self.mark_success(idx);
                    return Ok(snaps);
                }
                Err(e) => {
                    warn!(
                        provider = %self.providers[idx].provider_id(),
                        error = %e,
                        "provider fetch failed; failing over"
                    );
                    self.mark_failure(idx);
                }
            }
        }
        Err(ArbError::Provider(ProviderError::NoProvider))
    }

    /// Select one provider for both parts of a bootstrap/recovery snapshot.
    /// A provider is accepted only when its clock and account fetch both succeed;
    /// the registry never combines data from different providers.
    pub fn fetch_clock_and_accounts(
        &mut self,
        keys: &[Pubkey],
    ) -> ArbResult<(ClockContext, Vec<AccountSnapshot>)> {
        for idx in 0..self.providers.len() {
            if !self.available(idx) {
                continue;
            }
            match self.providers[idx].fetch_clock_and_accounts(keys) {
                Ok(bundle) => {
                    self.mark_success(idx);
                    return Ok(bundle);
                }
                Err(e) => {
                    warn!(
                        provider = %self.providers[idx].provider_id(),
                        error = %e,
                        "provider snapshot bundle failed; failing over without mixing providers"
                    );
                    self.mark_failure(idx);
                }
            }
        }
        Err(ArbError::Provider(ProviderError::NoProvider))
    }

    pub fn fetch_clock(&mut self) -> ArbResult<ClockContext> {
        for idx in 0..self.providers.len() {
            if !self.available(idx) {
                continue;
            }
            match self.providers[idx].fetch_clock() {
                Ok(clock) => {
                    self.mark_success(idx);
                    return Ok(clock);
                }
                Err(e) => {
                    warn!(
                        provider = %self.providers[idx].provider_id(),
                        error = %e,
                        "provider clock fetch failed; failing over"
                    );
                    self.mark_failure(idx);
                }
            }
        }
        Err(ArbError::Provider(ProviderError::NoProvider))
    }
}

/// Build an [`AccountSnapshot`] from raw RPC-style parts.
pub fn snapshot_from_parts(
    pubkey: Pubkey,
    owner: Pubkey,
    data: Vec<u8>,
    slot: u64,
    write_version: u64,
    provider: ProviderId,
) -> AccountSnapshot {
    AccountSnapshot {
        pubkey,
        owner,
        data: data.into(),
        slot: Slot(slot),
        write_version: WriteVersion(write_version),
        provider,
        received_at_ns: UnixTimestampNs(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StaticFetcher {
        id: ProviderId,
        fail: bool,
        slot: u64,
    }

    impl AccountFetcher for StaticFetcher {
        fn provider_id(&self) -> &ProviderId {
            &self.id
        }

        fn fetch_accounts(&self, keys: &[Pubkey]) -> ArbResult<Vec<AccountSnapshot>> {
            if self.fail {
                return Err(ArbError::Provider(ProviderError::Transport("down".into())));
            }
            Ok(keys
                .iter()
                .map(|k| {
                    snapshot_from_parts(
                        *k,
                        Pubkey::default(),
                        vec![0u8; 8],
                        self.slot,
                        1,
                        self.id.clone(),
                    )
                })
                .collect())
        }

        fn fetch_clock(&self) -> ArbResult<ClockContext> {
            if self.fail {
                return Err(ArbError::Provider(ProviderError::Transport("down".into())));
            }
            Ok(ClockContext {
                slot: Slot(self.slot),
                epoch: 0,
                unix_timestamp: 0,
            })
        }
    }

    #[test]
    fn empty_registry_is_rejected() {
        assert!(ProviderRegistry::new(Vec::new()).is_err());
    }

    #[test]
    fn failover_to_healthy_provider() {
        let mut reg = ProviderRegistry::new(vec![
            Box::new(StaticFetcher {
                id: ProviderId::new("a"),
                fail: true,
                slot: 1,
            }),
            Box::new(StaticFetcher {
                id: ProviderId::new("b"),
                fail: false,
                slot: 5,
            }),
        ])
        .unwrap();
        let keys = vec![Pubkey::new_unique()];
        let snaps = reg.fetch_accounts(&keys).unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].slot, Slot(5));
        assert_eq!(snaps[0].provider, ProviderId::new("b"));
        let clock = reg.fetch_clock().unwrap();
        assert_eq!(clock.slot, Slot(5));
    }

    #[test]
    fn all_unhealthy_is_typed_error() {
        let mut reg = ProviderRegistry::new(vec![Box::new(StaticFetcher {
            id: ProviderId::new("a"),
            fail: true,
            slot: 1,
        })])
        .unwrap();
        let keys = vec![Pubkey::new_unique()];
        for _ in 0..(MAX_FAILURES_BEFORE_COOLDOWN + 1) {
            let _ = reg.fetch_accounts(&keys);
        }
        assert!(matches!(
            reg.fetch_accounts(&keys),
            Err(ArbError::Provider(ProviderError::NoProvider))
        ));
    }
    struct SplitFailureFetcher {
        id: ProviderId,
        fail_accounts: bool,
        slot: u64,
    }

    impl AccountFetcher for SplitFailureFetcher {
        fn provider_id(&self) -> &ProviderId {
            &self.id
        }

        fn fetch_accounts(&self, keys: &[Pubkey]) -> ArbResult<Vec<AccountSnapshot>> {
            if self.fail_accounts {
                return Err(ArbError::Provider(ProviderError::Transport(
                    "accounts down".into(),
                )));
            }
            Ok(keys
                .iter()
                .map(|key| {
                    snapshot_from_parts(
                        *key,
                        Pubkey::default(),
                        vec![1],
                        self.slot,
                        1,
                        self.id.clone(),
                    )
                })
                .collect())
        }

        fn fetch_clock(&self) -> ArbResult<ClockContext> {
            Ok(ClockContext {
                slot: Slot(self.slot),
                epoch: 0,
                unix_timestamp: 0,
            })
        }
    }

    #[test]
    fn clock_and_accounts_fail_over_as_one_provider_bundle() {
        let key = Pubkey::new_unique();
        let mut registry = ProviderRegistry::new(vec![
            Box::new(SplitFailureFetcher {
                id: ProviderId::new("primary"),
                fail_accounts: true,
                slot: 10,
            }),
            Box::new(SplitFailureFetcher {
                id: ProviderId::new("backup"),
                fail_accounts: false,
                slot: 20,
            }),
        ])
        .unwrap();
        let (clock, accounts) = registry.fetch_clock_and_accounts(&[key]).unwrap();
        assert_eq!(clock.slot, Slot(20));
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].provider, ProviderId::new("backup"));
        assert_eq!(accounts[0].slot, clock.slot);
    }
}
