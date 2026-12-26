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
                flash_fee_sf: state.config.fees.flash_loan_fee_sf,
                available_liquidity: state.available_liquidity(),
                price_fresh: false,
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
    let (pools, dropped_dead, unknown_vaults) =
        filter_pools_without_vault_liquidity(pools, rpc_urls)?;
    eprintln!(
        "Devnet inventory timing: stage=vault_liquidity_filter pools_before={} pools_after={} elapsed_us={}",
        before,
        pools.len(),
        liquidity_filter_started_at.elapsed().as_micros()
    );
    eprintln!(
        "Devnet on-chain inventory: DLMM={}, CLMM={}, CPMM={}, Kamino reserves={} | liquidity filter: empty CLMM={}, confirmed-empty DLMM/CPMM dropped={} of {}, unknown vault states retained={}",
        pools.iter().filter(|p| p.dex == "Meteora-DLMM").count(),
        pools.iter().filter(|p| p.dex == "Raydium-CLMM").count(),
        pools.iter().filter(|p| p.dex == "Raydium-CPMM").count(),
        reserves.len(),
        empty_clmm,
        dropped_dead,
        before,
        unknown_vaults
    );
    if pools.is_empty() {
        return Err("Devnet on-chain discovery found no supported Meteora/Raydium pools".into());
    }
    if reserves.is_empty() {
        return Err("Devnet on-chain discovery found no Kamino reserve accounts".into());
    }
    Ok((pools, reserves))
}

/// Discover the complete supported Mainnet pool universe directly from the
/// deployed programs. No indexed API or saved inventory is used as a fallback:
/// every venue scan must succeed and every returned account is owner/layout
/// decoded before it can enter the inventory.
pub(super) fn discover_mainnet_inventory(
    rpc_urls: &[String],
    dlmm: &MeteoraDlmmAdapter,
    clmm: &RaydiumClmmAdapter,
    cpmm: &RaydiumCpmmAdapter,
    damm: &DammV2Adapter,
    flash: &KaminoKlendAdapter,
) -> Result<(Vec<Pool>, Vec<LoanReserve>), Box<dyn Error>> {
    if rpc_urls.is_empty() {
        return Err("Mainnet inventory discovery has no configured HTTP RPC providers".into());
    }
    let started = Instant::now();
    let dlmm_rows = fetch_program_accounts(
        rpc_urls,
        MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID,
        &LB_PAIR_DISC,
        8 + std::mem::size_of::<LbPair>(),
        "Mainnet Meteora DLMM LbPair",
    )?;
    eprintln!(
        "Mainnet inventory timing: stage=dlmm_program_accounts rows={} elapsed_us={}",
        dlmm_rows.len(),
        started.elapsed().as_micros()
    );

    let started = Instant::now();
    let clmm_rows = fetch_program_accounts(
        rpc_urls,
        CLMM_PROGRAM_ID,
        &CLMM_POOL_DISC,
        CLMM_POOL_STATE_LEN,
        "Mainnet Raydium CLMM PoolState",
    )?;
    eprintln!(
        "Mainnet inventory timing: stage=clmm_program_accounts rows={} elapsed_us={}",
        clmm_rows.len(),
        started.elapsed().as_micros()
    );

    let started = Instant::now();
    let cpmm_rows = fetch_program_accounts(
        rpc_urls,
        CPMM_PROGRAM_ID,
        &CPMM_POOL_DISC,
        CPMM_POOL_STATE_LEN,
        "Mainnet Raydium CPMM PoolState",
    )?;
    eprintln!(
        "Mainnet inventory timing: stage=cpmm_program_accounts rows={} elapsed_us={}",
        cpmm_rows.len(),
        started.elapsed().as_micros()
    );

    let started = Instant::now();
    let damm_rows = fetch_program_accounts(
        rpc_urls,
        arb_damm_v2::DAMM_V2_PROGRAM_ID,
        &DAMM_V2_POOL_DISC,
        DAMM_V2_POOL_ACCOUNT_LEN,
        "Mainnet Meteora DAMM v2 Pool",
    )?;
    eprintln!(
        "Mainnet inventory timing: stage=damm_v2_program_accounts rows={} elapsed_us={}",
        damm_rows.len(),
        started.elapsed().as_micros()
    );

    let started = Instant::now();
    let reserve_rows = fetch_program_accounts(
        rpc_urls,
        flash.program_id(),
        Reserve::SPL_DISCRIMINATOR_SLICE,
        8 + std::mem::size_of::<Reserve>(),
        "Mainnet Kamino kLend Reserve",
    )?;
    eprintln!(
        "Mainnet inventory timing: stage=kamino_program_accounts rows={} elapsed_us={}",
        reserve_rows.len(),
        started.elapsed().as_micros()
    );

    let provider = ProviderId::new("mainnet-program-account-discovery");
    let mut pools = Vec::with_capacity(
        dlmm_rows
            .len()
            .saturating_add(clmm_rows.len())
            .saturating_add(cpmm_rows.len())
            .saturating_add(damm_rows.len()),
    );
    let mut decode_rejections = HashMap::<&'static str, usize>::new();

    for (key, account) in dlmm_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        match dlmm.decode_lb_pair(&snapshot) {
            Ok(state) if state.token_x_mint != state.token_y_mint => {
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
            Ok(_) => {
                *decode_rejections
                    .entry("Meteora-DLMM: identical mints")
                    .or_default() += 1;
            }
            Err(_) => {
                *decode_rejections
                    .entry("Meteora-DLMM: decode/owner")
                    .or_default() += 1;
            }
        }
    }

    for (key, account) in clmm_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        match clmm.decode_pool(&snapshot) {
            Ok(state) if state.token_mint_0 != state.token_mint_1 && state.liquidity > 0 => {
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
            Ok(state) if state.liquidity == 0 => {
                *decode_rejections
                    .entry("Raydium-CLMM: zero liquidity")
                    .or_default() += 1;
            }
            Ok(_) => {
                *decode_rejections
                    .entry("Raydium-CLMM: identical mints")
                    .or_default() += 1;
            }
            Err(_) => {
                *decode_rejections
                    .entry("Raydium-CLMM: decode/owner")
                    .or_default() += 1;
            }
        }
    }

    for (key, account) in cpmm_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        match cpmm.decode_pool(&snapshot) {
            Ok(state) if state.token_0_mint != state.token_1_mint => {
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
            Ok(_) => {
                *decode_rejections
                    .entry("Raydium-CPMM: identical mints")
                    .or_default() += 1;
            }
            Err(_) => {
                *decode_rejections
                    .entry("Raydium-CPMM: decode/owner")
                    .or_default() += 1;
            }
        }
    }

    for (key, account) in damm_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        match damm.decode_pool_snapshot(&snapshot) {
            Ok(state) if state.token_a_mint != state.token_b_mint => {
                let rank = u128::from(state.token_a_amount)
                    .saturating_add(u128::from(state.token_b_amount))
                    .max(state.liquidity);
                pools.push(Pool {
                    key,
                    mint_x: state.token_a_mint,
                    mint_y: state.token_b_mint,
                    dex: "DAMM-V2",
                    vault_x: state.token_a_vault,
                    vault_y: state.token_b_vault,
                    rank,
                });
            }
            Ok(_) => {
                *decode_rejections
                    .entry("DAMM-V2: identical mints")
                    .or_default() += 1;
            }
            Err(_) => {
                *decode_rejections
                    .entry("DAMM-V2: decode/owner")
                    .or_default() += 1;
            }
        }
    }

    let mut reserves = Vec::with_capacity(reserve_rows.len());
    for (key, account) in reserve_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        match flash.decode_reserve(&snapshot) {
            Ok(state) => reserves.push(LoanReserve {
                key,
                mint: state.liquidity.mint_pubkey,
                ..LoanReserve::default()
            }),
            Err(_) => {
                *decode_rejections.entry("Kamino: decode/owner").or_default() += 1;
            }
        }
    }

    let before_filter = pools.len();
    let filter_started = Instant::now();
    let (pools, dropped_dead, unknown_vaults) =
        filter_pools_without_vault_liquidity(pools, rpc_urls)?;
    eprintln!(
        "Mainnet inventory timing: stage=vault_liquidity_filter pools_before={} pools_after={} elapsed_us={}",
        before_filter,
        pools.len(),
        filter_started.elapsed().as_micros()
    );

    eprintln!(
        "Mainnet on-chain inventory complete: DLMM={}, DAMM-V2={}, CLMM={}, CPMM={}, Kamino reserves={} | decode_rejections={:?} | confirmed-empty pools dropped={} unknown vault states retained={}",
        pools.iter().filter(|pool| pool.dex == "Meteora-DLMM").count(),
        pools.iter().filter(|pool| pool.dex == "DAMM-V2").count(),
        pools.iter().filter(|pool| pool.dex == "Raydium-CLMM").count(),
        pools.iter().filter(|pool| pool.dex == "Raydium-CPMM").count(),
        reserves.len(),
        decode_rejections,
        dropped_dead,
        unknown_vaults
    );

    if pools.is_empty() {
        return Err("Mainnet on-chain discovery found no supported Meteora/Raydium pools".into());
    }
    if reserves.is_empty() {
        return Err("Mainnet on-chain discovery found no Kamino reserve accounts".into());
    }
    eprintln!(
        "Mainnet inventory discovery total elapsed_ms={}",
        started.elapsed().as_millis()
    );
    Ok((pools, reserves))
}

