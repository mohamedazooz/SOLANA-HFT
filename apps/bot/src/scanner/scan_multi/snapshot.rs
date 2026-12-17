use super::*;

#[derive(Default)]
struct SharedRpcClientCacheState {
    entries: std::collections::HashMap<(String, u64), std::sync::Arc<RpcClient>>,
    insertion_order: std::collections::VecDeque<(String, u64)>,
}

type SharedRpcClientCache = std::sync::Mutex<SharedRpcClientCacheState>;

static SHARED_RPC_CLIENT_CACHE: std::sync::OnceLock<SharedRpcClientCache> =
    std::sync::OnceLock::new();

fn evict_oldest_cache_entry<K, V>(
    entries: &mut std::collections::HashMap<K, V>,
    insertion_order: &mut std::collections::VecDeque<K>,
) -> bool
where
    K: Eq + std::hash::Hash,
{
    while let Some(oldest_key) = insertion_order.pop_front() {
        if entries.remove(&oldest_key).is_some() {
            return true;
        }
    }
    false
}

/// Reuse one HTTP transport per endpoint/timeout so sequential route quotes
/// retain the underlying HTTP connection pool instead of rebuilding it for
/// every account batch. The cache is bounded; in-flight callers keep their
/// Arc even when old entries are evicted.
pub(super) fn shared_rpc_client(url: &str, timeout: Duration) -> std::sync::Arc<RpcClient> {
    let timeout_ns = timeout
        .as_secs()
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::from(timeout.subsec_nanos()));
    let key = (url.to_owned(), timeout_ns);
    let cache = SHARED_RPC_CLIENT_CACHE.get_or_init(Default::default);

    {
        let state = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(client) = state.entries.get(&key) {
            return std::sync::Arc::clone(client);
        }
    }

    let client = std::sync::Arc::new(RpcClient::new_with_timeout_and_commitment(
        url.to_owned(),
        timeout,
        CommitmentConfig::confirmed(),
    ));
    let mut state = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = state.entries.get(&key) {
        return std::sync::Arc::clone(existing);
    }
    if state.entries.len() >= 32 {
        let SharedRpcClientCacheState {
            entries,
            insertion_order,
        } = &mut *state;
        let _ = evict_oldest_cache_entry(entries, insertion_order);
    }
    state.insertion_order.push_back(key.clone());
    state.entries.insert(key, std::sync::Arc::clone(&client));
    client
}

pub(super) fn snapshot_batches(requested_keys: &[Pubkey]) -> Vec<Vec<Pubkey>> {
    let mut keys = requested_keys
        .iter()
        .copied()
        .filter(|key| *key != CLOCK_SYSVAR_ID)
        .collect::<Vec<_>>();
    keys.sort_unstable();
    keys.dedup();
    if keys.is_empty() {
        return vec![vec![CLOCK_SYSVAR_ID]];
    }
    keys.chunks(99)
        .map(|chunk| {
            let mut batch = chunk.to_vec();
            batch.push(CLOCK_SYSVAR_ID);
            batch.sort_unstable();
            batch
        })
        .collect()
}

