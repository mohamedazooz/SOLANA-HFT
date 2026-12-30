//! WebSocket shard connections, subscription bookkeeping, and speculative
//! background watch budgets.

use arb_errors::ArbResult;

use super::super::providers::WeightedRotation;
use super::super::*;
use super::config::ws_connection_capacity_available;

/// Map the validated config commitment to the transport commitment. The
/// scanner must not re-read `WS_COMMITMENT` from the environment here: the
/// single source of truth is `arb_config::Config` (env overrides reject
/// unknown values, and `validate` rejects processed for live modes).
pub(super) fn commitment_config_for(
    commitment: arb_config::WsCommitment,
) -> solana_sdk::commitment_config::CommitmentConfig {
    match commitment {
        arb_config::WsCommitment::Confirmed => {
            solana_sdk::commitment_config::CommitmentConfig::confirmed()
        }
        arb_config::WsCommitment::Processed => {
            solana_sdk::commitment_config::CommitmentConfig::processed()
        }
    }
}

pub(super) fn connect_ws_shard(
    ws_urls: &[String],
    weighted: bool,
    rotation: &mut WeightedRotation,
    commitment: solana_sdk::commitment_config::CommitmentConfig,
) -> ArbResult<SolanaWebSocketProvider> {
    let endpoints = if !weighted || ws_urls.len() <= 1 {
        ws_urls.to_vec()
    } else {
        let primary = rotation.next();
        let mut endpoints = Vec::with_capacity(ws_urls.len());
        endpoints.push(ws_urls[primary].clone());
        for (index, url) in ws_urls.iter().enumerate() {
            if index != primary {
                endpoints.push(url.clone());
            }
        }
        endpoints
    };
    SolanaWebSocketProvider::connect_with_capacity_and_commitment(endpoints, 16_384, commitment)
}

/// Provider per-connection subscription cap (JSON-RPC -32006). Providers
/// enforce this independently of our bucket rate: a 1,000-key shard where
/// the connection cap is lower can never subscribe on one connection, no
/// matter how long the ACK wait. The scanner responds by splitting the
/// shard across fresh connections (bounded, see entry.rs) rather than
/// assuming a specific cap value.
pub(super) fn is_too_many_subscriptions_error(message: &str) -> bool {
    message.contains("Too many subscriptions") || message.contains("-32006")
}

pub(crate) fn wait_for_ws_shard_confirmations<F>(
    expected_shards: usize,
    timeout: Duration,
    poll_interval: Duration,
    mut all_confirmed: F,
) -> bool
where
    F: FnMut() -> bool,
{
    if expected_shards == 0 || all_confirmed() {
        return true;
    }
    if timeout.is_zero() {
        return false;
    }
    let deadline = Instant::now() + timeout;
    let step = if poll_interval.is_zero() {
        Duration::from_millis(1)
    } else {
        poll_interval
    };
    loop {
        let now = Instant::now();
        if now >= deadline {
            return all_confirmed();
        }
        std::thread::sleep(step.min(deadline.saturating_duration_since(now)));
        if all_confirmed() {
            return true;
        }
    }
}

pub(crate) fn confirmed_ws_keys_for_shards(
    shard_keys: &[Vec<Pubkey>],
    shard_confirmed: &[bool],
) -> HashSet<Pubkey> {
    let mut confirmed = HashSet::new();
    for (keys, is_confirmed) in shard_keys.iter().zip(shard_confirmed.iter().copied()) {
        if is_confirmed {
            confirmed.extend(keys.iter().copied());
        }
    }
    confirmed
}

pub(super) fn confirmed_ws_subscription_keys(
    account_keys: &[Pubkey],
    shard_confirmation: &[(bool, usize)],
) -> HashSet<Pubkey> {
    let mut confirmed = HashSet::new();
    let mut offset = 0usize;
    for (is_confirmed, shard_size) in shard_confirmation {
        if *is_confirmed {
            confirmed.extend(account_keys.iter().skip(offset).take(*shard_size).copied());
        }
        offset = offset.saturating_add(*shard_size);
    }
    debug_assert_eq!(offset, account_keys.len());
    confirmed
}

pub(super) fn confirmed_pool_universe_watch_key_count(
    pool_universe_watch_keys: &HashSet<Pubkey>,
    healthy_subscribed_keys: &HashSet<Pubkey>,
) -> usize {
    pool_universe_watch_keys
        .intersection(healthy_subscribed_keys)
        .count()
}