fn parse_program_account_rpc_limits(
    timeout_ms: Option<&str>,
    attempts_per_provider: Option<&str>,
) -> Result<(Duration, u32), String> {
    const DEFAULT_TIMEOUT_MS: u64 = 20_000;
    const MIN_TIMEOUT_MS: u64 = 1_000;
    const MAX_TIMEOUT_MS: u64 = 60_000;
    const DEFAULT_ATTEMPTS: u32 = 2;
    const MAX_ATTEMPTS: u32 = 4;

    let timeout_ms = timeout_ms
        .filter(|value| !value.trim().is_empty())
        .map(|value| {
            value
                .trim()
                .parse::<u64>()
                .map_err(|_| "DISCOVERY_RPC_REQUEST_TIMEOUT_MS must be an integer".to_string())
        })
        .transpose()?
        .unwrap_or(DEFAULT_TIMEOUT_MS);
    if !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&timeout_ms) {
        return Err(format!(
            "DISCOVERY_RPC_REQUEST_TIMEOUT_MS must be in {MIN_TIMEOUT_MS}..={MAX_TIMEOUT_MS} ms"
        ));
    }

    let attempts = attempts_per_provider
        .filter(|value| !value.trim().is_empty())
        .map(|value| {
            value.trim().parse::<u32>().map_err(|_| {
                "DISCOVERY_RPC_MAX_ATTEMPTS_PER_PROVIDER must be an integer".to_string()
            })
        })
        .transpose()?
        .unwrap_or(DEFAULT_ATTEMPTS);
    if !(1..=MAX_ATTEMPTS).contains(&attempts) {
        return Err(format!(
            "DISCOVERY_RPC_MAX_ATTEMPTS_PER_PROVIDER must be in 1..={MAX_ATTEMPTS}"
        ));
    }

    Ok((Duration::from_millis(timeout_ms), attempts))
}

fn configured_program_account_rpc_limits() -> Result<(Duration, u32), Box<dyn Error>> {
    let timeout_ms = std::env::var("DISCOVERY_RPC_REQUEST_TIMEOUT_MS").ok();
    let attempts = std::env::var("DISCOVERY_RPC_MAX_ATTEMPTS_PER_PROVIDER").ok();
    parse_program_account_rpc_limits(timeout_ms.as_deref(), attempts.as_deref())
        .map_err(std::io::Error::other)
        .map_err(Into::into)
}

/// Detect hard provider quota exhaustion (distinct from transient burst 429s)
/// so discovery fails over immediately instead of burning retry budget.
fn is_quota_exhausted_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("max usage reached")
        || lower.contains("quota exceeded")
        || lower.contains("credits exhausted")
        || lower.contains("limit reached for your plan")
}

/// Detect errors caused by oversized/truncated unpaginated `getProgramAccounts`
/// responses where official `dataSlice` (pubkey-only) + batched
/// `getMultipleAccounts` is expected to succeed.
fn is_large_response_or_decode_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("error decoding response body")
        || lower.contains("response too large")
        || lower.contains("deprioritized")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("eof while parsing")
        || lower.contains("connection reset")
}

