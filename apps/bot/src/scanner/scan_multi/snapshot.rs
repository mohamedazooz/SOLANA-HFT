use super::*;

type RpcClientCacheKey = (String, u64);

#[derive(Default)]
struct SharedRpcClientCache {
    entries: HashMap<RpcClientCacheKey, Arc<RpcClient>>,
    insertion_order: std::collections::VecDeque<RpcClientCacheKey>,
}

impl SharedRpcClientCache {
    fn get(&self, key: &RpcClientCacheKey) -> Option<Arc<RpcClient>> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: RpcClientCacheKey, client: Arc<RpcClient>, capacity: usize) {
        if capacity == 0 {
            return;
        }
        if !self.entries.contains_key(&key) {
            while self.entries.len() >= capacity {
                let Some(oldest_key) = self.insertion_order.pop_front() else {
                    break;
                };
                self.entries.remove(&oldest_key);
            }
            self.insertion_order.push_back(key.clone());
        }
        self.entries.insert(key, client);
    }
}

static SHARED_RPC_CLIENT_CACHE: std::sync::OnceLock<std::sync::Mutex<SharedRpcClientCache>> =
    std::sync::OnceLock::new();

/// Reuse one HTTP client per endpoint/timeout so sequential snapshot and fee
/// requests retain the underlying connection pool. Only clients are cached;
/// account bytes and quote snapshots are always fetched fresh.
pub(super) fn shared_rpc_client(url: &str, timeout: Duration) -> Arc<RpcClient> {
    let timeout_ns = timeout.as_nanos().min(u128::from(u64::MAX)) as u64;
    let key = (url.to_owned(), timeout_ns);
    let cache = SHARED_RPC_CLIENT_CACHE.get_or_init(Default::default);

    {
        let entries = match cache.lock() {
            Ok(entries) => entries,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(client) = entries.get(&key) {
            return client;
        }
    }

    let client = Arc::new(RpcClient::new_with_timeout_and_commitment(
        url.to_owned(),
        timeout,
        CommitmentConfig::confirmed(),
    ));
    let mut entries = match cache.lock() {
        Ok(entries) => entries,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(existing) = entries.get(&key) {
        return existing;
    }
    // Keep the cache bounded while preserving the actual FIFO insertion order.
    entries.insert(key, Arc::clone(&client), 32);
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
                    let safe_error = redact_snapshot_error(&error.to_string(), url);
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

/// RPC clients can rewrite a configured URL before it appears in the error
/// text, for example by inserting `/` before `?`. Exact replacement is not
/// enough: strip every URL so query-string API keys cannot reach logs.
pub(super) fn redact_snapshot_error(error: &str, configured_url: &str) -> String {
    let safe = if configured_url.is_empty() {
        error.to_string()
    } else {
        error.replace(configured_url, "<redacted-rpc-endpoint>")
    };
    redact_urls_in_text(&safe)
}

fn redact_urls_in_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = ["https://", "http://", "wss://", "ws://"]
        .iter()
        .filter_map(|scheme| rest.find(scheme))
        .min()
    {
        output.push_str(&rest[..start]);
        output.push_str("<redacted-rpc-endpoint>");
        let after = &rest[start..];
        let end = after
            .char_indices()
            .find(|(_, character)| {
                character.is_whitespace() || matches!(character, ',' | ';' | ')' | ']' | '}' | '|')
            })
            .map(|(index, _)| index)
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    output.push_str(rest);
    output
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

    #[test]
    fn snapshot_errors_redact_rewritten_rpc_urls_and_query_keys() {
        let configured = "https://rpc.example?api_key=super-secret";
        let error = "error sending request for url (https://rpc.example/?api_key=super-secret)";
        let redacted = super::redact_snapshot_error(error, configured);
        assert!(redacted.contains("<redacted-rpc-endpoint>"));
        assert!(!redacted.contains("super-secret"));
        assert!(!redacted.contains("rpc.example"));
    }
}

#[cfg(test)]
mod shared_rpc_client_cache_eviction_tests {
    use super::{shared_rpc_client, RpcClientCacheKey, SharedRpcClientCache};
    use solana_client::rpc_client::RpcClient;
    use std::time::Duration;

    fn key(url: &str) -> RpcClientCacheKey {
        (url.to_owned(), 1_000_000_000u64)
    }

    fn client(url: &str) -> std::sync::Arc<RpcClient> {
        shared_rpc_client(url, Duration::from_secs(12))
    }

    #[test]
    fn cache_capacity_evicts_only_the_oldest_entry() {
        let mut cache = SharedRpcClientCache::default();
        let capacity = 2usize;
        let first = key("http://127.0.0.1:1");
        let second = key("http://127.0.0.1:2");
        let third = key("http://127.0.0.1:3");

        cache.insert(first.clone(), client("http://127.0.0.1:1"), capacity);
        cache.insert(second.clone(), client("http://127.0.0.1:2"), capacity);
        cache.insert(third.clone(), client("http://127.0.0.1:3"), capacity);

        assert!(cache.get(&first).is_none());
        assert!(cache.get(&second).is_some());
        assert!(cache.get(&third).is_some());
    }

    #[test]
    fn updating_an_existing_key_does_not_duplicate_fifo_nodes() {
        let mut cache = SharedRpcClientCache::default();
        let capacity = 2usize;
        let first = key("http://127.0.0.1:1");
        let second = key("http://127.0.0.1:2");
        let third = key("http://127.0.0.1:3");

        cache.insert(first.clone(), client("http://127.0.0.1:1"), capacity);
        cache.insert(second.clone(), client("http://127.0.0.1:2"), capacity);
        // Updating an existing key refreshes its entry without moving it
        // to the back of the FIFO order.
        cache.insert(first.clone(), client("http://127.0.0.1:1"), capacity);
        // The next insert evicts the oldest node (first), not the refreshed one.
        cache.insert(third.clone(), client("http://127.0.0.1:3"), capacity);

        assert!(cache.get(&first).is_none());
        assert!(cache.get(&second).is_some());
        assert!(cache.get(&third).is_some());
        assert_eq!(cache.insertion_order.len(), 2);
    }
}