pub(super) fn route_monitor_dependencies_accepted(
    required_keys: &HashSet<Pubkey>,
    accepted_keys: &HashSet<Pubkey>,
) -> bool {
    !required_keys.is_empty() && required_keys.iter().all(|key| accepted_keys.contains(key))
}

pub(super) fn try_queue_ws_account_key(
    key: Pubkey,
    ws_account_keys: &mut Vec<Pubkey>,
    subscribed_keys: &mut HashSet<Pubkey>,
    max_accounts: usize,
) -> bool {
    if subscribed_keys.contains(&key) {
        return true;
    }
    if max_accounts > 0 && ws_account_keys.len() >= max_accounts {
        return false;
    }
    subscribed_keys.insert(key);
    ws_account_keys.push(key);
    true
}

/// Effective speculative (non-route) pool/vault watch cap. Route-derived
/// subscriptions already queued in `ws_account_keys` are never evicted; the
/// speculative increment on top of them is bounded by
/// `SCAN_SPECULATIVE_POOL_WATCH_PCT` (default 0 = no speculative prefill)
/// and by the half-budget headroom cap above.
pub(crate) fn speculative_background_watch_limit(
    effective_ws_subscription_limit: usize,
    already_queued: usize,
) -> usize {
    let pct = spot_filter::configured_speculative_pool_watch_pct();
    if pct == 0 || effective_ws_subscription_limit == 0 {
        return already_queued.min(speculative_pool_watch_subscription_limit(
            effective_ws_subscription_limit,
        ));
    }
    let speculative_budget = effective_ws_subscription_limit.saturating_mul(pct) / 100;
    speculative_pool_watch_subscription_limit(effective_ws_subscription_limit)
        .min(already_queued.saturating_add(speculative_budget))
}

/// Cap speculative background pool/vault prefill to half of the effective
/// WebSocket subscription budget so dynamically discovered `TickArray` and
/// `BinArray` dependencies retain dedicated headroom after exact quoting.
pub(crate) fn speculative_pool_watch_subscription_limit(
    effective_ws_subscription_limit: usize,
) -> usize {
    if effective_ws_subscription_limit == 0 {
        0
    } else {
        (effective_ws_subscription_limit / 2).max(1)
    }
}

/// Best-effort live monitoring for an already-schedulable route dependency.
/// A WS failure must never abort the RPC-based exact-quote queue.
/// Dynamic keys are always appended to the final shard so the account-key
/// vector remains partitioned by the parallel shard-size vector.
#[allow(clippy::too_many_arguments)] // pre-existing subscription helper; context-object refactor tracked separately
pub(super) fn try_subscribe_ws_account_key(
    key: Pubkey,
    ws_urls: &[String],
    weighted: bool,
    rotation: &mut WeightedRotation,
    shard_size: usize,
    max_connections: usize,
    feeds: &mut Vec<SolanaWebSocketProvider>,
    feed_shard_sizes: &mut Vec<usize>,
    commitment: solana_sdk::commitment_config::CommitmentConfig,
) -> Option<usize> {
    if feeds.is_empty() {
        return None;
    }

    let safe_error = |error: String| {
        let mut safe = error;
        for endpoint in ws_urls {
            safe = safe.replace(endpoint, "<redacted-ws-endpoint>");
        }
        safe
    };

    let last_shard = feeds.len().checked_sub(1)?;
    if feed_shard_sizes
        .get(last_shard)
        .copied()
        .unwrap_or(shard_size)
        < shard_size
        && feeds[last_shard].is_healthy()
    {
        if let Err(error) = feeds[last_shard].subscribe(&[key]) {
            eprintln!(
                "WebSocket dependency subscription skipped (account={key}): {}",
                safe_error(error.to_string())
            );
            return None;
        }
        feed_shard_sizes[last_shard] += 1;
        return Some(last_shard);
    }

    if !ws_connection_capacity_available(feeds.len(), max_connections) {
        return None;
    }

    let mut feed = match connect_ws_shard(ws_urls, weighted, rotation, commitment) {
        Ok(feed) => feed,
        Err(error) => {
            eprintln!(
                "WebSocket dependency connection skipped (account={key}): {}",
                safe_error(error.to_string())
            );
            return None;
        }
    };
    if let Err(error) = feed.subscribe(&[key]) {
        eprintln!(
            "WebSocket dependency subscription skipped (account={key}): {}",
            safe_error(error.to_string())
        );
        return None;
    }
    let shard = feeds.len();
    feeds.push(feed);
    feed_shard_sizes.push(1);
    Some(shard)
}