fn configured_discovery_max_hydrated_accounts() -> usize {
    std::env::var("DISCOVERY_MAX_HYDRATED_ACCOUNTS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0)
}

/// Official two-phase Solana discovery fallback:
/// 1. `getProgramAccounts` with `dataSlice: { offset: 0, length: 0 }` (pubkey-only).
/// 2. Batched `getMultipleAccounts` (100/batch) with provider rotation, pacing,
///    and exact `owner` / `data_size` / `discriminator` re-validation.
fn fetch_program_accounts_via_dataslice_and_gma(
    rpc_urls: &[String],
    skip_providers: &[bool],
    program_id: Pubkey,
    discriminator: &[u8],
    data_size: usize,
    request_timeout: Duration,
    label: &str,
) -> Result<Vec<(Pubkey, solana_sdk::account::Account)>, String> {
    const GMA_BATCH_SIZE: usize = 100;
    const GMA_MAX_ATTEMPTS_PER_PROVIDER: u32 = 2;

    let mut local_skip = skip_providers.to_vec();
    let pubkey_config = RpcProgramAccountsConfig {
        filters: Some(vec![
            RpcFilterType::Memcmp(Memcmp::new_base58_encoded(0, discriminator)),
            RpcFilterType::DataSize(data_size as u64),
        ]),
        account_config: RpcAccountInfoConfig {
            encoding: Some(UiAccountEncoding::Base64),
            data_slice: Some(UiDataSliceConfig {
                offset: 0,
                length: 0,
            }),
            commitment: Some(CommitmentConfig::confirmed()),
            min_context_slot: None,
        },
        with_context: Some(false),
        sort_results: None,
    };

    let mut pubkeys: Option<Vec<Pubkey>> = None;
    let mut phase1_errors = Vec::new();
    for (provider_index, url) in rpc_urls.iter().enumerate() {
        if local_skip.get(provider_index).copied().unwrap_or(false) {
            continue;
        }
        let rpc = RpcClient::new_with_timeout_and_commitment(
            url.clone(),
            request_timeout,
            CommitmentConfig::confirmed(),
        );
        match rpc.get_program_accounts_with_config(&program_id, pubkey_config.clone()) {
            Ok(rows) => {
                let keys = rows.into_iter().map(|(k, _)| k).collect::<Vec<_>>();
                eprintln!(
                    "{label}: dataSlice phase-1 via provider #{} returned {} matching pubkeys",
                    provider_index + 1,
                    keys.len()
                );
                pubkeys = Some(keys);
                break;
            }
            Err(error) => {
                let safe_error = error.to_string().replace(url, "<redacted-rpc-endpoint>");
                if is_quota_exhausted_error(&safe_error) {
                    if let Some(flag) = local_skip.get_mut(provider_index) {
                        *flag = true;
                    }
                }
                phase1_errors.push(format!("provider #{}: {safe_error}", provider_index + 1));
            }
        }
    }

    let mut keys = pubkeys
        .ok_or_else(|| format!("dataSlice phase-1 failed: {}", phase1_errors.join(" | ")))?;
    let total_discovered = keys.len();
    let max_hydrated = configured_discovery_max_hydrated_accounts();
    if max_hydrated > 0 && keys.len() > max_hydrated {
        eprintln!(
            "{label}: DISCOVERY_MAX_HYDRATED_ACCOUNTS={max_hydrated} bounds hydration ({max_hydrated}/{total_discovered} pubkeys)"
        );
        keys.truncate(max_hydrated);
    }

    let mut hydrated = Vec::with_capacity(keys.len());
    let mut missing = 0usize;
    let mut mismatched = 0usize;
    let mut provider_cursor = 0usize;
    let total_batches = keys.len().div_ceil(GMA_BATCH_SIZE);

    for (batch_idx, chunk) in keys.chunks(GMA_BATCH_SIZE).enumerate() {
        let mut batch_done = false;
        let mut batch_errors = Vec::new();
        for offset in 0..rpc_urls.len() {
            let provider_index = (provider_cursor + offset) % rpc_urls.len();
            if local_skip.get(provider_index).copied().unwrap_or(false) {
                continue;
            }
            let url = &rpc_urls[provider_index];
            let rpc = RpcClient::new_with_timeout_and_commitment(
                url.clone(),
                request_timeout,
                CommitmentConfig::confirmed(),
            );
            for attempt in 0..GMA_MAX_ATTEMPTS_PER_PROVIDER {
                match rpc
                    .get_multiple_accounts_with_commitment(chunk, CommitmentConfig::confirmed())
                {
                    Ok(response) => {
                        for (idx, key) in chunk.iter().enumerate() {
                            match response.value.get(idx).and_then(Option::as_ref) {
                                Some(account)
                                    if account.owner == program_id
                                        && account.data.len() == data_size
                                        && account.data.starts_with(discriminator) =>
                                {
                                    hydrated.push((*key, account.clone()));
                                }
                                Some(_) => mismatched += 1,
                                None => missing += 1,
                            }
                        }
                        provider_cursor = (provider_index + 1) % rpc_urls.len().max(1);
                        batch_done = true;
                        break;
                    }
                    Err(error) => {
                        let safe_error = error.to_string().replace(url, "<redacted-rpc-endpoint>");
                        batch_errors.push(format!(
                            "provider #{} attempt {}: {safe_error}",
                            provider_index + 1,
                            attempt + 1
                        ));
                        if is_quota_exhausted_error(&safe_error) {
                            if let Some(flag) = local_skip.get_mut(provider_index) {
                                *flag = true;
                            }
                            break;
                        }
                        if attempt + 1 < GMA_MAX_ATTEMPTS_PER_PROVIDER {
                            std::thread::sleep(Duration::from_millis(400 * u64::from(attempt + 1)));
                        }
                    }
                }
            }
            if batch_done {
                break;
            }
        }
        if !batch_done {
            return Err(format!(
                "dataSlice phase-2 getMultipleAccounts batch {}/{total_batches} failed: {}",
                batch_idx + 1,
                batch_errors.join(" | ")
            ));
        }
        if (batch_idx + 1) % 20 == 0 || batch_idx + 1 == total_batches {
            eprintln!(
                "{label}: hydrated batch {}/{total_batches} (valid={}, missing={missing}, mismatched={mismatched})",
                batch_idx + 1,
                hydrated.len()
            );
        }
        if batch_idx + 1 < total_batches {
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    eprintln!(
        "{label}: dataSlice+getMultipleAccounts complete: discovered={total_discovered}, requested={}, valid={}, missing={missing}, mismatched={mismatched}",
        keys.len(),
        hydrated.len()
    );
    Ok(hydrated)
}

const MAX_GPA_V2_PAGES: usize = 400;
const DEFAULT_GPA_V2_PAGE_LIMIT: usize = 250;
const GPA_V2_PAGE_PACING: Duration = Duration::from_millis(120);

fn configured_gpa_v2_page_limit() -> usize {
    std::env::var("HELIUS_GPA_V2_PAGE_LIMIT")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|n| n.clamp(1, 10_000))
        .unwrap_or(DEFAULT_GPA_V2_PAGE_LIMIT)
}

fn helius_gpa_v2_enabled() -> bool {
    matches!(
        std::env::var("HELIUS_GPA_V2_ENABLED")
            .ok()
            .as_deref()
            .map(str::trim)
            .map(|v| v.to_ascii_lowercase())
            .as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

pub(super) fn is_helius_rpc_url(url: &str) -> bool {
    url.to_ascii_lowercase().contains("helius-rpc.com")
}

pub(super) fn build_gpa_v2_request(
    program_id: &Pubkey,
    discriminator: &[u8],
    data_size: usize,
    limit: usize,
    pagination_key: Option<&str>,
) -> Value {
    let mut cfg = serde_json::json!({
        "encoding": "base64",
        "commitment": "confirmed",
        "limit": limit,
        "filters": [
            {
                "memcmp": {
                    "offset": 0,
                    "bytes": solana_sdk::bs58::encode(discriminator).into_string(),
                }
            },
            {
                "dataSize": data_size as u64,
            }
        ],
    });
    if let Some(key) = pagination_key.filter(|k| !k.is_empty()) {
        if let Some(obj) = cfg.as_object_mut() {
            obj.insert("paginationKey".to_string(), Value::String(key.to_string()));
        }
    }
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getProgramAccountsV2",
        "params": [program_id.to_string(), cfg],
    })
}

type AccountRow = (Pubkey, solana_sdk::account::Account);
type GpaV2Page = (Vec<AccountRow>, Option<String>);

pub(super) fn parse_gpa_v2_page(response: &Value) -> Result<GpaV2Page, String> {
    use base64::Engine as _;

    if let Some(err) = response.get("error") {
        return Err(format!("RPC error: {err}"));
    }
    let result = response
        .get("result")
        .ok_or_else(|| "getProgramAccountsV2 response missing result".to_string())?;
    let rows = result
        .get("accounts")
        .and_then(Value::as_array)
        .ok_or_else(|| "getProgramAccountsV2 response missing result.accounts array".to_string())?;
    let mut parsed = Vec::with_capacity(rows.len());
    for row in rows {
        let pubkey_str = row
            .get("pubkey")
            .and_then(Value::as_str)
            .ok_or_else(|| "getProgramAccountsV2 entry missing pubkey".to_string())?;
        let pubkey = Pubkey::from_str(pubkey_str)
            .map_err(|err| format!("invalid pubkey {pubkey_str}: {err}"))?;
        let acc = row
            .get("account")
            .ok_or_else(|| format!("entry {pubkey} missing account object"))?;
        let lamports = acc
            .get("lamports")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("entry {pubkey} missing lamports"))?;
        let owner_str = acc
            .get("owner")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("entry {pubkey} missing owner"))?;
        let owner = Pubkey::from_str(owner_str)
            .map_err(|err| format!("entry {pubkey} invalid owner {owner_str}: {err}"))?;
        let executable = acc
            .get("executable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let rent_epoch = acc.get("rentEpoch").and_then(Value::as_u64).unwrap_or(0);
        let data_arr = acc
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("entry {pubkey} missing data tuple"))?;
        let b64 = data_arr
            .first()
            .and_then(Value::as_str)
            .ok_or_else(|| format!("entry {pubkey} missing base64 data string"))?;
        let data = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|err| format!("entry {pubkey} invalid base64 payload: {err}"))?;
        parsed.push((
            pubkey,
            solana_sdk::account::Account {
                lamports,
                data,
                owner,
                executable,
                rent_epoch,
            },
        ));
    }
    let next_key = result
        .get("paginationKey")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok((parsed, next_key))
}

