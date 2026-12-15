use super::*;

pub(super) fn discover_devnet_inventory(
    rpc_urls: &[String],
    dlmm: &MeteoraDlmmAdapter,
    clmm: &RaydiumClmmAdapter,
    cpmm: &RaydiumCpmmAdapter,
    flash: &KaminoKlendAdapter,
) -> Result<(Vec<Pool>, Vec<LoanReserve>), Box<dyn Error>> {
    // Devnet Meteora's indexed Data API can contain stale mainnet rows. Use
    // filtered on-chain program scans and validate owner + discriminator.
    let stage_started_at = Instant::now();
    let dlmm_rows = fetch_program_accounts(
        rpc_urls,
        MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID,
        &LB_PAIR_DISC,
        8 + std::mem::size_of::<LbPair>(),
        "Meteora DLMM LbPair",
    )?;
    eprintln!(
        "Devnet inventory timing: stage=dlmm_program_accounts rows={} elapsed_us={}",
        dlmm_rows.len(),
        stage_started_at.elapsed().as_micros()
    );
    let stage_started_at = Instant::now();
    let clmm_rows = fetch_program_accounts(
        rpc_urls,
        RaydiumClmmAdapter::DEVNET_PROGRAM_ID,
        &CLMM_POOL_DISC,
        CLMM_POOL_STATE_LEN,
        "Raydium devnet CLMM PoolState",
    )?;
    eprintln!(
        "Devnet inventory timing: stage=clmm_program_accounts rows={} elapsed_us={}",
        clmm_rows.len(),
        stage_started_at.elapsed().as_micros()
    );
    let stage_started_at = Instant::now();
    let cpmm_rows = fetch_program_accounts(
        rpc_urls,
        RaydiumCpmmAdapter::DEVNET_PROGRAM_ID,
        &CPMM_POOL_DISC,
        CPMM_POOL_STATE_LEN,
        "Raydium devnet CPMM PoolState",
    )?;
    eprintln!(
        "Devnet inventory timing: stage=cpmm_program_accounts rows={} elapsed_us={}",
        cpmm_rows.len(),
        stage_started_at.elapsed().as_micros()
    );
    let stage_started_at = Instant::now();
    let reserve_rows = fetch_program_accounts(
        rpc_urls,
        KaminoKlendAdapter::devnet_program_id(),
        Reserve::SPL_DISCRIMINATOR_SLICE,
        8 + std::mem::size_of::<Reserve>(),
        "Kamino devnet Reserve",
    )?;
    eprintln!(
        "Devnet inventory timing: stage=kamino_program_accounts rows={} elapsed_us={}",
        reserve_rows.len(),
        stage_started_at.elapsed().as_micros()
    );

    let provider = ProviderId::new("devnet-program-account-discovery");
    let mut pools = Vec::new();
    let mut empty_clmm = 0usize;
    for (key, account) in dlmm_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        if let Ok(state) = dlmm.decode_lb_pair(&snapshot) {
            if state.token_x_mint != state.token_y_mint {
                pools.push(Pool {
                    key,
                    mint_x: state.token_x_mint,
                    mint_y: state.token_y_mint,
                    dex: "Meteora-DLMM",
                    vault_x: state.reserve_x,
                    vault_y: state.reserve_y,
                    rank: 0,
                });
            }
        }
    }
    for (key, account) in clmm_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        if let Ok(state) = clmm.decode_pool(&snapshot) {
            if state.token_mint_0 != state.token_mint_1 {
                if state.liquidity == 0 {
                    empty_clmm += 1;
                    continue;
                }
                pools.push(Pool {
                    key,
                    mint_x: state.token_mint_0,
                    mint_y: state.token_mint_1,
                    dex: "Raydium-CLMM",
                    vault_x: state.token_vault_0,
                    vault_y: state.token_vault_1,
                    rank: state.liquidity,
                });
            }
        }
    }
    for (key, account) in cpmm_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        if let Ok(state) = cpmm.decode_pool(&snapshot) {
            if state.token_0_mint != state.token_1_mint {
                pools.push(Pool {
                    key,
                    mint_x: state.token_0_mint,
                    mint_y: state.token_1_mint,
                    dex: "Raydium-CPMM",
                    vault_x: state.token_0_vault,
                    vault_y: state.token_1_vault,
                    rank: 0,
                });
            }
        }
    }

    let mut reserves = Vec::new();
    for (key, account) in reserve_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        if let Ok(state) = flash.decode_reserve(&snapshot) {
            reserves.push(LoanReserve {
                key,
                mint: state.liquidity.mint_pubkey,
            });
        }
    }
    // Empty vaults poison route candidates: every exact-quote evaluation
    // spent on a dead pool is budget lost for a live one. Only pools that
    // share a mint pair with another pool can form a route, so vault
    // balances are fetched just for those (CLMM pools were already filtered
    // by on-chain `liquidity`, which implies funded vaults).
    let before = pools.len();
    let liquidity_filter_started_at = Instant::now();
    let (pools, dropped_dead) = filter_pools_without_vault_liquidity(pools, rpc_urls)?;
    eprintln!(
        "Devnet inventory timing: stage=vault_liquidity_filter pools_before={} pools_after={} elapsed_us={}",
        before,
        pools.len(),
        liquidity_filter_started_at.elapsed().as_micros()
    );
    eprintln!(
        "Devnet on-chain inventory: DLMM={}, CLMM={}, CPMM={}, Kamino reserves={} | liquidity filter: empty CLMM={}, dead DLMM/CPMM dropped={} of {}",
        pools.iter().filter(|p| p.dex == "Meteora-DLMM").count(),
        pools.iter().filter(|p| p.dex == "Raydium-CLMM").count(),
        pools.iter().filter(|p| p.dex == "Raydium-CPMM").count(),
        reserves.len(),
        empty_clmm,
        dropped_dead,
        before
    );
    if pools.is_empty() {
        return Err("Devnet on-chain discovery found no supported Meteora/Raydium pools".into());
    }
    if reserves.is_empty() {
        return Err("Devnet on-chain discovery found no Kamino reserve accounts".into());
    }
    Ok((pools, reserves))
}