pub(super) fn fetch_snapshot_view(
    urls: &[String],
    requested_keys: &[Pubkey],
) -> Result<SnapshotView, Box<dyn Error>> {
    // Each getMultipleAccounts request is <=100 accounts (including Clock).
    // Requests are issued concurrently and accepted only if every response
    // reports the exact same context.slot. Different slots are retried, never
    // merged into a synthetic "coherent" view.
    let batches = snapshot_batches(requested_keys);
    let mut failures = Vec::new();
    for (provider_index, url) in urls.iter().enumerate() {
        for attempt in 0..3u32 {
            let responses = std::thread::scope(|scope| {
                let handles = batches
                    .iter()
                    .map(|batch| {
                        let batch = batch.clone();
                        let url = url.clone();
                        scope.spawn(move || {
                            let rpc = shared_rpc_client(&url, Duration::from_secs(12));
                            rpc.get_multiple_accounts_with_commitment(
                                &batch,
                                CommitmentConfig::confirmed(),
                            )
                            .map(|response| (batch, response))
                            .map_err(|error| error.to_string())
                        })
                    })
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .map_err(|_| "snapshot batch worker panicked".to_string())?
                    })
                    .collect::<Result<Vec<_>, String>>()
            });

            let responses = match responses {
                Ok(responses) => responses,
                Err(error) => {
                    let safe_error = error.to_string().replace(url, "<redacted-rpc-endpoint>");
                    failures.push(format!(
                        "provider #{} attempt {}: {safe_error}",
                        provider_index + 1,
                        attempt + 1
                    ));
                    continue;
                }
            };
            let Some((_, first_response)) = responses.first() else {
                failures.push(format!(
                    "provider #{} returned no snapshot batches",
                    provider_index + 1
                ));
                continue;
            };
            let context_slot = first_response.context.slot;
            if responses
                .iter()
                .any(|(_, response)| response.context.slot != context_slot)
            {
                failures.push(format!(
                    "provider #{} attempt {} returned mixed context slots across {} account batches",
                    provider_index + 1,
                    attempt + 1,
                    responses.len()
                ));
                continue;
            }

            let mut clock_context: Option<ClockContext> = None;
            let mut entries = HashMap::new();
            let received_at_ns = now_unix_ns();
            let provider = ProviderId::new("scanner-http-snapshot");
            let mut invalid_batch = None;
            for (batch, response) in responses {
                if response.value.len() != batch.len() {
                    invalid_batch = Some("RPC returned an unexpected account count".to_string());
                    break;
                }
                let Some(clock_index) = batch.iter().position(|key| *key == CLOCK_SYSVAR_ID) else {
                    invalid_batch = Some("snapshot batch omitted the Clock sysvar key".to_string());
                    break;
                };
                let Some(clock_account) = response.value[clock_index].as_ref() else {
                    invalid_batch = Some("RPC omitted the Clock sysvar account".to_string());
                    break;
                };
                if clock_account.data.len() < 40 {
                    invalid_batch = Some("RPC returned a truncated Clock sysvar".to_string());
                    break;
                }
                let epoch = u64::from_le_bytes(clock_account.data[16..24].try_into()?);
                let unix_timestamp = i64::from_le_bytes(clock_account.data[32..40].try_into()?);
                let current_clock = ClockContext {
                    slot: Slot(context_slot),
                    epoch,
                    unix_timestamp,
                };
                if clock_context.is_some_and(|clock| clock != current_clock) {
                    invalid_batch =
                        Some("Clock sysvar differed between same-slot account batches".to_string());
                    break;
                }
                clock_context = Some(current_clock);

                for (key, account) in batch.into_iter().zip(response.value) {
                    if let Some(account) = account {
                        entries.insert(
                            key,
                            AccountSnapshot {
                                pubkey: key,
                                owner: account.owner,
                                data: account.data.into(),
                                slot: Slot(context_slot),
                                write_version: WriteVersion(0),
                                provider: provider.clone(),
                                received_at_ns,
                            },
                        );
                    }
                }
            }
            if let Some(error) = invalid_batch {
                failures.push(format!(
                    "provider #{} attempt {}: {error}",
                    provider_index + 1,
                    attempt + 1
                ));
                continue;
            }
            let Some(clock) = clock_context else {
                failures.push(format!(
                    "provider #{} did not yield a Clock context",
                    provider_index + 1
                ));
                continue;
            };
            return Ok(SnapshotView::new(clock, entries));
        }
    }
    Err(format!(
        "coherent same-slot route snapshot failed: {}",
        failures.join(" | ")
    )
    .into())
}

pub(super) fn merge_discovered_keys(
    base: &[Pubkey],
    a: &DiscoveredKeys,
    b: &DiscoveredKeys,
    flash: &[Pubkey],
) -> Vec<Pubkey> {
    let mut keys = base.to_vec();
    keys.extend(a.required.iter().chain(a.optional.iter()).copied());
    keys.extend(b.required.iter().chain(b.optional.iter()).copied());
    keys.extend(flash.iter().copied());
    keys.push(CLOCK_SYSVAR_ID);
    keys.sort_unstable();
    keys.dedup();
    keys
}

#[cfg(test)]
mod rpc_client_cache_tests {
    use super::shared_rpc_client;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn http_clients_are_reused_per_endpoint_and_timeout_policy() {
        let endpoint = "http://127.0.0.1:18899";
        let first = shared_rpc_client(endpoint, Duration::from_secs(12));
        let second = shared_rpc_client(endpoint, Duration::from_secs(12));
        let priority_fee = shared_rpc_client(endpoint, Duration::from_secs(4));

        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &priority_fee));
    }
}

#[cfg(test)]
mod rpc_client_cache_eviction_tests {
    use super::evict_oldest_cache_entry;
    use std::collections::{HashMap, VecDeque};

    #[test]
    fn cache_capacity_evicts_only_the_oldest_entry() {
        let mut entries = HashMap::from([(1usize, "old"), (2usize, "new")]);
        let mut insertion_order = VecDeque::from([1usize, 2]);

        assert!(evict_oldest_cache_entry(&mut entries, &mut insertion_order));

        assert!(!entries.contains_key(&1));
        assert_eq!(entries.get(&2), Some(&"new"));
        assert_eq!(insertion_order, VecDeque::from([2usize]));
    }
}

pub(super) fn ensure_pool_unchanged(
    before: &SnapshotView,
    after: &SnapshotView,
    pool: &Pubkey,
) -> Result<(), Box<dyn Error>> {
    let before_digest = before.get(pool).map(AccountSnapshot::data_digest);
    let after_digest = after.get(pool).map(AccountSnapshot::data_digest);
    if before_digest.is_none() || before_digest != after_digest {
        return Err(format!("pool {pool} changed while discovering its quote account set; retry on the next WebSocket update").into());
    }
    Ok(())
}