fn fetch_program_accounts_v2(
    url: &str,
    program_id: Pubkey,
    discriminator: &[u8],
    data_size: usize,
    request_timeout: Duration,
) -> Result<(Vec<(Pubkey, solana_sdk::account::Account)>, usize), String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(request_timeout))
        .build()
        .into();
    let mut accounts = Vec::new();
    let mut pagination_key: Option<String> = None;
    let mut pages = 0usize;
    loop {
        if pages >= MAX_GPA_V2_PAGES {
            return Err(format!(
                "getProgramAccountsV2 exceeded safety limit of {MAX_GPA_V2_PAGES} pages"
            ));
        }
        let body = build_gpa_v2_request(
            &program_id,
            discriminator,
            data_size,
            configured_gpa_v2_page_limit(),
            pagination_key.as_deref(),
        );
        let resp = agent
            .post(url)
            .send_json(&body)
            .map_err(|err| err.to_string().replace(url, "<redacted-rpc-endpoint>"))?;
        let json: Value = resp
            .into_body()
            .read_json()
            .map_err(|err| err.to_string().replace(url, "<redacted-rpc-endpoint>"))?;
        let (page, next_key) = parse_gpa_v2_page(&json)?;
        let page_len = page.len();
        accounts.extend(page);
        pages = pages.saturating_add(1);
        match next_key {
            None => break,
            Some(ref k) if pagination_key.as_deref() == Some(k.as_str()) => {
                return Err("getProgramAccountsV2 repeated the same paginationKey cursor".into());
            }
            Some(_) if page_len == 0 => break,
            Some(k) => {
                pagination_key = Some(k);
                if !GPA_V2_PAGE_PACING.is_zero() {
                    std::thread::sleep(GPA_V2_PAGE_PACING);
                }
            }
        }
    }
    Ok((accounts, pages))
}