pub(super) fn fetch_program_accounts(
    rpc_urls: &[String],
    program_id: Pubkey,
    discriminator: &[u8],
    data_size: usize,
    label: &str,
) -> Result<Vec<(Pubkey, solana_sdk::account::Account)>, Box<dyn Error>> {
    let config = RpcProgramAccountsConfig {
        filters: Some(vec![
            RpcFilterType::Memcmp(Memcmp::new_base58_encoded(0, discriminator)),
            RpcFilterType::DataSize(data_size as u64),
        ]),
        account_config: RpcAccountInfoConfig {
            encoding: Some(UiAccountEncoding::Base64),
            data_slice: None,
            commitment: Some(CommitmentConfig::confirmed()),
            min_context_slot: None,
        },
        with_context: Some(false),
        sort_results: None,
    };
    let mut failures = Vec::new();
    for (provider_index, url) in rpc_urls.iter().enumerate() {
        let rpc = RpcClient::new_with_timeout_and_commitment(
            url.clone(),
            Duration::from_secs(30),
            CommitmentConfig::confirmed(),
        );
        for attempt in 0..4u32 {
            match rpc.get_program_accounts_with_config(&program_id, config.clone()) {
                Ok(accounts) => {
                    eprintln!(
                        "{label}: provider #{} returned {} filtered accounts",
                        provider_index + 1,
                        accounts.len()
                    );
                    return Ok(accounts);
                }
                Err(error) => {
                    let safe_error = error.to_string().replace(url, "<redacted-rpc-endpoint>");
                    failures.push(format!(
                        "provider #{} attempt {}: {safe_error}",
                        provider_index + 1,
                        attempt + 1
                    ));
                    if attempt < 3 {
                        std::thread::sleep(Duration::from_millis(750 * u64::from(attempt + 1)));
                    }
                }
            }
        }
    }
    Err(format!(
        "{label} failed across configured RPC providers: {}",
        failures.join(" | ")
    )
    .into())
}