/// Remove one account subscription after its final route reference disappears.
/// Empty secondary shards are dropped; shard zero is retained for the Clock
/// account and its independent slot heartbeat.
pub(super) fn try_unsubscribe_ws_account_key(
    key: Pubkey,
    feeds: &mut Vec<SolanaWebSocketProvider>,
    feed_shard_sizes: &mut Vec<usize>,
    ws_account_keys: &mut Vec<Pubkey>,
    subscribed_keys: &mut HashSet<Pubkey>,
    ws_shard_by_key: &mut HashMap<Pubkey, usize>,
) -> bool {
    if key == CLOCK_SYSVAR_ID {
        return false;
    }
    let Some(shard) = ws_shard_by_key.get(&key).copied() else {
        return false;
    };
    let Some(feed) = feeds.get_mut(shard) else {
        return false;
    };
    if feed.unsubscribe(&[key]).is_err() {
        return false;
    }

    ws_shard_by_key.remove(&key);
    subscribed_keys.remove(&key);
    ws_account_keys.retain(|queued| *queued != key);
    let Some(shard_size) = feed_shard_sizes.get_mut(shard) else {
        return false;
    };
    *shard_size = shard_size.saturating_sub(1);

    // Remove empty secondary sockets. Their zero-length shard range does not
    // occupy entries in ws_account_keys, so removing it preserves range order.
    if shard > 0 && *shard_size == 0 {
        feeds.remove(shard);
        feed_shard_sizes.remove(shard);
        shift_ws_shard_indices_after_removal(shard, ws_shard_by_key);
    }
    true
}

/// Drop a route's references to dependencies it no longer needs. A key stays
/// live while another route references it or while the pool-universe monitor
/// owns it. Only unshared, non-global dependencies are candidates for WS
/// unsubscribe and reuse of the bounded account budget.
pub(super) fn release_unused_route_dependencies(
    route_index: usize,
    previous_keys: &HashSet<Pubkey>,
    next_keys: &HashSet<Pubkey>,
    account_routes: &mut HashMap<Pubkey, Vec<usize>>,
    pool_universe_watch_keys: &HashSet<Pubkey>,
) -> Vec<Pubkey> {
    let mut releasable = Vec::new();
    for key in previous_keys.difference(next_keys).copied() {
        let Some(routes) = account_routes.get_mut(&key) else {
            continue;
        };
        routes.retain(|route| *route != route_index);
        if routes.is_empty() {
            account_routes.remove(&key);
            if key != CLOCK_SYSVAR_ID && !pool_universe_watch_keys.contains(&key) {
                releasable.push(key);
            }
        }
    }
    releasable.sort_unstable();
    releasable
}

/// Clear WS-observation evidence for ONE shard's keys only (F-01): after a
/// single-shard gap, healthy shards' observations remain valid evidence for
/// the HTTP-fallback quote path; only the dead shard's keys lose their
/// live-observed qualification.
pub(super) fn clear_shard_observations(
    shard: usize,
    ws_shard_by_key: &std::collections::HashMap<Pubkey, usize>,
    observed: &std::sync::RwLock<std::collections::HashSet<Pubkey>>,
    pool_slots: &mut std::collections::HashMap<Pubkey, u64>,
) {
    let shard_keys: std::collections::HashSet<Pubkey> = ws_shard_by_key
        .iter()
        .filter(|(_, owner)| **owner == shard)
        .map(|(key, _)| *key)
        .collect();
    if shard_keys.is_empty() {
        return;
    }
    observed
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|key| !shard_keys.contains(key));
    pool_slots.retain(|key, _| !shard_keys.contains(key));
}

pub(super) fn shift_ws_shard_indices_after_removal(
    removed_shard: usize,
    ws_shard_by_key: &mut HashMap<Pubkey, usize>,
) {
    for shard in ws_shard_by_key.values_mut() {
        if *shard > removed_shard {
            *shard -= 1;
        }
    }
}