pub(super) fn fetch_program_accounts(
    rpc_urls: &[String],
    program_id: Pubkey,
    discriminator: &[u8],
    data_size: usize,
    label: &str,
) -> Result<Vec<(Pubkey, solana_sdk::account::Account)>, Box<dyn Error>> {
    let (request_timeout, attempts_per_provider) = configured_program_account_rpc_limits()?;
    eprintln!(
        "{label}: querying {} RPC providers with timeout_ms={} attempts_per_provider={attempts_per_provider}",
        rpc_urls.len(),
        request_timeout.as_millis()
    );
    let mut failures = Vec::new();
    let mut skip_providers = vec![false; rpc_urls.len()];
    if helius_gpa_v2_enabled() {
        for (provider_index, url) in rpc_urls.iter().enumerate() {
            if !is_helius_rpc_url(url) {
                continue;
            }
            match fetch_program_accounts_v2(
                url,
                program_id,
                discriminator,
                data_size,
                request_timeout,
            ) {
                Ok((accounts, pages)) => {
                    eprintln!(
                        "{label}: provider #{} (getProgramAccountsV2) returned {} filtered accounts across {pages} page(s)",
                        provider_index + 1,
                        accounts.len()
                    );
                    return Ok(accounts);
                }
                Err(error) => {
                    let safe_error = error.replace(url, "<redacted-rpc-endpoint>");
                    let quota_exhausted = is_quota_exhausted_error(&safe_error);
                    failures.push(format!(
                        "provider #{} (gpaV2): {safe_error}",
                        provider_index + 1
                    ));
                    if quota_exhausted {
                        skip_providers[provider_index] = true;
                        eprintln!(
                            "{label}: provider #{} quota exhausted on getProgramAccountsV2; skipping retries on this provider",
                            provider_index + 1
                        );
                    }
                }
            }
        }
    }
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
    let mut saw_large_or_decode_error = false;
    for (provider_index, url) in rpc_urls.iter().enumerate() {
        if skip_providers[provider_index] {
            continue;
        }
        let rpc = RpcClient::new_with_timeout_and_commitment(
            url.clone(),
            request_timeout,
            CommitmentConfig::confirmed(),
        );
        for attempt in 0..attempts_per_provider {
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
                    let quota_exhausted = is_quota_exhausted_error(&safe_error);
                    if is_large_response_or_decode_error(&safe_error) {
                        saw_large_or_decode_error = true;
                    }
                    failures.push(format!(
                        "provider #{} attempt {}: {safe_error}",
                        provider_index + 1,
                        attempt + 1
                    ));
                    if quota_exhausted {
                        skip_providers[provider_index] = true;
                        eprintln!(
                            "{label}: provider #{} quota exhausted; skipping remaining retries on this provider",
                            provider_index + 1
                        );
                        break;
                    }
                    if attempt + 1 < attempts_per_provider {
                        std::thread::sleep(Duration::from_millis(750 * u64::from(attempt + 1)));
                    }
                }
            }
        }
    }
    if saw_large_or_decode_error && skip_providers.iter().any(|skipped| !skipped) {
        eprintln!(
            "{label}: falling back to official dataSlice(0,0) + batched getMultipleAccounts discovery"
        );
        match fetch_program_accounts_via_dataslice_and_gma(
            rpc_urls,
            &skip_providers,
            program_id,
            discriminator,
            data_size,
            request_timeout,
            label,
        ) {
            Ok(accounts) => return Ok(accounts),
            Err(fallback_err) => {
                failures.push(format!("dataSlice_fallback: {fallback_err}"));
            }
        }
    }
    Err(format!(
        "{label} failed across configured RPC providers: {}",
        failures.join(" | ")
    )
    .into())
}

fn decode_initialized_token_account_amount(owner: &Pubkey, data: &[u8]) -> Option<u64> {
    const TOKEN_2022_PROGRAM_ID: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";
    if *owner != spl_token::ID && owner.to_string() != TOKEN_2022_PROGRAM_ID {
        return None;
    }
    if data.len() < 165 || data[108] != 1 {
        return None;
    }
    data.get(64..72)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u64::from_le_bytes)
}