/// Fetch SPL token account amounts (8 bytes at offset 64).
/// Uses bounded batches, exponential retry delay, and provider failover.
/// A missing or unparsable account is treated as a zero balance.
pub(super) fn fetch_token_account_amounts(
    rpc_urls: &[String],
    keys: &[Pubkey],
) -> Result<HashMap<Pubkey, u64>, Box<dyn Error>> {
    const DEFAULT_BATCH: usize = 50;
    const MAX_BATCH: usize = 100;
    const MAX_ATTEMPTS_PER_PROVIDER: usize = 3;

    if keys.is_empty() {
        return Ok(HashMap::new());
    }
    if rpc_urls.is_empty() {
        return Err("token account amount fetch has no configured RPC providers".into());
    }

    let batch_size = std::env::var("SCAN_TOKEN_ACCOUNT_BATCH_SIZE")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_BATCH)
        .clamp(1, MAX_BATCH);

    let mut amounts = HashMap::with_capacity(keys.len());
    for (batch_index, batch) in keys.chunks(batch_size).enumerate() {
        let mut provider_failures = Vec::new();
        let mut batch_succeeded = false;

        for url in rpc_urls {
            let rpc = RpcClient::new_with_timeout_and_commitment(
                url.clone(),
                Duration::from_secs(45),
                CommitmentConfig::confirmed(),
            );

            let mut last_error = None;
            for attempt in 0..MAX_ATTEMPTS_PER_PROVIDER {
                match rpc
                    .get_multiple_accounts_with_commitment(batch, CommitmentConfig::confirmed())
                {
                    Ok(response) => {
                        for (key, account) in batch.iter().zip(response.value.iter()) {
                            let amount = account
                                .as_ref()
                                .and_then(|acc| {
                                    let data = &acc.data;
                                    data.get(64..72)
                                        .and_then(|bytes| bytes.try_into().ok())
                                        .map(u64::from_le_bytes)
                                })
                                .unwrap_or(0);
                            amounts.insert(*key, amount);
                        }
                        batch_succeeded = true;
                        break;
                    }
                    Err(error) => {
                        last_error = Some(error.to_string());
                        if attempt + 1 < MAX_ATTEMPTS_PER_PROVIDER {
                            let delay_ms = 500u64.saturating_mul(1u64 << attempt);
                            std::thread::sleep(Duration::from_millis(delay_ms));
                        }
                    }
                }
            }

            if batch_succeeded {
                break;
            }
            if let Some(error) = last_error {
                // Do not include the full RPC URL: providers may embed API keys in it.
                let authority = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
                let host = authority
                    .split(['/', '?', '#'])
                    .next()
                    .filter(|host| !host.is_empty())
                    .unwrap_or("unparseable-provider-url");
                provider_failures.push(format!("{host}: {error}"));
            }
        }

        if !batch_succeeded {
            return Err(format!(
                "token account amount batch {} ({} keys) failed across configured RPC providers: {}",
                batch_index + 1,
                batch.len(),
                provider_failures.join(" | ")
            )
            .into());
        }
    }

    Ok(amounts)
}

/// Drop pools whose reserve/vault token accounts are empty. Only pools that
/// share a normalized mint pair with at least one other pool can form a
/// candidate route, so vault balances are fetched only for those. Pools with
/// unknown vaults (`Pubkey::default()`, inventory-file entries) are kept but
/// counted. Returns the surviving pools and the number dropped.
pub(super) fn filter_pools_without_vault_liquidity(
    pools: Vec<Pool>,
    rpc_urls: &[String],
) -> Result<(Vec<Pool>, usize), Box<dyn Error>> {
    let mut pair_counts: HashMap<(Pubkey, Pubkey), usize> = HashMap::new();
    for pool in &pools {
        let pair = if pool.mint_x < pool.mint_y {
            (pool.mint_x, pool.mint_y)
        } else {
            (pool.mint_y, pool.mint_x)
        };
        *pair_counts.entry(pair).or_default() += 1;
    }

    let mut vault_keys: Vec<Pubkey> = Vec::new();
    let mut checked = Vec::with_capacity(pools.len());
    for pool in &pools {
        let pair = if pool.mint_x < pool.mint_y {
            (pool.mint_x, pool.mint_y)
        } else {
            (pool.mint_y, pool.mint_x)
        };
        let routable = pair_counts.get(&pair).copied().unwrap_or(0) > 1;
        let known = pool.vault_x != Pubkey::default() && pool.vault_y != Pubkey::default();
        if routable && known {
            vault_keys.push(pool.vault_x);
            vault_keys.push(pool.vault_y);
            checked.push(true);
        } else {
            checked.push(false);
        }
    }

    let amounts = fetch_token_account_amounts(rpc_urls, &vault_keys)?;
    let mut kept = Vec::with_capacity(pools.len());
    let mut dropped = 0usize;
    for (mut pool, needs_check) in pools.into_iter().zip(checked) {
        if needs_check {
            let amount = |vault: Pubkey| amounts.get(&vault).copied().unwrap_or(0u64);
            let (x, y) = (amount(pool.vault_x), amount(pool.vault_y));
            if x > 0 && y > 0 {
                pool.rank = u128::from(x) + u128::from(y);
                kept.push(pool);
            } else {
                dropped += 1;
            }
        } else {
            kept.push(pool);
        }
    }
    Ok((kept, dropped))
}

/// Keep at most `limit` pools per DEX family, prioritized by measured
/// liquidity rank (unknown ranks sort last, tie-broken by pool key for a
/// deterministic walk). Returns the number of pools dropped.
pub(super) fn keep_most_liquid_per_dex(pools: Vec<Pool>, limit: usize) -> (Vec<Pool>, usize) {
    let mut ordered = pools;
    ordered.sort_by(|a, b| {
        a.dex
            .cmp(b.dex)
            .then(b.rank.cmp(&a.rank))
            .then(a.key.cmp(&b.key))
    });
    let mut kept = Vec::with_capacity(ordered.len());
    let mut per_dex: HashMap<&'static str, usize> = HashMap::new();
    let mut dropped = 0usize;
    for pool in ordered {
        let count = per_dex.entry(pool.dex).or_default();
        if *count < limit {
            *count += 1;
            kept.push(pool);
        } else {
            dropped += 1;
        }
    }
    kept.sort_by_key(|pool| (pool.dex, pool.key));
    (kept, dropped)
}

/// A value of zero means the complete discovered pool universe is retained.
/// Exact quote work remains separately bounded by the route-candidate budget.
pub(super) fn monitored_pools_per_dex() -> usize {
    std::env::var("DISCOVERY_MAX_POOLS_PER_DEX")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .or_else(|| {
            std::env::var("SCAN_MAX_POOLS_PER_DEX")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
        })
        .unwrap_or(0)
}

/// Retain every distinct supported pool, including singleton token pairs and
/// pools with no direct WSOL edge. Those pools may form intermediate hops in
/// a longer cycle. A nonzero limit is an explicit operator cap, never an
/// implicit discovery default.
pub(super) fn select_route_universe(pools: Vec<Pool>, per_dex_limit: usize) -> (Vec<Pool>, usize) {
    let mut seen = HashSet::new();
    let mut unique = pools
        .into_iter()
        .filter(|pool| pool.mint_x != pool.mint_y && seen.insert(pool.key))
        .collect::<Vec<_>>();
    // Graph DFS follows adjacency insertion order, so rank the full universe
    // by liquidity before building edges. When an explicit per-DEX cap exists,
    // apply it independently, then restore the same global rank ordering.
    unique.sort_by(|a, b| {
        b.rank
            .cmp(&a.rank)
            .then_with(|| a.dex.cmp(b.dex))
            .then_with(|| a.key.cmp(&b.key))
    });
    if per_dex_limit == 0 {
        return (unique, 0);
    }
    let before = unique.len();
    let (mut kept, _) = keep_most_liquid_per_dex(unique, per_dex_limit);
    kept.sort_by(|a, b| {
        b.rank
            .cmp(&a.rank)
            .then_with(|| a.dex.cmp(b.dex))
            .then_with(|| a.key.cmp(&b.key))
    });
    let dropped = before.saturating_sub(kept.len());
    (kept, dropped)
}