/// Fetch SPL/Token-2022 token account amounts (8 bytes at offset 64).
/// Uses bounded batches, exponential retry delay, and provider failover.
/// `None` means the account was missing, malformed, or not initialized;
/// it must never be rewritten as a genuine zero balance.
pub(super) fn fetch_token_account_amounts(
    rpc_urls: &[String],
    keys: &[Pubkey],
) -> Result<HashMap<Pubkey, Option<u64>>, Box<dyn Error>> {
    const DEFAULT_BATCH: usize = 100;
    const MAX_BATCH: usize = 100;
    const MAX_ATTEMPTS_PER_PROVIDER: usize = 2;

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
    let total_batches = keys.len().div_ceil(batch_size);
    for (batch_index, batch) in keys.chunks(batch_size).enumerate() {
        let batch_started_at = Instant::now();
        eprintln!(
            "On-chain vault balance batch {}/{} starting: {} accounts",
            batch_index + 1,
            total_batches,
            batch.len()
        );
        let mut provider_failures = Vec::new();
        let mut batch_succeeded = false;

        for url in rpc_urls {
            let rpc = RpcClient::new_with_timeout_and_commitment(
                url.clone(),
                Duration::from_secs(20),
                CommitmentConfig::confirmed(),
            );

            let mut last_error = None;
            for attempt in 0..MAX_ATTEMPTS_PER_PROVIDER {
                match rpc
                    .get_multiple_accounts_with_commitment(batch, CommitmentConfig::confirmed())
                {
                    Ok(response) => {
                        for (index, key) in batch.iter().enumerate() {
                            let amount =
                                response.value.get(index).and_then(Option::as_ref).and_then(
                                    |account| {
                                        decode_initialized_token_account_amount(
                                            &account.owner,
                                            &account.data,
                                        )
                                    },
                                );
                            amounts.insert(*key, amount);
                        }
                        batch_succeeded = true;
                        break;
                    }
                    Err(error) => {
                        let safe_error = error.to_string().replace(url, "<redacted-rpc-endpoint>");
                        let quota_exhausted = is_quota_exhausted_error(&safe_error);
                        last_error = Some(safe_error);
                        if quota_exhausted {
                            break;
                        }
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
        eprintln!(
            "On-chain vault balance batch {}/{} completed: elapsed_ms={}",
            batch_index + 1,
            total_batches,
            batch_started_at.elapsed().as_millis()
        );
    }

    Ok(amounts)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VaultLiquidity {
    Funded { rank: u128 },
    Empty,
    Dust,
    Unknown,
}

#[cfg(test)]
#[cfg(test)]
fn classify_vault_liquidity(x: Option<u64>, y: Option<u64>) -> VaultLiquidity {
    classify_vault_liquidity_with_min(x, y, 0)
}

fn classify_vault_liquidity_with_min(
    x: Option<u64>,
    y: Option<u64>,
    min_vault_raw: u64,
) -> VaultLiquidity {
    match (x, y) {
        (Some(x), Some(y)) if x > 0 && y > 0 => {
            if min_vault_raw > 0 && (x < min_vault_raw || y < min_vault_raw) {
                VaultLiquidity::Dust
            } else {
                VaultLiquidity::Funded {
                    rank: u128::from(x) + u128::from(y),
                }
            }
        }
        (Some(0), _) | (_, Some(0)) => VaultLiquidity::Empty,
        _ => VaultLiquidity::Unknown,
    }
}

fn configured_min_vault_raw() -> u64 {
    std::env::var("SCAN_MIN_VAULT_RAW")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn vault_prefilter_fits_budget(unique_vault_accounts: usize, max_accounts: usize) -> bool {
    max_accounts > 0 && unique_vault_accounts <= max_accounts
}

/// Drop only pools whose two reserve/vault states prove one side is empty.
/// Missing, malformed, or uninitialized token accounts remain Unknown and are
/// kept for exact adapter validation; they are never converted into zero.
/// Only pools sharing a normalized mint pair are batch-checked. Returns the
/// surviving pools, confirmed-empty count, and unknown-vault count.
pub(super) fn filter_pools_without_vault_liquidity(
    pools: Vec<Pool>,
    rpc_urls: &[String],
) -> Result<(Vec<Pool>, usize, usize), Box<dyn Error>> {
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

    // Raise default prefilter cap so broad on-chain inventories actually drop
    // confirmed-empty and dust pools in bounded 100-account batches instead of
    // deferring the entire filter at >500 pools.
    const DEFAULT_MAX_PREFILTER_KEYS: usize = 20_000;
    const MAX_PREFILTER_KEYS: usize = 50_000;
    let max_prefilter_keys = std::env::var("SCAN_TOKEN_ACCOUNT_PREFILTER_MAX_KEYS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_MAX_PREFILTER_KEYS)
        .min(MAX_PREFILTER_KEYS);
    let min_vault_raw = configured_min_vault_raw();
    let prefilter_pool_count = checked.iter().filter(|needs_check| **needs_check).count();
    vault_keys.sort_unstable();
    vault_keys.dedup();
    if !vault_prefilter_fits_budget(vault_keys.len(), max_prefilter_keys) {
        eprintln!(
            "On-chain vault liquidity prefilter deferred: pools_to_check={}, unique_vault_accounts={}, cap={}; all pools retained as unverified and exact adapters will validate vaults on demand",
            prefilter_pool_count,
            vault_keys.len(),
            max_prefilter_keys
        );
        return Ok((pools, 0, prefilter_pool_count));
    }

    let batch_size = std::env::var("SCAN_TOKEN_ACCOUNT_BATCH_SIZE")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(100)
        .clamp(1, 100);
    let batch_count = vault_keys.len().div_ceil(batch_size);
    eprintln!(
        "On-chain vault liquidity prefilter starting: pools_to_check={}, unique_vault_accounts={}, min_vault_raw={}, batch_size={}, batches={}, timeout_per_batch=20s",
        prefilter_pool_count,
        vault_keys.len(),
        min_vault_raw,
        batch_size,
        batch_count
    );

    let amounts = fetch_token_account_amounts(rpc_urls, &vault_keys)?;
    let mut kept = Vec::with_capacity(pools.len());
    let mut dropped_empty = 0usize;
    let mut dropped_dust = 0usize;
    let mut unknown_vaults = 0usize;
    for (mut pool, needs_check) in pools.into_iter().zip(checked) {
        if needs_check {
            let x = amounts.get(&pool.vault_x).copied().flatten();
            let y = amounts.get(&pool.vault_y).copied().flatten();
            match classify_vault_liquidity_with_min(x, y, min_vault_raw) {
                VaultLiquidity::Funded { rank } => {
                    pool.rank = rank;
                    kept.push(pool);
                }
                VaultLiquidity::Empty => dropped_empty += 1,
                VaultLiquidity::Dust => dropped_dust += 1,
                VaultLiquidity::Unknown => {
                    unknown_vaults += 1;
                    kept.push(pool);
                }
            }
        } else {
            kept.push(pool);
        }
    }
    eprintln!(
        "On-chain vault liquidity prefilter complete: kept={}, dropped_empty={}, dropped_dust={}, unknown_vaults={}",
        kept.len(),
        dropped_empty,
        dropped_dust,
        unknown_vaults
    );
    Ok((kept, dropped_empty + dropped_dust, unknown_vaults))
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

/// Keep the complete connected-graph input for route discovery. A pool
/// whose mint pair appears only once can still be an essential intermediate
/// edge in a 3..=6-hop cycle, so eligibility must not be based on duplicate
/// mint pairs or direct contact with a loan mint. The explicit per-DEX limit
/// is the only supported universe cut; zero retains every discovered pool.
pub(super) fn select_monitored_pools(
    pools: Vec<Pool>,
    _reserves: &HashMap<Pubkey, LoanReserve>,
    per_dex_limit: usize,
) -> (Vec<Pool>, usize) {
    select_route_universe(pools, per_dex_limit)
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

fn validate_devnet_inventory_cache_age(
    root: &Value,
    now_seconds: u64,
    max_age_seconds: u64,
) -> std::io::Result<u64> {
    let invalid =
        |message: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, message.to_owned());
    let coverage = root
        .get("coverage")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("Devnet inventory cache is missing its coverage manifest"))?;
    if coverage.get("complete").and_then(Value::as_bool) != Some(true)
        || coverage.get("source").and_then(Value::as_str)
            != Some("devnet-onchain-program-account-discovery")
    {
        return Err(invalid(
            "Devnet inventory cache must be a complete on-chain program-account discovery snapshot",
        ));
    }
    let generated_at = root
        .get("generated_at_unix_seconds")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid("Devnet inventory cache timestamp is missing or invalid"))?;
    if generated_at > now_seconds.saturating_add(60) {
        return Err(invalid("Devnet inventory cache timestamp is in the future"));
    }
    let age_seconds = now_seconds.saturating_sub(generated_at);
    if max_age_seconds == 0 || age_seconds > max_age_seconds {
        return Err(invalid(&format!(
            "Devnet inventory cache is stale: age_seconds={age_seconds}, max_age_seconds={max_age_seconds}"
        )));
    }
    Ok(age_seconds)
}

/// Validate an explicitly supplied Devnet on-chain inventory cache before it
/// is used to seed route discovery. Every exact quote still fetches current
/// pool/reserve dependencies from the live Devnet snapshot. A cache is never
/// reported as a fresh/full inventory discovery.
pub(super) fn validate_cached_devnet_inventory() -> Result<Option<(u64, u64)>, Box<dyn Error>> {
    let Some(path) = std::env::var("SCAN_INVENTORY_FILE")
        .ok()
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(None);
    };
    let raw = std::fs::read_to_string(path.trim())?;
    let root: Value = serde_json::from_str(&raw)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let max_age_seconds = std::env::var("SCAN_DEVNET_INVENTORY_MAX_AGE_SECS")
        .ok()
        .map(|value| value.parse::<u64>())
        .transpose()?
        .filter(|value| *value > 0)
        .unwrap_or(21_600)
        .min(86_400);
    let age_seconds = validate_devnet_inventory_cache_age(&root, now, max_age_seconds)?;
    let (pools, reserves) = crate::universe::parse_inventory(&raw)?;
    if pools.is_empty() || reserves.is_empty() {
        return Err("Devnet inventory cache has no supported pools or Kamino reserves".into());
    }
    Ok(Some((age_seconds, max_age_seconds)))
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
            flash_fee_sf: 0,
            available_liquidity: 0,
            price_fresh: false,
        })
        .collect();
    Ok((pools, reserves))
}

/// Load an explicitly selected Mainnet inventory without falling back to the
/// full on-chain program-account scan. The file limits candidate discovery;
/// every selected route is still rehydrated from fresh RPC state before quote.
pub(super) fn load_targeted_inventory() -> Result<(Vec<Pool>, Vec<LoanReserve>), Box<dyn Error>> {
    let path = std::env::var("SCAN_INVENTORY_FILE")
        .or_else(|_| std::env::var("DISCOVERY_INVENTORY_FILE"))
        .map_err(|_| {
            "targeted inventory mode requires SCAN_INVENTORY_FILE or DISCOVERY_INVENTORY_FILE"
        })?;
    let raw = std::fs::read_to_string(&path)?;
    let root: serde_json::Value = serde_json::from_str(&raw)?;
    let expected_pool_rows = root["pools"]
        .as_array()
        .ok_or("targeted inventory must contain a pools array")?
        .len();
    let expected_reserve_rows = root["reserves"]
        .as_array()
        .ok_or("targeted inventory must contain a reserves array")?
        .len();
    let (parsed_pools, parsed_reserves) = crate::universe::parse_inventory(&raw)?;
    if parsed_pools.len() != expected_pool_rows || parsed_reserves.len() != expected_reserve_rows {
        return Err(format!(
            "targeted inventory rejected: parsed pools/reserves {}/{} do not match input rows {}/{}; unsupported or malformed rows are not silently skipped",
            parsed_pools.len(),
            parsed_reserves.len(),
            expected_pool_rows,
            expected_reserve_rows
        )
        .into());
    }
    let mut seen_pool_keys = HashSet::with_capacity(parsed_pools.len());
    let mut pools = Vec::with_capacity(parsed_pools.len());
    for pool in parsed_pools {
        let dex = intern_inventory_dex(&pool.dex);
        if dex == "Unknown" {
            return Err(format!(
                "targeted inventory contains unsupported DEX label: {}",
                pool.dex
            )
            .into());
        }
        if !seen_pool_keys.insert(pool.key) {
            return Err(format!("targeted inventory contains duplicate pool {}", pool.key).into());
        }
        pools.push(Pool {
            key: pool.key,
            mint_x: pool.mint_x,
            mint_y: pool.mint_y,
            dex,
            vault_x: Pubkey::default(),
            vault_y: Pubkey::default(),
            rank: pool.rank,
        });
    }
    let mut seen_reserve_keys = HashSet::with_capacity(parsed_reserves.len());
    let mut reserves = Vec::with_capacity(parsed_reserves.len());
    for reserve in parsed_reserves {
        if !seen_reserve_keys.insert(reserve.key) {
            return Err(format!(
                "targeted inventory contains duplicate Kamino reserve {}",
                reserve.key
            )
            .into());
        }
        reserves.push(LoanReserve {
            key: reserve.key,
            mint: reserve.mint,
            ..LoanReserve::default()
        });
    }
    eprintln!(
        "Targeted Mainnet inventory loaded: pools={}, Kamino reserves={}, source=local-file; full program-account discovery skipped; live account state will be revalidated before quote",
        pools.len(),
        reserves.len()
    );
    Ok((pools, reserves))
}

fn intern_inventory_dex(dex: &str) -> &'static str {
    match dex {
        "Meteora-DLMM" => "Meteora-DLMM",
        "DAMM-V1" => "DAMM-V1",
        "DLMM-Pro" => "DLMM-Pro",
        "DAMM-V2" => "DAMM-V2",
        "Raydium-CLMM" => "Raydium-CLMM",
        "Raydium-CPMM" => "Raydium-CPMM",
        "Raydium-AMMv4" => "Raydium-AMMv4",
        "Raydium-Stable" => "Raydium-Stable",
        "Orca-Whirlpool" => "Orca-Whirlpool",
        "Pump" => "Pump",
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

/// Test helper for selecting a dirty-route budget without in-flight workers.
#[cfg(test)]
pub(super) fn take_dirty_budget(
    dirty_routes: &mut BTreeSet<usize>,
    budget: usize,
    next_route_cursor: &mut usize,
) -> Vec<usize> {
    take_dirty_budget_excluding(dirty_routes, &HashSet::new(), budget, next_route_cursor)
}

/// Prefer routes dirtied by a live account update, then fill the remaining
/// budget with the existing round-robin cursor. When both classes are waiting
/// and the budget is greater than one, one slot stays reserved for older dirty
/// routes so a burst of updates cannot starve the rest of the universe.
pub(super) fn take_dirty_budget_preferring_events(
    dirty_routes: &mut BTreeSet<usize>,
    event_priority_routes: &mut HashSet<usize>,
    in_flight_routes: &HashSet<usize>,
    budget: usize,
    next_route_cursor: &mut usize,
) -> Vec<usize> {
    if budget == 0 || dirty_routes.is_empty() {
        event_priority_routes.retain(|route| dirty_routes.contains(route));
        return Vec::new();
    }

    let stale_waiting = dirty_routes
        .iter()
        .any(|route| !in_flight_routes.contains(route) && !event_priority_routes.contains(route));
    let event_budget = if budget > 1 && stale_waiting {
        budget - 1
    } else {
        budget
    };

    let mut selected = dirty_routes
        .iter()
        .copied()
        .filter(|route| !in_flight_routes.contains(route) && event_priority_routes.contains(route))
        .take(event_budget)
        .collect::<Vec<_>>();
    for route in &selected {
        dirty_routes.remove(route);
        event_priority_routes.remove(route);
    }

    let remaining = budget.saturating_sub(selected.len());
    if remaining > 0 {
        let rest = take_dirty_budget_excluding(
            dirty_routes,
            in_flight_routes,
            remaining,
            next_route_cursor,
        );
        for route in &rest {
            event_priority_routes.remove(route);
        }
        selected.extend(rest);
    }
    event_priority_routes.retain(|route| dirty_routes.contains(route));
    selected
}

/// Select dirty routes that are not already queued or executing. An update to
/// an in-flight route keeps it dirty; its old result is discarded by revision.
pub(super) fn take_dirty_budget_excluding(
    dirty_routes: &mut BTreeSet<usize>,
    in_flight_routes: &HashSet<usize>,
    budget: usize,
    next_route_cursor: &mut usize,
) -> Vec<usize> {
    if budget == 0 || dirty_routes.is_empty() {
        return Vec::new();
    }

    let selected = dirty_routes
        .range(*next_route_cursor..)
        .chain(dirty_routes.range(..*next_route_cursor))
        .filter(|route| !in_flight_routes.contains(route))
        .take(budget)
        .copied()
        .collect::<Vec<_>>();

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
    dirty_routes: &mut BTreeSet<usize>,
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

#[cfg(test)]
mod program_account_rpc_limit_tests {
    use super::parse_program_account_rpc_limits;

    #[test]
    fn uses_bounded_discovery_rpc_defaults() {
        let (timeout, attempts) = parse_program_account_rpc_limits(None, None)
            .expect("default discovery RPC limits should be valid");
        assert_eq!(timeout.as_millis(), 20_000);
        assert_eq!(attempts, 2);
    }

    #[test]
    fn accepts_explicit_discovery_rpc_limits_within_bounds() {
        let (timeout, attempts) = parse_program_account_rpc_limits(Some("15000"), Some("3"))
            .expect("explicit discovery RPC limits should be valid");
        assert_eq!(timeout.as_millis(), 15_000);
        assert_eq!(attempts, 3);
    }

    #[test]
    fn rejects_invalid_discovery_rpc_timeout_and_retry_limits() {
        assert!(parse_program_account_rpc_limits(Some("999"), Some("2")).is_err());
        assert!(parse_program_account_rpc_limits(Some("60001"), Some("2")).is_err());
        assert!(parse_program_account_rpc_limits(Some("invalid"), Some("2")).is_err());
        assert!(parse_program_account_rpc_limits(Some("20000"), Some("0")).is_err());
        assert!(parse_program_account_rpc_limits(Some("20000"), Some("5")).is_err());
        assert!(parse_program_account_rpc_limits(Some("20000"), Some("bad")).is_err());
    }
}

#[cfg(test)]
mod vault_liquidity_tests {
    use super::{
        classify_vault_liquidity, classify_vault_liquidity_with_min,
        decode_initialized_token_account_amount, VaultLiquidity,
    };
    use solana_pubkey::Pubkey;

    fn token_account_data(amount: u64, state: u8) -> Vec<u8> {
        let mut data = vec![0u8; 165];
        data[64..72].copy_from_slice(&amount.to_le_bytes());
        data[108] = state;
        data
    }

    #[test]
    fn a_real_zero_balance_is_distinct_from_missing_or_invalid_state() {
        let data = token_account_data(0, 1);
        assert_eq!(
            decode_initialized_token_account_amount(&spl_token::ID, &data),
            Some(0)
        );
        assert_eq!(
            classify_vault_liquidity(Some(0), Some(10)),
            VaultLiquidity::Empty
        );
        assert_eq!(
            classify_vault_liquidity(Some(10), Some(20)),
            VaultLiquidity::Funded { rank: 30 }
        );
        assert_eq!(
            classify_vault_liquidity_with_min(Some(10), Some(20), 15),
            VaultLiquidity::Dust
        );
        assert_eq!(
            classify_vault_liquidity_with_min(Some(20), Some(20), 15),
            VaultLiquidity::Funded { rank: 40 }
        );
    }

    #[test]
    fn vault_prefilter_budget_is_bounded_and_never_partially_selects_pools() {
        assert!(super::vault_prefilter_fits_budget(1_000, 1_000));
        assert!(!super::vault_prefilter_fits_budget(1_001, 1_000));
        assert!(!super::vault_prefilter_fits_budget(1, 0));
    }

    #[test]
    fn missing_malformed_frozen_or_wrong_owner_accounts_are_unknown_not_zero() {
        let initialized = token_account_data(0, 1);
        let missing: Option<u64> = None;
        let truncated = decode_initialized_token_account_amount(&spl_token::ID, &initialized[..64]);
        let frozen =
            decode_initialized_token_account_amount(&spl_token::ID, &token_account_data(0, 2));
        let wrong_owner =
            decode_initialized_token_account_amount(&Pubkey::new_unique(), &initialized);
        assert_eq!(missing, None);
        assert_eq!(truncated, None);
        assert_eq!(frozen, None);
        assert_eq!(wrong_owner, None);
        assert_eq!(
            classify_vault_liquidity(None, Some(10)),
            VaultLiquidity::Unknown
        );
    }
}

#[cfg(test)]
mod devnet_inventory_cache_tests {
    use super::{
        is_large_response_or_decode_error, is_quota_exhausted_error,
        validate_devnet_inventory_cache_age,
    };
    use serde_json::json;

    fn valid_manifest(generated_at: u64) -> serde_json::Value {
        json!({
            "coverage": {
                "complete": true,
                "source": "devnet-onchain-program-account-discovery"
            },
            "generated_at_unix_seconds": generated_at
        })
    }

    #[test]
    fn accepts_only_a_fresh_complete_onchain_devnet_inventory() {
        let manifest = valid_manifest(9_940);
        assert_eq!(
            validate_devnet_inventory_cache_age(&manifest, 10_000, 120)
                .expect("fresh source-backed Devnet cache should be accepted"),
            60
        );
    }

    #[test]
    fn rejects_incomplete_or_untrusted_inventory_sources() {
        let mut incomplete = valid_manifest(9_940);
        incomplete["coverage"]["complete"] = json!(false);
        assert!(validate_devnet_inventory_cache_age(&incomplete, 10_000, 120).is_err());

        let mut wrong_source = valid_manifest(9_940);
        wrong_source["coverage"]["source"] = json!("mainnet-api-inventory");
        assert!(validate_devnet_inventory_cache_age(&wrong_source, 10_000, 120).is_err());
    }

    #[test]
    fn rejects_future_and_stale_inventory_timestamps() {
        let future = valid_manifest(10_100);
        assert!(validate_devnet_inventory_cache_age(&future, 10_000, 120).is_err());

        let stale = valid_manifest(9_000);
        assert!(validate_devnet_inventory_cache_age(&stale, 10_000, 120).is_err());
    }

    #[test]
    fn classifies_quota_exhaustion_and_large_gpa_errors() {
        assert!(is_quota_exhausted_error(
            "HTTP status client error (429 Too Many Requests): max usage reached"
        ));
        assert!(is_quota_exhausted_error("credits exhausted for plan"));
        assert!(!is_quota_exhausted_error(
            "429 rate limited, retry after 1s"
        ));
        assert!(is_large_response_or_decode_error(
            "error decoding response body"
        ));
        assert!(is_large_response_or_decode_error(
            "operation timed out after 20s"
        ));
        assert!(!is_large_response_or_decode_error("Invalid param: Invalid"));
    }
}