/// Filters the raw inventory down to pools whose normalized mint pair appears in
/// at least two pools and touches at least one active flash-loanable reserve,
/// then keeps the top `per_dex_limit` pools per DEX sorted by liquidity rank.
/// This prevents unroutable singletons from starving valid multi-pool token
/// pairs before the per-DEX cap is applied.
pub(super) fn select_monitored_pools(
    pools: Vec<Pool>,
    reserves: &HashMap<Pubkey, LoanReserve>,
    per_dex_limit: usize,
) -> (Vec<Pool>, usize) {
    let mut pair_counts: HashMap<(Pubkey, Pubkey), usize> = HashMap::new();
    for pool in &pools {
        let pair = if pool.mint_x < pool.mint_y {
            (pool.mint_x, pool.mint_y)
        } else {
            (pool.mint_y, pool.mint_x)
        };
        *pair_counts.entry(pair).or_default() += 1;
    }

    let mut routable = Vec::new();
    let mut unroutable = 0usize;
    for pool in &pools {
        let pair = if pool.mint_x < pool.mint_y {
            (pool.mint_x, pool.mint_y)
        } else {
            (pool.mint_y, pool.mint_x)
        };
        let has_reserve =
            reserves.contains_key(&pool.mint_x) || reserves.contains_key(&pool.mint_y);
        if pair_counts.get(&pair).copied().unwrap_or(0) > 1 && has_reserve {
            routable.push(pool.clone());
        } else {
            unroutable += 1;
        }
    }

    // If no pair currently touches an active flash reserve, retain the full
    // graph as a fallback: singleton pools may still be intermediate hops in
    // longer cycles. Do not report those retained pools as dropped.
    let (candidate_pools, eligibility_dropped) = if routable.is_empty() {
        (pools, 0)
    } else {
        (routable, unroutable)
    };

    // Zero is the documented "unlimited" setting. The generic cap helper
    // treats zero as a literal zero-cap, so bypass it explicitly here.
    if per_dex_limit == 0 {
        return (candidate_pools, eligibility_dropped);
    }

    let (kept, cap_dropped) = keep_most_liquid_per_dex(candidate_pools, per_dex_limit);
    (kept, eligibility_dropped.saturating_add(cap_dropped))
}

pub(super) fn discovery_snapshot(
    pubkey: Pubkey,
    account: solana_sdk::account::Account,
    provider: &ProviderId,
) -> AccountSnapshot {
    AccountSnapshot {
        pubkey,
        owner: account.owner,
        data: Arc::from(account.data.into_boxed_slice()),
        slot: Slot(0),
        write_version: WriteVersion(0),
        provider: provider.clone(),
        received_at_ns: now_unix_ns(),
    }
}

pub(super) fn load_inventory() -> Result<(Vec<Pool>, Vec<LoanReserve>), Box<dyn Error>> {
    let path = std::env::var("SCAN_INVENTORY_FILE")
        .or_else(|_| std::env::var("DISCOVERY_INVENTORY_FILE"))
        .map_err(|_| "set SCAN_INVENTORY_FILE or DISCOVERY_INVENTORY_FILE")?;
    let raw = std::fs::read_to_string(path)?;
    let (parsed_pools, parsed_reserves) = crate::universe::parse_inventory(&raw)?;
    let pools = parsed_pools
        .into_iter()
        .map(|pool| Pool {
            key: pool.key,
            mint_x: pool.mint_x,
            mint_y: pool.mint_y,
            dex: intern_inventory_dex(&pool.dex),
            vault_x: Pubkey::default(),
            vault_y: Pubkey::default(),
            rank: pool.rank,
        })
        .collect();
    let reserves = parsed_reserves
        .into_iter()
        .map(|reserve| LoanReserve {
            key: reserve.key,
            mint: reserve.mint,
        })
        .collect();
    Ok((pools, reserves))
}

fn intern_inventory_dex(dex: &str) -> &'static str {
    match dex {
        "Meteora-DLMM" => "Meteora-DLMM",
        "DAMM-V2" => "DAMM-V2",
        "Raydium-CLMM" => "Raydium-CLMM",
        "Raydium-CPMM" => "Raydium-CPMM",
        _ => "Unknown",
    }
}

/// Quote-dependency accounts for one route. The clock sysvar is deliberately
/// excluded: it changes every slot (~400ms) and would re-dirty every route
/// each slot, so it is subscribed once for head-slot freshness instead.
pub(super) fn route_monitor_keys(candidate: &Candidate, evaluation: &Value) -> HashSet<Pubkey> {
    let mut monitored = HashSet::from([candidate.flash_reserve, candidate.loan_mint]);
    for hop in &candidate.route_hops {
        monitored.insert(hop.pool);
        monitored.insert(hop.direction.input_mint);
        monitored.insert(hop.direction.output_mint);
    }
    if let Some(wsol_reserve) = candidate.wsol_reserve {
        monitored.insert(wsol_reserve);
    }
    if let Some(keys) = evaluation
        .get("monitored_account_keys")
        .and_then(Value::as_array)
    {
        for raw in keys.iter().filter_map(Value::as_str) {
            if let Ok(key) = Pubkey::from_str(raw) {
                if key != CLOCK_SYSVAR_ID {
                    monitored.insert(key);
                }
            }
        }
    }
    monitored
}

/// Drain the dirty set for one loop iteration, capped at `budget` routes.
/// Routes beyond the budget are returned to the set so they are re-evaluated
/// in a later iteration instead of starving the WebSocket event drain.
pub(super) fn take_dirty_budget(
    dirty_routes: &mut HashSet<usize>,
    budget: usize,
    next_route_cursor: &mut usize,
) -> Vec<usize> {
    if budget == 0 || dirty_routes.is_empty() {
        return Vec::new();
    }

    let mut drained: Vec<usize> = dirty_routes.drain().collect();
    drained.sort_unstable();

    // Rotate at the next route index so a small per-tick budget cannot keep
    // selecting the same low indexes while higher indexes remain dirty.
    let split = drained.partition_point(|route| *route < *next_route_cursor);
    drained.rotate_left(split);

    let selected_len = budget.min(drained.len());
    let selected = drained[..selected_len].to_vec();
    for route in &drained[selected_len..] {
        dirty_routes.insert(*route);
    }

    if let Some(last_selected) = selected.last() {
        *next_route_cursor = last_selected.saturating_add(1);
    }
    selected
}

/// When WebSocket is unavailable, only fresh exact quotes are safe to process.
/// Already-quoted routes remain dirty until live account monitoring recovers;
/// this prevents outage handling from masquerading as fresh route updates.
pub(super) fn take_pending_exact_quote_budget(
    dirty_routes: &mut HashSet<usize>,
    evaluations: &[Value],
    budget: usize,
    next_route_cursor: &mut usize,
) -> Vec<usize> {
    if budget == 0 || dirty_routes.is_empty() {
        return Vec::new();
    }
    let mut eligible = dirty_routes
        .iter()
        .copied()
        .filter(|route| {
            evaluations
                .get(*route)
                .and_then(|evaluation| evaluation.get("status"))
                .and_then(Value::as_str)
                == Some("awaiting_exact_quote")
        })
        .collect::<Vec<_>>();
    eligible.sort_unstable();
    if eligible.is_empty() {
        return Vec::new();
    }
    let split = eligible.partition_point(|route| *route < *next_route_cursor);
    eligible.rotate_left(split);
    let selected = eligible.into_iter().take(budget).collect::<Vec<_>>();
    for route in &selected {
        dirty_routes.remove(route);
    }
    if let Some(last_selected) = selected.last() {
        *next_route_cursor = last_selected.saturating_add(1);
    }
    selected
}
pub(super) fn mark_routes_dirty<I>(
    routes: I,
    dirty_routes: &mut HashSet<usize>,
    dirty_since: &mut HashMap<usize, Instant>,
    now: Instant,
) -> (usize, usize)
where
    I: IntoIterator<Item = usize>,
{
    let mut newly_dirty = 0;
    let mut coalesced = 0;
    for route in routes {
        if dirty_routes.insert(route) {
            dirty_since.insert(route, now);
            newly_dirty += 1;
        } else {
            coalesced += 1;
        }
    }
    (newly_dirty, coalesced)
}

/// Read optional pagination coverage emitted by scan_multi.ps1. Legacy inventory
/// files remain valid, but their API-page completeness is reported as unknown.
pub(super) fn inventory_coverage() -> Value {
    let Some(path) = std::env::var("SCAN_INVENTORY_FILE")
        .ok()
        .filter(|v| !v.trim().is_empty())
    else {
        return Value::Null;
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Value::Null;
    };
    serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|inventory| inventory.get("coverage").cloned())
        .unwrap_or(Value::Null)
}
