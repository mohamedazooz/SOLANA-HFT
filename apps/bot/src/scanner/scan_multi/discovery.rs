use super::*;

type DiscoveryResult = Result<(Vec<Pool>, Vec<LoanReserve>, DiscoveryFunnel), Box<dyn Error>>;
type ProgramAccountRows = Vec<(Pubkey, solana_sdk::account::Account)>;
type ProgramAccountFetch = Result<(ProgramAccountRows, FetchStats), Box<dyn Error>>;

pub(super) fn discover_devnet_inventory(
    rpc_urls: &[String],
    dlmm: &MeteoraDlmmAdapter,
    clmm: &RaydiumClmmAdapter,
    cpmm: &RaydiumCpmmAdapter,
    flash: &KaminoKlendAdapter,
) -> DiscoveryResult {
    // Devnet Meteora's indexed Data API can contain stale mainnet rows. Use
    // filtered on-chain program scans and validate owner + discriminator.
    let stage_started_at = Instant::now();
    let (dlmm_rows, dlmm_fetch_stats) = fetch_program_accounts_with_stats(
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
    let (clmm_rows, clmm_fetch_stats) = fetch_program_accounts_with_stats(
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
    let (cpmm_rows, cpmm_fetch_stats) = fetch_program_accounts_with_stats(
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
    let (reserve_rows, reserve_fetch_stats) = fetch_program_accounts_with_stats(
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

    let mut funnel = DiscoveryFunnel::default();
    funnel.record_fetch("Meteora-DLMM", dlmm_fetch_stats, dlmm_rows.len());
    funnel.record_fetch("Raydium-CLMM", clmm_fetch_stats, clmm_rows.len());
    funnel.record_fetch("Raydium-CPMM", cpmm_fetch_stats, cpmm_rows.len());
    funnel.record_fetch("Kamino", reserve_fetch_stats, reserve_rows.len());

    let provider = ProviderId::new("devnet-program-account-discovery");
    let mut pools = Vec::new();
    let mut decode_rejections = HashMap::<&'static str, usize>::new();
    let mut empty_clmm = 0usize;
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
            Ok(state) if state.token_mint_0 == state.token_mint_1 => {
                *decode_rejections
                    .entry("Raydium-CLMM: identical mints")
                    .or_default() += 1;
            }
            Ok(state) if state.liquidity == 0 => {
                empty_clmm += 1;
                *decode_rejections
                    .entry("Raydium-CLMM: zero liquidity")
                    .or_default() += 1;
            }
            Ok(state) => {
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

    let mut reserves = Vec::new();
    for (key, account) in reserve_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        match flash.decode_reserve(&snapshot) {
            Ok(state) => {
                reserves.push(LoanReserve {
                    key,
                    mint: state.liquidity.mint_pubkey,
                    flash_fee_sf: state.config.fees.flash_loan_fee_sf,
                    available_liquidity: state.available_liquidity(),
                    price_fresh: false,
                });
            }
            Err(_) => {
                *decode_rejections.entry("Kamino: decode/owner").or_default() += 1;
            }
        }
    }
    for pool in &pools {
        funnel.venue_mut(pool.dex).decode_ok =
            funnel.venue_mut(pool.dex).decode_ok.saturating_add(1);
    }
    for (key, count) in &decode_rejections {
        if let Some((dex, reason)) = key.split_once(": ") {
            *funnel
                .venue_mut(dex)
                .decode_rejected
                .entry(reason)
                .or_default() += *count;
        }
    }
    // Empty vaults poison route candidates: every exact-quote evaluation
    // spent on a dead pool is budget lost for a live one. Only pools that
    // share a mint pair with another pool can form a route, so vault
    // balances are fetched just for those (CLMM pools were already filtered
    // by on-chain `liquidity`, which implies funded vaults).
    let before = pools.len();
    let liquidity_filter_started_at = Instant::now();
    let VaultFilterOutcome {
        pools,
        dropped_empty_by_dex,
        dropped_dust_by_dex,
        unknown_by_dex,
        unchecked_kept_by_dex,
        dropped_keys: vault_dropped_keys,
        unknown_keys: vault_unknown_keys,
    } = filter_pools_without_vault_liquidity(pools, rpc_urls)?;
    let dropped_dead = vault_dropped_keys.len();
    let unknown_vaults = vault_unknown_keys.len();
    for (dex, count) in &dropped_empty_by_dex {
        funnel.venue_mut(dex).vault_empty = *count;
    }
    for (dex, count) in &dropped_dust_by_dex {
        funnel.venue_mut(dex).vault_dust = *count;
    }
    for (dex, count) in &unknown_by_dex {
        funnel.venue_mut(dex).vault_unknown_kept = *count;
    }
    for (dex, count) in &unchecked_kept_by_dex {
        funnel.venue_mut(dex).vault_unchecked_kept = *count;
    }
    funnel
        .dormant_pools
        .extend(vault_dropped_keys.iter().copied());
    funnel
        .unknown_vault_pools
        .extend(vault_unknown_keys.iter().copied());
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
    let (pools, hygiene_summary) = apply_mint_hygiene(pools, &mut reserves, rpc_urls)?;
    for (dex, count) in &hygiene_summary.dropped_allowlist_by_dex {
        funnel.venue_mut(dex).hygiene_allowlist_dropped = *count;
    }
    for (dex, count) in &hygiene_summary.dropped_mint_rejected_by_dex {
        funnel.venue_mut(dex).hygiene_mint_rejected = *count;
    }
    for (dex, count) in &hygiene_summary.dropped_classic_token2022_by_dex {
        funnel.venue_mut(dex).hygiene_classic_token2022 = *count;
    }
    funnel
        .dormant_pools
        .extend(hygiene_summary.dropped_pool_keys.iter().copied());
    for pool in &pools {
        funnel.venue_mut(pool.dex).final_pools =
            funnel.venue_mut(pool.dex).final_pools.saturating_add(1);
    }
    if pools.is_empty() {
        return Err("Devnet on-chain discovery found no supported Meteora/Raydium pools".into());
    }
    if reserves.is_empty() {
        return Err("Devnet on-chain discovery found no Kamino reserve accounts".into());
    }
    Ok((pools, reserves, funnel))
}

/// Discover the complete supported Mainnet pool universe directly from the
/// deployed programs. No indexed API or saved inventory is used as a fallback:
/// every venue scan must succeed and every returned account is owner/layout
/// decoded before it can enter the inventory.
/// Per-DEX discovery funnel (L0 structural -> L1 tradability -> L2 economic
/// eligibility stages). Every stage transition is counted; rejections carry
/// exact reasons. Invariants per venue:
/// `raw_rows == duplicates_skipped + local_filter_dropped +
/// hydration_missing + truncated + program_validated` (fetch layer), and
/// `program_validated == decode_ok + sum(decode_rejected.values())` +
/// vault/hygiene/selection drops are counted against `decode_ok` downstream
/// (see `DiscoveryFunnel::to_json` stage comments). Conservative L2: ranking
/// and demotion only — no pool is discarded on TVL/estimates alone here.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct VenueFunnel {
    pub(super) raw_rows: usize,
    pub(super) duplicates_skipped: usize,
    pub(super) local_filter_dropped: usize,
    pub(super) hydration_missing: usize,
    pub(super) truncated: usize,
    pub(super) program_validated: usize,
    pub(super) decode_ok: usize,
    pub(super) decode_rejected: std::collections::HashMap<&'static str, usize>,
    pub(super) vault_empty: usize,
    pub(super) vault_dust: usize,
    pub(super) vault_unknown_kept: usize,
    pub(super) vault_unchecked_kept: usize,
    pub(super) hygiene_allowlist_dropped: usize,
    pub(super) hygiene_mint_rejected: usize,
    pub(super) hygiene_classic_token2022: usize,
    pub(super) selection_dedupe_dropped: usize,
    pub(super) selection_cap_dropped: usize,
    pub(super) final_pools: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct DiscoveryFunnel {
    pub(super) venues: std::collections::BTreeMap<&'static str, VenueFunnel>,
    pub(super) failures: Vec<String>,
    /// Valid-but-dropped pool keys with (dex, reason) for dormant retention:
    /// vault-empty/dust and hygiene drops from this discovery cycle.
    pub(super) dormant_pools: Vec<(Pubkey, &'static str, &'static str)>,
    /// Pools kept with unknown vault state (awaiting exact validation).
    pub(super) unknown_vault_pools: Vec<Pubkey>,
    /// Entry-side sort/dedupe loss (global, not per-DEX attributable).
    pub(super) entry_dedupe_dropped: usize,
    /// Entry-side route-universe selection losses (global totals).
    pub(super) entry_selection_dedupe_dropped: usize,
    pub(super) entry_selection_cap_dropped: usize,
}

impl DiscoveryFunnel {
    pub(super) fn venue_mut(&mut self, dex: &'static str) -> &mut VenueFunnel {
        self.venues.entry(dex).or_default()
    }

    pub(super) fn record_fetch(&mut self, dex: &'static str, stats: FetchStats, validated: usize) {
        let venue = self.venue_mut(dex);
        venue.raw_rows = stats.raw_rows;
        venue.duplicates_skipped = stats.duplicates_skipped;
        venue.local_filter_dropped = stats.local_filter_dropped;
        venue.hydration_missing = stats.hydration_missing;
        venue.truncated = stats.truncated;
        venue.program_validated = validated;
    }

    pub(super) fn to_json(&self) -> Value {
        let mut venues = serde_json::Map::new();
        for (dex, venue) in &self.venues {
            venues.insert(
                (*dex).to_string(),
                serde_json::json!({
                    "raw_rows": venue.raw_rows,
                    "duplicates_skipped": venue.duplicates_skipped,
                    "local_filter_dropped": venue.local_filter_dropped,
                    "hydration_missing": venue.hydration_missing,
                    "truncated": venue.truncated,
                    "program_validated": venue.program_validated,
                    "decode_ok": venue.decode_ok,
                    "decode_rejected": venue.decode_rejected,
                    "vault_empty": venue.vault_empty,
                    "vault_dust": venue.vault_dust,
                    "vault_unknown_kept": venue.vault_unknown_kept,
                    "vault_unchecked_kept": venue.vault_unchecked_kept,
                    "hygiene_allowlist_dropped": venue.hygiene_allowlist_dropped,
                    "hygiene_mint_rejected": venue.hygiene_mint_rejected,
                    "hygiene_classic_token2022": venue.hygiene_classic_token2022,
                    "selection_dedupe_dropped": venue.selection_dedupe_dropped,
                    "selection_cap_dropped": venue.selection_cap_dropped,
                    "final_pools": venue.final_pools,
                }),
            );
        }
        serde_json::json!({
            "venues": Value::Object(venues),
            "failures": self.failures,
            "dormant_pool_count": self.dormant_pools.len(),
            "unknown_vault_pool_count": self.unknown_vault_pools.len(),
            "entry_dedupe_dropped": self.entry_dedupe_dropped,
            "entry_selection_dedupe_dropped": self.entry_selection_dedupe_dropped,
            "entry_selection_cap_dropped": self.entry_selection_cap_dropped,
        })
    }
}

/// Per-venue discovery isolation: one venue's program-account scan failing
/// (provider outage, GPA quota, decode-time transport error) must not abort
/// discovery for every other venue. Failures are recorded by name and the
/// venue contributes zero rows; the caller fails only if *every* venue
/// failed. Kamino reserve discovery stays fatal (no routes without it).
fn fetch_isolated_with_stats(
    stage: &'static str,
    result: ProgramAccountFetch,
    failures: &mut Vec<String>,
) -> (ProgramAccountRows, FetchStats) {
    match result {
        Ok(pair) => pair,
        Err(error) => {
            eprintln!("Mainnet inventory stage {stage} failed; continuing without it: {error}");
            failures.push(format!("{stage}: {error}"));
            (Vec::new(), FetchStats::default())
        }
    }
}

pub(super) fn discover_mainnet_inventory(
    rpc_urls: &[String],
    dlmm: &MeteoraDlmmAdapter,
    clmm: &RaydiumClmmAdapter,
    cpmm: &RaydiumCpmmAdapter,
    damm: &DammV2Adapter,
    flash: &KaminoKlendAdapter,
) -> DiscoveryResult {
    if rpc_urls.is_empty() {
        return Err("Mainnet inventory discovery has no configured HTTP RPC providers".into());
    }
    let mut discovery_failures: Vec<String> = Vec::new();
    let started = Instant::now();
    let (dlmm_rows, dlmm_fetch_stats) = fetch_isolated_with_stats(
        "dlmm_program_accounts",
        fetch_program_accounts_with_stats(
            rpc_urls,
            MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID,
            &LB_PAIR_DISC,
            8 + std::mem::size_of::<LbPair>(),
            "Mainnet Meteora DLMM LbPair",
        ),
        &mut discovery_failures,
    );
    eprintln!(
        "Mainnet inventory timing: stage=dlmm_program_accounts rows={} elapsed_us={}",
        dlmm_rows.len(),
        started.elapsed().as_micros()
    );

    let started = Instant::now();
    let (clmm_rows, clmm_fetch_stats) = fetch_isolated_with_stats(
        "clmm_program_accounts",
        fetch_program_accounts_with_stats(
            rpc_urls,
            CLMM_PROGRAM_ID,
            &CLMM_POOL_DISC,
            CLMM_POOL_STATE_LEN,
            "Mainnet Raydium CLMM PoolState",
        ),
        &mut discovery_failures,
    );
    eprintln!(
        "Mainnet inventory timing: stage=clmm_program_accounts rows={} elapsed_us={}",
        clmm_rows.len(),
        started.elapsed().as_micros()
    );

    let started = Instant::now();
    let (cpmm_rows, cpmm_fetch_stats) = fetch_isolated_with_stats(
        "cpmm_program_accounts",
        fetch_program_accounts_with_stats(
            rpc_urls,
            CPMM_PROGRAM_ID,
            &CPMM_POOL_DISC,
            CPMM_POOL_STATE_LEN,
            "Mainnet Raydium CPMM PoolState",
        ),
        &mut discovery_failures,
    );
    eprintln!(
        "Mainnet inventory timing: stage=cpmm_program_accounts rows={} elapsed_us={}",
        cpmm_rows.len(),
        started.elapsed().as_micros()
    );

    let started = Instant::now();
    let (damm_rows, damm_fetch_stats) = fetch_isolated_with_stats(
        "damm_v2_program_accounts",
        fetch_program_accounts_with_stats(
            rpc_urls,
            arb_damm_v2::DAMM_V2_PROGRAM_ID,
            &DAMM_V2_POOL_DISC,
            DAMM_V2_POOL_ACCOUNT_LEN,
            "Mainnet Meteora DAMM v2 Pool",
        ),
        &mut discovery_failures,
    );
    eprintln!(
        "Mainnet inventory timing: stage=damm_v2_program_accounts rows={} elapsed_us={}",
        damm_rows.len(),
        started.elapsed().as_micros()
    );

    let started = Instant::now();
    let (amm_v4_rows, amm_v4_fetch_stats) = fetch_isolated_with_stats(
        "amm_v4_program_accounts",
        fetch_program_accounts_filtered_with_stats(
            rpc_urls,
            AmmV4Adapter::DEFAULT_PROGRAM_ID,
            &ProgramScanFilter::amm_v4(),
            "Mainnet Raydium AMM v4 AmmInfo",
        ),
        &mut discovery_failures,
    );
    eprintln!(
        "Mainnet inventory timing: stage=amm_v4_program_accounts rows={} elapsed_us={}",
        amm_v4_rows.len(),
        started.elapsed().as_micros()
    );

    let started = Instant::now();
    let (stable_rows, stable_fetch_stats) = fetch_isolated_with_stats(
        "stable_program_accounts",
        fetch_program_accounts_filtered_with_stats(
            rpc_urls,
            StableAdapter::DEFAULT_PROGRAM_ID,
            &ProgramScanFilter::raydium_stable(),
            "Mainnet Raydium Stable AmmInfo",
        ),
        &mut discovery_failures,
    );
    eprintln!(
        "Mainnet inventory timing: stage=stable_program_accounts rows={} elapsed_us={}",
        stable_rows.len(),
        started.elapsed().as_micros()
    );

    let started = Instant::now();
    let (dlmm_pro_rows, dlmm_pro_fetch_stats) = fetch_isolated_with_stats(
        "dlmm_pro_program_accounts",
        fetch_program_accounts_filtered_with_stats(
            rpc_urls,
            DlmmProAdapter::DEFAULT_PROGRAM_ID,
            &ProgramScanFilter::dlmm_pro(),
            "Mainnet Meteora DLMM-Pro Pool",
        ),
        &mut discovery_failures,
    );
    eprintln!(
        "Mainnet inventory timing: stage=dlmm_pro_program_accounts rows={} elapsed_us={}",
        dlmm_pro_rows.len(),
        started.elapsed().as_micros()
    );

    let started = Instant::now();
    let (damm_v1_rows, damm_v1_fetch_stats) = fetch_isolated_with_stats(
        "damm_v1_program_accounts",
        fetch_program_accounts_filtered_with_stats(
            rpc_urls,
            DammV1Adapter::DEFAULT_PROGRAM_ID,
            &ProgramScanFilter::damm_v1_constant_product(),
            "Mainnet Meteora DAMM v1 Pool (ConstantProduct)",
        ),
        &mut discovery_failures,
    );
    eprintln!(
        "Mainnet inventory timing: stage=damm_v1_program_accounts rows={} elapsed_us={}",
        damm_v1_rows.len(),
        started.elapsed().as_micros()
    );

    let started = Instant::now();
    let (pump_rows, pump_fetch_stats) = fetch_isolated_with_stats(
        "pump_program_accounts",
        fetch_program_accounts_filtered_with_stats(
            rpc_urls,
            arb_pump::PUMP_PROGRAM_ID,
            &ProgramScanFilter::pump_bonding_curve(),
            "Mainnet Pump BondingCurve",
        ),
        &mut discovery_failures,
    );
    eprintln!(
        "Mainnet inventory timing: stage=pump_program_accounts rows={} elapsed_us={}",
        pump_rows.len(),
        started.elapsed().as_micros()
    );

    let started = Instant::now();
    let (reserve_rows, reserve_fetch_stats) = fetch_program_accounts_with_stats(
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

    // Fail only when isolation left nothing: every venue scan failed.
    if discovery_failures.len() >= 9 {
        return Err(format!(
            "Mainnet on-chain discovery failed for every venue: {}",
            discovery_failures.join("; ")
        )
        .into());
    }
    if !discovery_failures.is_empty() {
        eprintln!(
            "Mainnet inventory venue failures (continuing without them): {}",
            discovery_failures.join("; ")
        );
    }

    // Funnel L0 (fetch layer) per venue; later stages fill decode/vault/
    // hygiene/selection counts below before the funnel is returned.
    let mut funnel = DiscoveryFunnel {
        failures: discovery_failures.clone(),
        ..DiscoveryFunnel::default()
    };
    funnel.record_fetch("Meteora-DLMM", dlmm_fetch_stats, dlmm_rows.len());
    funnel.record_fetch("Raydium-CLMM", clmm_fetch_stats, clmm_rows.len());
    funnel.record_fetch("Raydium-CPMM", cpmm_fetch_stats, cpmm_rows.len());
    funnel.record_fetch("DAMM-V2", damm_fetch_stats, damm_rows.len());
    funnel.record_fetch("Raydium-AMMv4", amm_v4_fetch_stats, amm_v4_rows.len());
    funnel.record_fetch("Raydium-Stable", stable_fetch_stats, stable_rows.len());
    funnel.record_fetch("DLMM-Pro", dlmm_pro_fetch_stats, dlmm_pro_rows.len());
    funnel.record_fetch("DAMM-V1", damm_v1_fetch_stats, damm_v1_rows.len());
    funnel.record_fetch("Pump", pump_fetch_stats, pump_rows.len());
    funnel.record_fetch("Kamino", reserve_fetch_stats, reserve_rows.len());

    let provider = ProviderId::new("mainnet-program-account-discovery");
    let mut pools = Vec::with_capacity(
        dlmm_rows
            .len()
            .saturating_add(clmm_rows.len())
            .saturating_add(cpmm_rows.len())
            .saturating_add(damm_rows.len())
            .saturating_add(amm_v4_rows.len())
            .saturating_add(stable_rows.len())
            .saturating_add(dlmm_pro_rows.len())
            .saturating_add(damm_v1_rows.len())
            .saturating_add(pump_rows.len()),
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

    for (key, account) in amm_v4_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        if snapshot.owner != AmmV4Adapter::DEFAULT_PROGRAM_ID {
            *decode_rejections
                .entry("Raydium-AMMv4: decode/owner")
                .or_default() += 1;
            continue;
        }
        match arb_raydium_amm_v4::decode_amm_info(&snapshot.data) {
            Ok(state) if state.coin_vault_mint != state.pc_vault_mint => {
                pools.push(Pool {
                    key,
                    mint_x: state.coin_vault_mint,
                    mint_y: state.pc_vault_mint,
                    dex: "Raydium-AMMv4",
                    vault_x: state.coin_vault,
                    vault_y: state.pc_vault,
                    rank: 0,
                });
            }
            Ok(_) => {
                *decode_rejections
                    .entry("Raydium-AMMv4: identical mints")
                    .or_default() += 1;
            }
            Err(_) => {
                *decode_rejections
                    .entry("Raydium-AMMv4: decode/owner")
                    .or_default() += 1;
            }
        }
    }

    for (key, account) in stable_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        if snapshot.owner != StableAdapter::DEFAULT_PROGRAM_ID {
            *decode_rejections
                .entry("Raydium-Stable: decode/owner")
                .or_default() += 1;
            continue;
        }
        match arb_raydium_stable::decode_amm_info(&snapshot.data) {
            Ok(state) if state.coin_vault_mint != state.pc_vault_mint => {
                pools.push(Pool {
                    key,
                    mint_x: state.coin_vault_mint,
                    mint_y: state.pc_vault_mint,
                    dex: "Raydium-Stable",
                    vault_x: state.coin_vault,
                    vault_y: state.pc_vault,
                    rank: 0,
                });
            }
            Ok(_) => {
                *decode_rejections
                    .entry("Raydium-Stable: identical mints")
                    .or_default() += 1;
            }
            Err(_) => {
                *decode_rejections
                    .entry("Raydium-Stable: decode/owner")
                    .or_default() += 1;
            }
        }
    }

    for (key, account) in dlmm_pro_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        if snapshot.owner != DlmmProAdapter::DEFAULT_PROGRAM_ID {
            *decode_rejections
                .entry("DLMM-Pro: decode/owner")
                .or_default() += 1;
            continue;
        }
        match arb_meteora_dlmm_pro::decode_pool(&snapshot.data) {
            Ok(state) if state.token_x_mint != state.token_y_mint => {
                pools.push(Pool {
                    key,
                    mint_x: state.token_x_mint,
                    mint_y: state.token_y_mint,
                    dex: "DLMM-Pro",
                    vault_x: state.reserve_x,
                    vault_y: state.reserve_y,
                    rank: state.liquidity,
                });
            }
            Ok(_) => {
                *decode_rejections
                    .entry("DLMM-Pro: identical mints")
                    .or_default() += 1;
            }
            Err(_) => {
                *decode_rejections
                    .entry("DLMM-Pro: decode/owner")
                    .or_default() += 1;
            }
        }
    }

    for (key, account) in damm_v1_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        if snapshot.owner != DammV1Adapter::DEFAULT_PROGRAM_ID {
            *decode_rejections
                .entry("DAMM-V1: decode/owner")
                .or_default() += 1;
            continue;
        }
        match arb_meteora_damm_v1::decode_pool(&snapshot.data) {
            // The GPA memcmp already preselects curve tag 0; keep the
            // explicit stable-curve rejection so a malformed server filter
            // can never admit a stable DAMM v1 pool into inventory.
            Ok(state) if state.is_stable_curve => {
                *decode_rejections
                    .entry("DAMM-V1: stable curve")
                    .or_default() += 1;
            }
            Ok(state) if state.token_a_mint != state.token_b_mint => {
                pools.push(Pool {
                    key,
                    mint_x: state.token_a_mint,
                    mint_y: state.token_b_mint,
                    dex: "DAMM-V1",
                    vault_x: state.a_vault,
                    vault_y: state.b_vault,
                    rank: 0,
                });
            }
            Ok(_) => {
                *decode_rejections
                    .entry("DAMM-V1: identical mints")
                    .or_default() += 1;
            }
            Err(_) => {
                *decode_rejections
                    .entry("DAMM-V1: decode/owner")
                    .or_default() += 1;
            }
        }
    }

    // Pump.fun bonding curves. The curve account body does not store its
    // token mint (the mint is only the curve PDA preimage) and the curve
    // has no vault accounts, so — unlike the sibling arms above — mint
    // resolution needs one owner-filtered token-account lookup per
    // validated curve (see resolve_pump_token_mint). Pool shape mirrors
    // the targeted-inventory conversion (load_targeted_inventory):
    // default vaults and dex "Pump"; rank carries the SOL-side virtual
    // quote reserves so per-dex liquidity ordering has a real signal.
    // Pump program-wide volume is very large (~1M+ curves), so the
    // existing DISCOVERY_MAX_HYDRATED_ACCOUNTS operator cap is applied
    // loudly before any per-curve RPC work; with no cap configured the
    // scale warning below is printed instead of silently truncating.
    let pump_adapter = PumpFunAdapter::incomplete();
    let mut pump_rows = pump_rows;
    let max_pump_hydrated = configured_discovery_max_hydrated_accounts();
    if max_pump_hydrated > 0 && pump_rows.len() > max_pump_hydrated {
        eprintln!(
            "Mainnet Pump BondingCurve: TRUNCATED by DISCOVERY_MAX_HYDRATED_ACCOUNTS={max_pump_hydrated} (resolving {max_pump_hydrated} of {} curve rows); pagination_complete=false for this source",
            pump_rows.len()
        );
        pump_rows.truncate(max_pump_hydrated);
    } else if !pump_rows.is_empty() {
        eprintln!(
            "Mainnet Pump BondingCurve: {} curve rows to resolve (1-2 token-account RPC calls per validated curve); set DISCOVERY_MAX_HYDRATED_ACCOUNTS to bound this loudly",
            pump_rows.len()
        );
    }
    let (pump_rpc_timeout, _) = configured_program_account_rpc_limits()?;
    let mut pump_skip_providers = vec![false; rpc_urls.len()];
    let mut pump_mint_unresolved = 0usize;
    for (key, account) in pump_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        let curve = match validate_pump_curve(&snapshot) {
            Ok(curve) => curve,
            Err(reason) => {
                *decode_rejections.entry(reason).or_default() += 1;
                continue;
            }
        };
        // Real token reserves sit at offset 24 in the IDL layout (u64);
        // used only as a tie-break preference among PDA-verified
        // mint candidates, never as an admission gate.
        let real_token_reserves = snapshot
            .data
            .get(24..32)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u64::from_le_bytes)
            .unwrap_or_default();
        let Some(token_mint) = resolve_pump_token_mint(
            rpc_urls,
            &key,
            real_token_reserves,
            pump_rpc_timeout,
            &mut pump_skip_providers,
            &pump_adapter,
        ) else {
            pump_mint_unresolved += 1;
            *decode_rejections
                .entry("Pump: mint unresolved")
                .or_default() += 1;
            continue;
        };
        match build_pump_pool(key, &curve, token_mint, &pump_adapter) {
            Ok(pool) => pools.push(pool),
            Err(reason) => {
                *decode_rejections.entry(reason).or_default() += 1;
            }
        }
    }
    if pump_mint_unresolved > 0 {
        eprintln!(
            "Mainnet Pump BondingCurve: {pump_mint_unresolved} validated curves skipped: token mint could not be resolved and PDA-verified"
        );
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

    // Funnel L1 (decode stage): valid pools per DEX + exact rejection reasons.
    for pool in &pools {
        funnel.venue_mut(pool.dex).decode_ok =
            funnel.venue_mut(pool.dex).decode_ok.saturating_add(1);
    }
    for (key, count) in &decode_rejections {
        if let Some((dex, reason)) = key.split_once(": ") {
            *funnel
                .venue_mut(dex)
                .decode_rejected
                .entry(reason)
                .or_default() += *count;
        }
    }

    let before_filter = pools.len();
    let filter_started = Instant::now();
    let VaultFilterOutcome {
        pools,
        dropped_empty_by_dex,
        dropped_dust_by_dex,
        unknown_by_dex,
        unchecked_kept_by_dex,
        dropped_keys: vault_dropped_keys,
        unknown_keys: vault_unknown_keys,
    } = filter_pools_without_vault_liquidity(pools, rpc_urls)?;
    let dropped_dead = vault_dropped_keys.len();
    let unknown_vaults = vault_unknown_keys.len();
    for (dex, count) in &dropped_empty_by_dex {
        funnel.venue_mut(dex).vault_empty = *count;
    }
    for (dex, count) in &dropped_dust_by_dex {
        funnel.venue_mut(dex).vault_dust = *count;
    }
    for (dex, count) in &unknown_by_dex {
        funnel.venue_mut(dex).vault_unknown_kept = *count;
    }
    for (dex, count) in &unchecked_kept_by_dex {
        funnel.venue_mut(dex).vault_unchecked_kept = *count;
    }
    funnel
        .dormant_pools
        .extend(vault_dropped_keys.iter().copied());
    funnel
        .unknown_vault_pools
        .extend(vault_unknown_keys.iter().copied());
    eprintln!(
        "Mainnet inventory timing: stage=vault_liquidity_filter pools_before={} pools_after={} elapsed_us={}",
        before_filter,
        pools.len(),
        filter_started.elapsed().as_micros()
    );

    let (pools, hygiene_summary) = apply_mint_hygiene(pools, &mut reserves, rpc_urls)?;
    for (dex, count) in &hygiene_summary.dropped_allowlist_by_dex {
        funnel.venue_mut(dex).hygiene_allowlist_dropped = *count;
    }
    for (dex, count) in &hygiene_summary.dropped_mint_rejected_by_dex {
        funnel.venue_mut(dex).hygiene_mint_rejected = *count;
    }
    for (dex, count) in &hygiene_summary.dropped_classic_token2022_by_dex {
        funnel.venue_mut(dex).hygiene_classic_token2022 = *count;
    }
    funnel
        .dormant_pools
        .extend(hygiene_summary.dropped_pool_keys.iter().copied());
    for pool in &pools {
        funnel.venue_mut(pool.dex).final_pools =
            funnel.venue_mut(pool.dex).final_pools.saturating_add(1);
    }
    eprintln!(
        "Mainnet on-chain inventory complete: DLMM={}, DAMM-V2={}, DAMM-V1={}, DLMM-Pro={}, CLMM={}, CPMM={}, AMMv4={}, Stable={}, Pump={}, Kamino reserves={} | decode_rejections={:?} | confirmed-empty pools dropped={} unknown vault states retained={}",
        pools.iter().filter(|pool| pool.dex == "Meteora-DLMM").count(),
        pools.iter().filter(|pool| pool.dex == "DAMM-V2").count(),
        pools.iter().filter(|pool| pool.dex == "DAMM-V1").count(),
        pools.iter().filter(|pool| pool.dex == "DLMM-Pro").count(),
        pools.iter().filter(|pool| pool.dex == "Raydium-CLMM").count(),
        pools.iter().filter(|pool| pool.dex == "Raydium-CPMM").count(),
        pools.iter().filter(|pool| pool.dex == "Raydium-AMMv4").count(),
        pools.iter().filter(|pool| pool.dex == "Raydium-Stable").count(),
        pools.iter().filter(|pool| pool.dex == "Pump").count(),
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
    Ok((pools, reserves, funnel))
}

/// Validate one Pump GPA row with the adapter-owned decoder and apply
/// the adapter's own quote-eligibility rejections (complete curves,
/// mayhem/cashback/holder-reward modes, non-SOL quote mint), mirroring
/// the DAMM-V1 stable-curve arm rejection. Returns a static
/// `decode_rejections` key on failure so the arm counts every skip.
fn validate_pump_curve(snapshot: &AccountSnapshot) -> Result<arb_pump::BondingCurve, &'static str> {
    let curve = arb_pump::decode_curve(snapshot, &arb_pump::PUMP_PROGRAM_ID)
        .map_err(|_| "Pump: decode/owner")?;
    if curve.complete {
        return Err("Pump: complete");
    }
    if curve.is_mayhem_mode || curve.is_cashback_coin || curve.is_holder_reward {
        return Err("Pump: mayhem/cashback/holder-reward");
    }
    if curve.quote_mint != Pubkey::default() && curve.quote_mint != arb_pump::WSOL_MINT {
        return Err("Pump: non-SOL quote mint");
    }
    Ok(curve)
}

/// Build the inventory `Pool` for a validated Pump curve, exactly like
/// the targeted-inventory conversion (`load_targeted_inventory`):
/// default vaults (Pump curves have no vault accounts), dex `"Pump"`,
/// and rank from the curve's virtual quote reserves. The resolved token
/// mint is re-verified against the curve PDA before admission.
fn build_pump_pool(
    key: Pubkey,
    curve: &arb_pump::BondingCurve,
    token_mint: Pubkey,
    adapter: &PumpFunAdapter,
) -> Result<Pool, &'static str> {
    if adapter.curve_pda(&token_mint) != key {
        return Err("Pump: mint PDA mismatch");
    }
    if token_mint == Pubkey::default() || token_mint == arb_pump::WSOL_MINT {
        return Err("Pump: identical mints");
    }
    Ok(Pool {
        key,
        mint_x: token_mint,
        mint_y: arb_pump::WSOL_MINT,
        dex: "Pump",
        vault_x: Pubkey::default(),
        vault_y: Pubkey::default(),
        rank: u128::from(curve.virtual_quote_reserves),
    })
}

/// Verify one token-account row as a curve's canonical token vault:
/// initialized state, owner == curve, account key == ATA(curve,
/// token_program, mint), and curve PDA(mint) == curve key. Returns the
/// `(mint, amount)` pair on success. The two PDA checks are decisive —
/// a stray token account that merely names the curve as owner fails.
fn pump_token_account_mint(
    curve_key: &Pubkey,
    token_program: &Pubkey,
    account_key: &Pubkey,
    data: &[u8],
    adapter: &PumpFunAdapter,
) -> Option<(Pubkey, u64)> {
    if data.len() < 109 || data[108] != 1 {
        return None;
    }
    let mint = Pubkey::new_from_array(data.get(0..32)?.try_into().ok()?);
    if data.get(32..64) != Some(curve_key.as_ref()) {
        return None;
    }
    if arb_pump::associated_token_address(curve_key, token_program, &mint) != *account_key {
        return None;
    }
    if adapter.curve_pda(&mint) != *curve_key {
        return None;
    }
    let amount = u64::from_le_bytes(data.get(64..72)?.try_into().ok()?);
    Some((mint, amount))
}

/// Pick the token mint among PDA-verified candidates. Normally there is
/// exactly one; the curve's ATA balance should equal its real token
/// reserves, so that equality breaks ties. Any remaining ambiguity
/// fails closed (`None`).
fn select_pump_mint(candidates: &[(Pubkey, u64)], real_token_reserves: u64) -> Option<Pubkey> {
    let mut mints: Vec<Pubkey> = candidates.iter().map(|(mint, _)| *mint).collect();
    mints.sort_unstable();
    mints.dedup();
    match mints.as_slice() {
        [] => None,
        [only] => Some(*only),
        _ => {
            let mut matching: Vec<Pubkey> = candidates
                .iter()
                .filter(|(_, amount)| *amount == real_token_reserves)
                .map(|(mint, _)| *mint)
                .collect();
            matching.sort_unstable();
            matching.dedup();
            match matching.as_slice() {
                [only] => Some(*only),
                _ => None,
            }
        }
    }
}

/// Resolve a Pump curve's token mint via owner-filtered token-account
/// GPA (memcmp on the token-account owner field at offset 32) against
/// the classic token program first, then Token-2022. One pass per
/// provider per program; quota-exhausted providers are marked skipped
/// for later curves. The mint is only ever returned after the ATA and
/// curve-PDA verification in [`pump_token_account_mint`].
fn resolve_pump_token_mint(
    rpc_urls: &[String],
    curve_key: &Pubkey,
    real_token_reserves: u64,
    request_timeout: Duration,
    skip_providers: &mut [bool],
    adapter: &PumpFunAdapter,
) -> Option<Pubkey> {
    for token_program in [spl_token::ID, arb_config::pins::token_2022_program_id()] {
        let config = RpcProgramAccountsConfig {
            filters: Some(vec![RpcFilterType::Memcmp(Memcmp::new_base58_encoded(
                32,
                curve_key.as_ref(),
            ))]),
            account_config: RpcAccountInfoConfig {
                encoding: Some(UiAccountEncoding::Base64),
                data_slice: None,
                commitment: Some(CommitmentConfig::confirmed()),
                min_context_slot: None,
            },
            with_context: Some(false),
            sort_results: None,
        };
        for (provider_index, url) in rpc_urls.iter().enumerate() {
            if skip_providers.get(provider_index).copied().unwrap_or(false) {
                continue;
            }
            let rpc = RpcClient::new_with_timeout_and_commitment(
                url.clone(),
                request_timeout,
                CommitmentConfig::confirmed(),
            );
            match rpc.get_program_accounts_with_config(&token_program, config.clone()) {
                Ok(rows) => {
                    let candidates: Vec<(Pubkey, u64)> = rows
                        .iter()
                        .filter_map(|(account_key, account)| {
                            pump_token_account_mint(
                                curve_key,
                                &token_program,
                                account_key,
                                &account.data,
                                adapter,
                            )
                        })
                        .collect();
                    if let Some(mint) = select_pump_mint(&candidates, real_token_reserves) {
                        return Some(mint);
                    }
                    // Provider answered but no verified candidate on this
                    // token program; try the next program.
                    break;
                }
                Err(error) => {
                    let safe_error = error.to_string().replace(url, "<redacted-rpc-endpoint>");
                    if is_quota_exhausted_error(&safe_error) {
                        if let Some(flag) = skip_providers.get_mut(provider_index) {
                            *flag = true;
                        }
                    }
                }
            }
        }
    }
    None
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
    filter: &ProgramScanFilter,
    request_timeout: Duration,
    label: &str,
) -> Result<(Vec<(Pubkey, solana_sdk::account::Account)>, FetchStats), String> {
    const GMA_BATCH_SIZE: usize = 100;
    const GMA_MAX_ATTEMPTS_PER_PROVIDER: u32 = 2;

    let mut local_skip = skip_providers.to_vec();
    let pubkey_config = RpcProgramAccountsConfig {
        filters: Some(filter.filters.clone()),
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
    let raw_rows = keys.len();
    // Phase 1 is a single getProgramAccounts call (complete set or error);
    // dedupe defensively so a repeated pubkey is never hydrated twice.
    {
        let mut seen = HashSet::new();
        keys.retain(|key| seen.insert(*key));
    }
    let duplicates_skipped = raw_rows.saturating_sub(keys.len());
    let total_discovered = keys.len();
    let max_hydrated = configured_discovery_max_hydrated_accounts();
    let mut truncated = 0usize;
    if max_hydrated > 0 && keys.len() > max_hydrated {
        truncated = keys.len() - max_hydrated;
        // Explicit operator cap only (default 0 = unlimited). This scan is
        // knowingly truncated, so say so loudly instead of presenting a
        // bounded hydration as a complete inventory.
        eprintln!(
            "{label}: TRUNCATED by DISCOVERY_MAX_HYDRATED_ACCOUNTS={max_hydrated} (hydrating {max_hydrated}/{total_discovered} pubkeys); pagination_complete=false for this source"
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
                                        && filter.account_matches(&account.data) =>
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
        "{label}: dataSlice+getMultipleAccounts complete: discovered={total_discovered}, requested={}, valid={}, missing={missing}, mismatched={mismatched}, pagination_complete={}",
        keys.len(),
        hydrated.len(),
        max_hydrated == 0 || total_discovered <= max_hydrated
    );
    Ok((
        hydrated,
        FetchStats {
            raw_rows,
            duplicates_skipped,
            local_filter_dropped: mismatched,
            hydration_missing: missing,
            truncated,
        },
    ))
}

const DEFAULT_GPA_V2_PAGE_LIMIT: usize = 250;
const GPA_V2_PAGE_PACING: Duration = Duration::from_millis(120);

fn configured_gpa_v2_page_limit() -> usize {
    std::env::var("HELIUS_GPA_V2_PAGE_LIMIT")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|n| n.clamp(1, 10_000))
        .unwrap_or(DEFAULT_GPA_V2_PAGE_LIMIT)
}

/// Parse the GPA v2 page-count guardrail. `0` (and unset/invalid) means
/// unlimited: the scan walks `paginationKey` cursors until the provider
/// exhausts the result set. This reuses `DISCOVERY_MAX_PAGES`, the same
/// knob `universe.rs` honors through `clamp_pages` (0 there also means
/// exhaustive), so one environment value governs both inventory paths.
/// A positive value is an explicit operator cap, never a silent default.
fn gpa_v2_max_pages_from_value(value: Option<&str>) -> usize {
    value
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .unwrap_or(0)
}

fn configured_gpa_v2_max_pages() -> usize {
    gpa_v2_max_pages_from_value(std::env::var("DISCOVERY_MAX_PAGES").ok().as_deref())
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

/// Generalized program-account scan predicate: the server-side
/// [`RpcFilterType`] list (memcmp and/or data-size) plus a local minimum
/// serialized length. This covers venues whose pool accounts carry no
/// 8-byte discriminator (Raydium AMM v4 / Stable) and venues whose pool
/// accounts are variable-length (DLMM-Pro, DAMM v1), which the previous
/// exact discriminator + exact data-size scan could not express.
#[derive(Debug, Clone)]
pub(super) struct ProgramScanFilter {
    pub filters: Vec<RpcFilterType>,
    pub min_len: usize,
}

impl ProgramScanFilter {
    // Public constructor for callers/tests building ad-hoc filters; the
    // named venue constructors below cover production scans.
    #[allow(dead_code)]
    pub(super) fn new(filters: Vec<RpcFilterType>, min_len: usize) -> Self {
        Self { filters, min_len }
    }

    /// Exact discriminator + exact data-size (the pre-existing scan shape).
    pub(super) fn exact(discriminator: &[u8], data_size: usize) -> Self {
        Self {
            filters: vec![
                RpcFilterType::Memcmp(Memcmp::new_base58_encoded(0, discriminator)),
                RpcFilterType::DataSize(data_size as u64),
            ],
            min_len: data_size,
        }
    }

    /// Discriminator memcmp only, with a minimum-length floor (variable-tail
    /// pool accounts such as DLMM-Pro).
    pub(super) fn discriminator(discriminator: &[u8], min_len: usize) -> Self {
        Self {
            filters: vec![RpcFilterType::Memcmp(Memcmp::new_base58_encoded(
                0,
                discriminator,
            ))],
            min_len,
        }
    }

    /// Raydium AMM v4 `AmmInfo`: fixed 752-byte layout, no discriminator.
    pub(super) fn amm_v4() -> Self {
        Self {
            filters: vec![RpcFilterType::DataSize(
                arb_raydium_amm_v4::AMM_INFO_LEN as u64,
            )],
            min_len: arb_raydium_amm_v4::AMM_INFO_LEN,
        }
    }

    /// Raydium Stable `AmmInfo`: fixed 1232-byte layout whose first eight
    /// bytes are the zero `AmmAccount` account-type tag (no discriminator).
    pub(super) fn raydium_stable() -> Self {
        Self {
            filters: vec![
                RpcFilterType::Memcmp(Memcmp::new_base58_encoded(0, &[0u8; 8])),
                RpcFilterType::DataSize(arb_raydium_stable::AMM_INFO_LEN as u64),
            ],
            min_len: arb_raydium_stable::AMM_INFO_LEN,
        }
    }

    /// Pump.fun `BondingCurve`: exact discriminator + exact 206-byte
    /// data-size (the adapter's documented account length).
    pub(super) fn pump_bonding_curve() -> Self {
        Self::exact(&arb_pump::BONDING_CURVE_DISC, arb_pump::BONDING_CURVE_LEN)
    }

    /// Meteora DLMM-Pro `Pool`: 8-byte discriminator + 640-byte header
    /// (648-byte minimum) plus optional extension tails.
    pub(super) fn dlmm_pro() -> Self {
        Self::discriminator(&arb_meteora_dlmm_pro::POOL_DISCRIMINATOR, 648)
    }

    /// Meteora DAMM v1 `Pool`: discriminator + at least 875 bytes, with the
    /// ConstantProduct curve tag (`0`) at offset 874 preselecting the only
    /// curve this scanner's adapter quotes.
    pub(super) fn damm_v1_constant_product() -> Self {
        Self {
            filters: vec![
                RpcFilterType::Memcmp(Memcmp::new_base58_encoded(
                    0,
                    &arb_meteora_damm_v1::POOL_DISCRIMINATOR,
                )),
                RpcFilterType::Memcmp(Memcmp::new_base58_encoded(874, &[0u8])),
            ],
            min_len: 875,
        }
    }

    /// Local re-validation of one hydrated account against this filter:
    /// minimum length, exact data-size when present, and every memcmp
    /// predicate. Base58 memcmps (the only encoding this scanner builds)
    /// are decoded and compared byte-for-byte; anything else fails closed.
    pub(super) fn account_matches(&self, data: &[u8]) -> bool {
        if data.len() < self.min_len {
            return false;
        }
        self.filters.iter().all(|filter| match filter {
            RpcFilterType::DataSize(size) => data.len() as u64 == *size,
            RpcFilterType::Memcmp(memcmp) => memcmp.bytes_match(data),
            // Never constructed by this scanner; fail closed locally.
            RpcFilterType::TokenAccountState => false,
        })
    }
}

// Compatibility wrapper over the generalized builder; production scans
// call `build_gpa_v2_request_filtered` directly.
#[allow(dead_code)]
pub(super) fn build_gpa_v2_request(
    program_id: &Pubkey,
    discriminator: &[u8],
    data_size: usize,
    limit: usize,
    pagination_key: Option<&str>,
) -> Value {
    let filter = ProgramScanFilter::exact(discriminator, data_size);
    build_gpa_v2_request_filtered(program_id, &filter, limit, pagination_key)
}

/// Generalized `getProgramAccountsV2` request builder driven by a
/// [`ProgramScanFilter`]: memcmp filters serialize as
/// `{memcmp:{offset,bytes(base58)}}` and data-size filters as `{dataSize}`.
pub(super) fn build_gpa_v2_request_filtered(
    program_id: &Pubkey,
    filter: &ProgramScanFilter,
    limit: usize,
    pagination_key: Option<&str>,
) -> Value {
    let mut json_filters = Vec::with_capacity(filter.filters.len());
    for rpc_filter in &filter.filters {
        match rpc_filter {
            RpcFilterType::Memcmp(memcmp) => {
                // `Memcmp::bytes()` returns the decoded comparison bytes for
                // every encoding; re-encode as base58 for the GPA v2 JSON.
                let decoded = memcmp.bytes().unwrap_or_default();
                let bytes = solana_sdk::bs58::encode(decoded.as_slice()).into_string();
                json_filters.push(serde_json::json!({
                    "memcmp": {
                        "offset": memcmp.offset(),
                        "bytes": bytes,
                    }
                }));
            }
            RpcFilterType::DataSize(size) => {
                json_filters.push(serde_json::json!({ "dataSize": size }));
            }
            // Never constructed by this scanner; skipped rather than
            // serialized into a malformed GPA request.
            RpcFilterType::TokenAccountState => {}
        }
    }
    let mut cfg = serde_json::json!({
        "encoding": "base64",
        "commitment": "confirmed",
        "limit": limit,
        "filters": json_filters,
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

/// Outcome of one exhausted GPA v2 scan. `complete` is true only when the
/// provider returned no further `paginationKey`; every non-exhaustion exit
/// is an `Err` from [`collect_gpa_v2_pages`] instead.
#[derive(Debug, PartialEq, Eq)]
struct GpaV2Collect {
    accounts: Vec<AccountRow>,
    pages: usize,
    duplicates_skipped: usize,
    complete: bool,
}

/// Dedupe account rows by pubkey, keeping the first occurrence. Providers
/// may repeat a row when the underlying set shifts between pages; the same
/// pool must never be double-counted downstream.
fn dedupe_account_rows(rows: Vec<AccountRow>) -> Vec<AccountRow> {
    let mut seen = HashSet::new();
    rows.into_iter()
        .filter(|(key, _)| seen.insert(*key))
        .collect()
}

/// Walk every GPA v2 page by advancing the `paginationKey` cursor until the
/// provider stops returning one. `max_pages == 0` is unlimited (the
/// default); a positive value is an explicit operator cap from
/// `DISCOVERY_MAX_PAGES`. Hitting the cap, a failed page, a repeated or
/// non-advancing cursor, an empty page that still carries a cursor, or a
/// page contributing zero new accounts all fail closed with
/// `pagination_complete=false` in the message — partial pages are never
/// returned as a successful scan. `pacing` is slept between pages (never
/// after the final one) so exhaustive scans stay rate-limit friendly.
fn collect_gpa_v2_pages<F>(
    max_pages: usize,
    pacing: Duration,
    mut fetch_page: F,
) -> Result<GpaV2Collect, String>
where
    F: FnMut(Option<&str>) -> Result<GpaV2Page, String>,
{
    let mut accounts: Vec<AccountRow> = Vec::new();
    let mut seen: HashSet<Pubkey> = HashSet::new();
    let mut pagination_key: Option<String> = None;
    let mut pages = 0usize;
    let mut duplicates_skipped = 0usize;
    loop {
        if max_pages > 0 && pages >= max_pages {
            return Err(format!(
                "getProgramAccountsV2 pagination incomplete: DISCOVERY_MAX_PAGES={max_pages} \
                 reached after {pages} page(s) / {} account(s); pagination_complete=false",
                accounts.len()
            ));
        }
        let (page, next_key) = fetch_page(pagination_key.as_deref()).map_err(|error| {
            format!(
                "getProgramAccountsV2 pagination incomplete: page {} fetch failed \
                 ({error}); pagination_complete=false",
                pages + 1
            )
        })?;
        pages = pages.saturating_add(1);
        let page_len = page.len();
        let mut new_rows = 0usize;
        for row in page {
            if seen.insert(row.0) {
                accounts.push(row);
                new_rows += 1;
            } else {
                duplicates_skipped = duplicates_skipped.saturating_add(1);
            }
        }
        match next_key {
            None => {
                return Ok(GpaV2Collect {
                    accounts,
                    pages,
                    duplicates_skipped,
                    complete: true,
                });
            }
            Some(ref k) if pagination_key.as_deref() == Some(k.as_str()) => {
                return Err(format!(
                    "getProgramAccountsV2 pagination incomplete: repeated the same \
                     paginationKey cursor after {pages} page(s); pagination_complete=false"
                ));
            }
            Some(_) if page_len == 0 => {
                return Err(format!(
                    "getProgramAccountsV2 pagination incomplete: empty page still returned a \
                     paginationKey cursor after {pages} page(s); pagination_complete=false"
                ));
            }
            Some(_) if new_rows == 0 => {
                return Err(format!(
                    "getProgramAccountsV2 pagination incomplete: page {pages} contributed no \
                     new accounts while the cursor advanced; pagination_complete=false"
                ));
            }
            Some(k) => {
                pagination_key = Some(k);
                if !pacing.is_zero() {
                    std::thread::sleep(pacing);
                }
            }
        }
    }
}

fn fetch_program_accounts_v2(
    url: &str,
    program_id: Pubkey,
    filter: &ProgramScanFilter,
    request_timeout: Duration,
) -> Result<GpaV2Collect, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(request_timeout))
        .build()
        .into();
    let page_limit = configured_gpa_v2_page_limit();
    let max_pages = configured_gpa_v2_max_pages();
    collect_gpa_v2_pages(max_pages, GPA_V2_PAGE_PACING, |pagination_key| {
        let body = build_gpa_v2_request_filtered(&program_id, filter, page_limit, pagination_key);
        let resp = agent
            .post(url)
            .send_json(&body)
            .map_err(|err| err.to_string().replace(url, "<redacted-rpc-endpoint>"))?;
        let json: Value = resp
            .into_body()
            .read_json()
            .map_err(|err| err.to_string().replace(url, "<redacted-rpc-endpoint>"))?;
        parse_gpa_v2_page(&json)
    })
}

/// Per-venue fetch accounting (discovery funnel, L0 structural stage).
/// Invariant: `raw_rows == duplicates_skipped + local_filter_dropped +
/// hydration_missing + truncated + returned_rows`, where `returned_rows`
/// is post-dedupe, post-local-filter validated accounts.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct FetchStats {
    /// Rows returned by the provider transport (GPA v2: deduped accounts +
    /// duplicates skipped across pages; classic: single-call row count;
    /// dataSlice: phase-1 pubkeys before dedupe).
    pub(super) raw_rows: usize,
    pub(super) duplicates_skipped: usize,
    /// Rows rejected by local owner/program + layout filter re-validation.
    pub(super) local_filter_dropped: usize,
    /// Hydration misses (dataSlice path only; account vanished between
    /// phase-1 listing and getMultipleAccounts).
    pub(super) hydration_missing: usize,
    /// Rows not hydrated due to the explicit DISCOVERY_MAX_HYDRATED_ACCOUNTS cap.
    pub(super) truncated: usize,
}

/// Compatibility wrapper preserving the exact discriminator + data-size
/// scan used by existing callers (including `smoke.rs`); delegates to the
/// generalized [`fetch_program_accounts_filtered`]. Stats are discarded;
/// discovery-funnel callers use the `_with_stats` variant below.
pub(super) fn fetch_program_accounts(
    rpc_urls: &[String],
    program_id: Pubkey,
    discriminator: &[u8],
    data_size: usize,
    label: &str,
) -> Result<Vec<(Pubkey, solana_sdk::account::Account)>, Box<dyn Error>> {
    let filter = ProgramScanFilter::exact(discriminator, data_size);
    Ok(fetch_program_accounts_filtered_with_stats(rpc_urls, program_id, &filter, label)?.0)
}

pub(super) fn fetch_program_accounts_with_stats(
    rpc_urls: &[String],
    program_id: Pubkey,
    discriminator: &[u8],
    data_size: usize,
    label: &str,
) -> ProgramAccountFetch {
    let filter = ProgramScanFilter::exact(discriminator, data_size);
    fetch_program_accounts_filtered_with_stats(rpc_urls, program_id, &filter, label)
}

pub(super) fn fetch_program_accounts_filtered_with_stats(
    rpc_urls: &[String],
    program_id: Pubkey,
    filter: &ProgramScanFilter,
    label: &str,
) -> ProgramAccountFetch {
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
            match fetch_program_accounts_v2(url, program_id, filter, request_timeout) {
                Ok(collected) => {
                    // Server-side filters are advisory; re-validate owner,
                    // length, and every memcmp/data-size predicate locally
                    // before any account reaches a decoder. The collector
                    // already deduped by pubkey across pages and only
                    // returns Ok after cursor exhaustion.
                    debug_assert!(collected.complete);
                    let unique_before_filter = collected.accounts.len();
                    let validated: Vec<_> = collected
                        .accounts
                        .into_iter()
                        .filter(|(_, account)| {
                            account.owner == program_id && filter.account_matches(&account.data)
                        })
                        .collect();
                    eprintln!(
                        "{label}: provider #{} (getProgramAccountsV2) returned {} filtered accounts across {} page(s) (duplicates_skipped={}, pagination_complete=true)",
                        provider_index + 1,
                        validated.len(),
                        collected.pages,
                        collected.duplicates_skipped
                    );
                    let stats = FetchStats {
                        raw_rows: unique_before_filter.saturating_add(collected.duplicates_skipped),
                        duplicates_skipped: collected.duplicates_skipped,
                        local_filter_dropped: unique_before_filter.saturating_sub(validated.len()),
                        hydration_missing: 0,
                        truncated: 0,
                    };
                    return Ok((validated, stats));
                }
                Err(error) => {
                    let safe_error = error.replace(url, "<redacted-rpc-endpoint>");
                    let quota_exhausted = is_quota_exhausted_error(&safe_error);
                    eprintln!(
                        "{label}: provider #{} getProgramAccountsV2 pagination_complete=false: {safe_error}; falling back to single-call getProgramAccounts",
                        provider_index + 1
                    );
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
        filters: Some(filter.filters.clone()),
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
                    // Classic getProgramAccounts has no cursor in the RPC
                    // transport used here: a successful call returns the
                    // provider's complete matching set or an error (there
                    // is no supported page iteration to apply). Dedupe
                    // defensively so a provider repeating a row cannot
                    // double-count a pool.
                    let raw_rows = accounts.len();
                    let survivors: Vec<_> = accounts
                        .into_iter()
                        .filter(|(_, account)| {
                            account.owner == program_id && filter.account_matches(&account.data)
                        })
                        .collect();
                    let survivor_count = survivors.len();
                    let validated = dedupe_account_rows(survivors);
                    eprintln!(
                        "{label}: provider #{} returned {} filtered accounts across 1 single-call page(s) (pagination_complete=true)",
                        provider_index + 1,
                        validated.len()
                    );
                    let stats = FetchStats {
                        raw_rows,
                        duplicates_skipped: survivor_count.saturating_sub(validated.len()),
                        local_filter_dropped: raw_rows.saturating_sub(survivor_count),
                        hydration_missing: 0,
                        truncated: 0,
                    };
                    return Ok((validated, stats));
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
            filter,
            request_timeout,
            label,
        ) {
            Ok(result) => return Ok(result),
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

/// Outcome counters for one Stage-0 mint-hygiene pass. Drop counters are
/// mutually exclusive per pool (first matching rule wins, in the order
/// allowlist/denylist -> missing accounts -> mint/extension -> adapter), so
/// `pools_before - pools_after` equals all dropped pool counts combined.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct MintHygieneSummary {
    pub unique_mints_checked: usize,
    pub mint_parsed: usize,
    pub extension_classified: usize,
    pub pools_before: usize,
    pub pools_after: usize,
    pub dropped_token2022_extension: usize,
    pub dropped_classic_only_token2022: usize,
    pub dropped_allowlist_denylist: usize,
    pub rejected_by_extension: usize,
    pub rejected_by_adapter: usize,
    pub rejected_by_missing_accounts: usize,
    pub eligible_for_route_construction: usize,
    pub reserves_dropped_transfer_fee: usize,
    // Per-DEX drop attribution (discovery funnel L1 stage).
    pub dropped_allowlist_by_dex: HashMap<&'static str, usize>,
    pub dropped_mint_rejected_by_dex: HashMap<&'static str, usize>,
    pub dropped_classic_token2022_by_dex: HashMap<&'static str, usize>,
    // Dropped pool keys with (dex, reason) for dormant retention tracking.
    pub dropped_pool_keys: Vec<(Pubkey, &'static str, &'static str)>,
}

impl MintHygieneSummary {
    pub(super) fn as_json(&self, admitted_to_scheduler: usize) -> Value {
        serde_json::json!({
            "discovered": self.pools_before,
            "unique_mints_checked": self.unique_mints_checked,
            "mint_parsed": self.mint_parsed,
            "extension_classified": self.extension_classified,
            "rejected_by_extension": self.rejected_by_extension,
            "rejected_by_adapter": self.rejected_by_adapter,
            "rejected_by_missing_accounts": self.rejected_by_missing_accounts,
            "rejected_by_allowlist_denylist": self.dropped_allowlist_denylist,
            "eligible_for_route_construction": self.eligible_for_route_construction,
            "admitted_to_scheduler": admitted_to_scheduler,
            "reserves_dropped_transfer_fee": self.reserves_dropped_transfer_fee,
        })
    }
}

/// Authoritative Stage-0 mint safety check reusing `arb_pool_filter`.
#[cfg(test)]
pub(super) fn mint_account_passes_hygiene(owner: &Pubkey, data: &[u8], epoch: u64) -> bool {
    let policy = arb_pool_filter::DexToken2022SupportPolicy::default();
    arb_pool_filter::classify_mint_with_policy(Pubkey::default(), owner, data, epoch, &policy)
        .is_ok_and(|classified| classified.is_supported())
}

pub(super) fn classify_mint_for_dex(
    mint: Pubkey,
    owner: &Pubkey,
    data: &[u8],
    epoch: u64,
    dex: &str,
    transfer_hook_allowlist: &[Pubkey],
) -> Result<arb_pool_filter::ClassifiedMintSafety, arb_pool_filter::RejectReason> {
    let policy = arb_pool_filter::DexToken2022SupportPolicy::for_dex(dex, transfer_hook_allowlist);
    arb_pool_filter::classify_mint_with_policy(mint, owner, data, epoch, &policy)
}

fn parse_pubkey_list_env(name: &str) -> HashSet<Pubkey> {
    let mut parsed = HashSet::new();
    let Ok(raw) = std::env::var(name) else {
        return parsed;
    };
    for token in raw.split([',', ';', ' ']) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        match Pubkey::from_str(token) {
            Ok(pubkey) => {
                parsed.insert(pubkey);
            }
            Err(error) => {
                eprintln!("Stage-0 mint hygiene: ignoring malformed entry in {name}: {error}");
            }
        }
    }
    parsed
}

/// Stage 0 (batched Mint Hygiene): fetch every pool/reserve mint in
/// 80-account `fetch_snapshot_view` chunks and drop pools fail-closed on
/// missing mint state, rejected/unsupported Token-2022 extensions, and
/// Token-2022 mints on classic-only DEXes (`Raydium-AMMv4`,
/// `Raydium-Stable`, `DAMM-V1`, whose adapters quote classic SPL only).
/// Also enforces `risk_config.pool_allowlist` / `mint_allowlist` and the
/// `POOL_DENYLIST` / `MINT_DENYLIST` environment lists, and removes Kamino
/// reserves whose mint is rejected or carries a nonzero epoch transfer fee.
/// A chunk whose RPC fetch fails marks its mints missing (reject) instead
/// of aborting discovery; every drop is counted in the summary.
/// Supervisor seam: callers that already hold a `RiskConfig` should invoke
/// this directly; `discover_*_inventory` wires it with the env-loaded
/// config for the on-chain discovery paths.
/// Pure Stage-0 classification over prefetched mint & `ExtraAccountMetaList`
/// account snapshots so both live RPC hygiene and deterministic unit tests
/// share the identical extension + adapter classification rules.
#[allow(clippy::too_many_arguments)]
pub(super) fn classify_pools_from_snapshots(
    pools: Vec<Pool>,
    reserves: &mut HashMap<Pubkey, LoanReserve>,
    mint_accounts: &HashMap<Pubkey, (Pubkey, Vec<u8>)>,
    extra_meta_accounts: &HashMap<Pubkey, (Pubkey, Vec<u8>)>,
    epoch: u64,
    risk_config: &arb_config::RiskConfig,
    pool_denylist: &HashSet<Pubkey>,
    mint_denylist: &HashSet<Pubkey>,
    transfer_hook_allowlist: &[Pubkey],
) -> (Vec<Pool>, MintHygieneSummary) {
    let mut summary = MintHygieneSummary {
        pools_before: pools.len(),
        ..MintHygieneSummary::default()
    };
    let mut seen_mints = HashSet::new();
    for pool in &pools {
        seen_mints.insert(pool.mint_x);
        seen_mints.insert(pool.mint_y);
    }
    for reserve in reserves.values() {
        seen_mints.insert(reserve.mint);
    }
    summary.unique_mints_checked = seen_mints.len();

    let default_policy = arb_pool_filter::DexToken2022SupportPolicy::default();
    let mut reserve_mint_ok: HashMap<Pubkey, Option<u16>> = HashMap::new();
    for mint in &seen_mints {
        if let Some((owner, data)) = mint_accounts.get(mint) {
            if let Ok(classified) = arb_pool_filter::classify_mint_with_policy(
                *mint,
                owner,
                data,
                epoch,
                &default_policy,
            ) {
                summary.mint_parsed = summary.mint_parsed.saturating_add(1);
                if classified.is_token2022 {
                    summary.extension_classified = summary.extension_classified.saturating_add(1);
                }
                reserve_mint_ok.insert(*mint, Some(classified.epoch_transfer_fee_bps));
                continue;
            }
        }
        reserve_mint_ok.insert(*mint, None);
    }

    let pool_allowlist_empty = risk_config.pool_allowlist.is_empty();
    let mint_allowlist: HashSet<Pubkey> = risk_config.mint_allowlist.iter().copied().collect();
    let mut kept: Vec<Pool> = Vec::with_capacity(pools.len());

    let validate_extra_metas = |mint: Pubkey, hook_prog: Pubkey| -> Result<(), &'static str> {
        let pda = arb_pool_filter::transfer_hook_extra_account_meta_list_pda(&mint, &hook_prog);
        let Some((owner, data)) = extra_meta_accounts.get(&pda) else {
            return Err("missing_accounts");
        };
        arb_pool_filter::validate_transfer_hook_extra_account_metas(
            &mint, &hook_prog, &pda, owner, data, 16,
        )
        .map(|_| ())
        .map_err(|_| "extension")
    };

    for pool in pools {
        let allowlisted_out = (!pool_allowlist_empty
            && !risk_config.pool_allowlist.contains(&pool.key))
            || (!mint_allowlist.is_empty()
                && (!mint_allowlist.contains(&pool.mint_x)
                    || !mint_allowlist.contains(&pool.mint_y)));
        let denylisted_out = pool_denylist.contains(&pool.key)
            || mint_denylist.contains(&pool.mint_x)
            || mint_denylist.contains(&pool.mint_y);
        if allowlisted_out || denylisted_out {
            summary.dropped_allowlist_denylist =
                summary.dropped_allowlist_denylist.saturating_add(1);
            *summary
                .dropped_allowlist_by_dex
                .entry(pool.dex)
                .or_default() += 1;
            summary
                .dropped_pool_keys
                .push((pool.key, pool.dex, "hygiene_allowlist_denylist"));
            continue;
        }

        let (Some((owner_x, data_x)), Some((owner_y, data_y))) = (
            mint_accounts.get(&pool.mint_x),
            mint_accounts.get(&pool.mint_y),
        ) else {
            summary.dropped_token2022_extension =
                summary.dropped_token2022_extension.saturating_add(1);
            summary.rejected_by_missing_accounts =
                summary.rejected_by_missing_accounts.saturating_add(1);
            *summary
                .dropped_mint_rejected_by_dex
                .entry(pool.dex)
                .or_default() += 1;
            summary
                .dropped_pool_keys
                .push((pool.key, pool.dex, "hygiene_missing_accounts"));
            continue;
        };

        let policy =
            arb_pool_filter::DexToken2022SupportPolicy::for_dex(pool.dex, transfer_hook_allowlist);
        let class_x = arb_pool_filter::classify_mint_with_policy(
            pool.mint_x,
            owner_x,
            data_x,
            epoch,
            &policy,
        );
        let class_y = arb_pool_filter::classify_mint_with_policy(
            pool.mint_y,
            owner_y,
            data_y,
            epoch,
            &policy,
        );

        let (Ok(info_x), Ok(info_y)) = (class_x, class_y) else {
            summary.dropped_token2022_extension =
                summary.dropped_token2022_extension.saturating_add(1);
            summary.rejected_by_extension = summary.rejected_by_extension.saturating_add(1);
            *summary
                .dropped_mint_rejected_by_dex
                .entry(pool.dex)
                .or_default() += 1;
            summary
                .dropped_pool_keys
                .push((pool.key, pool.dex, "hygiene_mint_rejected"));
            continue;
        };

        if policy.classic_spl_only && (info_x.is_token2022 || info_y.is_token2022) {
            summary.dropped_classic_only_token2022 =
                summary.dropped_classic_only_token2022.saturating_add(1);
            summary.rejected_by_adapter = summary.rejected_by_adapter.saturating_add(1);
            *summary
                .dropped_classic_token2022_by_dex
                .entry(pool.dex)
                .or_default() += 1;
            summary
                .dropped_pool_keys
                .push((pool.key, pool.dex, "hygiene_classic_only_token2022"));
            continue;
        }

        if (!info_x.is_supported() && !info_x.requires_transfer_hook_extra_accounts())
            || (!info_y.is_supported() && !info_y.requires_transfer_hook_extra_accounts())
        {
            let support_worst = if matches!(
                info_x.overall_support,
                arb_pool_filter::TokenExtensionSupport::Unsupported
            ) || matches!(
                info_y.overall_support,
                arb_pool_filter::TokenExtensionSupport::Unsupported
            ) {
                "adapter"
            } else {
                "extension"
            };
            summary.dropped_token2022_extension =
                summary.dropped_token2022_extension.saturating_add(1);
            if support_worst == "adapter" {
                summary.rejected_by_adapter = summary.rejected_by_adapter.saturating_add(1);
            } else {
                summary.rejected_by_extension = summary.rejected_by_extension.saturating_add(1);
            }
            *summary
                .dropped_mint_rejected_by_dex
                .entry(pool.dex)
                .or_default() += 1;
            summary
                .dropped_pool_keys
                .push((pool.key, pool.dex, "hygiene_mint_rejected"));
            continue;
        }

        let mut extra_meta_error: Option<&'static str> = None;
        for (mint_key, info) in [(pool.mint_x, &info_x), (pool.mint_y, &info_y)] {
            if info.requires_transfer_hook_extra_accounts() {
                if let Some(hook_prog) = info.transfer_hook_program_id {
                    if let Err(kind) = validate_extra_metas(mint_key, hook_prog) {
                        extra_meta_error = Some(kind);
                        break;
                    }
                } else {
                    extra_meta_error = Some("extension");
                    break;
                }
            }
        }
        if let Some(kind) = extra_meta_error {
            summary.dropped_token2022_extension =
                summary.dropped_token2022_extension.saturating_add(1);
            if kind == "missing_accounts" {
                summary.rejected_by_missing_accounts =
                    summary.rejected_by_missing_accounts.saturating_add(1);
                summary
                    .dropped_pool_keys
                    .push((pool.key, pool.dex, "hygiene_missing_accounts"));
            } else {
                summary.rejected_by_extension = summary.rejected_by_extension.saturating_add(1);
                summary
                    .dropped_pool_keys
                    .push((pool.key, pool.dex, "hygiene_mint_rejected"));
            }
            *summary
                .dropped_mint_rejected_by_dex
                .entry(pool.dex)
                .or_default() += 1;
            continue;
        }

        kept.push(pool);
    }

    summary.pools_after = kept.len();
    summary.eligible_for_route_construction = kept.len();

    let dropped_reserve_keys: Vec<Pubkey> = reserves
        .keys()
        .filter(|key| {
            let reserve = &reserves[*key];
            match reserve_mint_ok.get(&reserve.mint).copied().flatten() {
                Some(bps) => bps != 0,
                None => true,
            }
        })
        .copied()
        .collect();
    summary.reserves_dropped_transfer_fee = dropped_reserve_keys.len();
    for key in dropped_reserve_keys {
        reserves.remove(&key);
    }

    (kept, summary)
}

pub(super) fn filter_pools_by_hygiene(
    pools: Vec<Pool>,
    reserves: &mut HashMap<Pubkey, LoanReserve>,
    rpc_urls: &[String],
    risk_config: &arb_config::RiskConfig,
) -> Result<(Vec<Pool>, MintHygieneSummary), Box<dyn Error>> {
    const HYGIENE_CHUNK: usize = 80;
    let pool_denylist = parse_pubkey_list_env("POOL_DENYLIST");
    let mint_denylist = parse_pubkey_list_env("MINT_DENYLIST");

    let mut unique_mints: Vec<Pubkey> = Vec::new();
    let mut seen_mints: HashSet<Pubkey> = HashSet::new();
    for pool in &pools {
        for mint in [pool.mint_x, pool.mint_y] {
            if seen_mints.insert(mint) {
                unique_mints.push(mint);
            }
        }
    }
    for reserve in reserves.values() {
        if seen_mints.insert(reserve.mint) {
            unique_mints.push(reserve.mint);
        }
    }

    let mut mint_accounts: HashMap<Pubkey, (Pubkey, Vec<u8>)> =
        HashMap::with_capacity(unique_mints.len());
    let mut epoch = 0u64;
    for chunk in unique_mints.chunks(HYGIENE_CHUNK) {
        match fetch_snapshot_view(rpc_urls, chunk) {
            Ok(view) => {
                epoch = epoch.max(view.clock.epoch);
                for mint in chunk {
                    if let Some(snapshot) = view.get(mint) {
                        mint_accounts.insert(*mint, (snapshot.owner, snapshot.data.to_vec()));
                    }
                }
            }
            Err(error) => {
                eprintln!(
                    "Stage-0 mint hygiene: chunk of {} mints unavailable ({error}); treating as missing (fail-closed)",
                    chunk.len()
                );
            }
        }
    }

    // If any mint carries an active allowlisted hook for Meteora-DLMM, fetch its
    // ExtraAccountMetaList PDA before finalizing Stage-0 admission.
    let dlmm_policy = arb_pool_filter::DexToken2022SupportPolicy::for_dex("Meteora-DLMM", &[]);
    let mut hook_pdas: Vec<Pubkey> = Vec::new();
    for (mint, (owner, data)) in &mint_accounts {
        if let Ok(classified) =
            arb_pool_filter::classify_mint_with_policy(*mint, owner, data, epoch, &dlmm_policy)
        {
            if classified.requires_transfer_hook_extra_accounts() {
                if let Some(hook_prog) = classified.transfer_hook_program_id {
                    hook_pdas.push(arb_pool_filter::transfer_hook_extra_account_meta_list_pda(
                        mint, &hook_prog,
                    ));
                }
            }
        }
    }
    hook_pdas.sort_unstable();
    hook_pdas.dedup();
    let mut extra_meta_accounts: HashMap<Pubkey, (Pubkey, Vec<u8>)> = HashMap::new();
    for chunk in hook_pdas.chunks(HYGIENE_CHUNK) {
        if let Ok(view) = fetch_snapshot_view(rpc_urls, chunk) {
            for pda in chunk {
                if let Some(snapshot) = view.get(pda) {
                    extra_meta_accounts.insert(*pda, (snapshot.owner, snapshot.data.to_vec()));
                }
            }
        }
    }

    let (kept, summary) = classify_pools_from_snapshots(
        pools,
        reserves,
        &mint_accounts,
        &extra_meta_accounts,
        epoch,
        risk_config,
        &pool_denylist,
        &mint_denylist,
        &[],
    );

    eprintln!(
        "Stage-0 mint hygiene: {summary:?}; pool_allowlist={} mint_allowlist={} pool_denylist={} mint_denylist={}",
        risk_config.pool_allowlist.len(),
        risk_config.mint_allowlist.len(),
        pool_denylist.len(),
        mint_denylist.len()
    );
    Ok((kept, summary))
}

fn configured_risk_config_for_hygiene() -> arb_config::RiskConfig {
    // Env-overlay loading (same path run.rs uses) so POOL_ALLOWLIST /
    // MINT_ALLOWLIST from the environment are honored here too; a plain
    // load_file would silently ignore them on targeted/discovery paths.
    // On load failure, fail loudly but keep scanning with defaults: the
    // hygiene filter itself is fail-closed for unknown mint state, and
    // empty allowlists admit all (denylists still apply via env vars in
    // filter_pools_by_hygiene).
    match arb_config::Config::load_or_default(None) {
        Ok(config) => config.risk,
        Err(error) => {
            eprintln!(
                "Stage-0 mint hygiene: failed to load config ({error}); using default risk config (empty allowlists)"
            );
            arb_config::Config::default().risk
        }
    }
}

fn apply_mint_hygiene(
    pools: Vec<Pool>,
    reserves: &mut Vec<LoanReserve>,
    rpc_urls: &[String],
) -> Result<(Vec<Pool>, MintHygieneSummary), Box<dyn Error>> {
    let risk_config = configured_risk_config_for_hygiene();
    let mut reserve_map: HashMap<Pubkey, LoanReserve> = reserves
        .drain(..)
        .map(|reserve| (reserve.key, reserve))
        .collect();
    let (kept, summary) = filter_pools_by_hygiene(pools, &mut reserve_map, rpc_urls, &risk_config)?;
    *reserves = reserve_map.into_values().collect();
    Ok((kept, summary))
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

/// Per-DEX outcome of the vault-liquidity prefilter (discovery funnel L1).
/// `dropped_keys` feeds dormant retention with exact reasons; `unknown_keys`
/// are kept-but-unverified pools awaiting exact validation.
#[derive(Debug, Default, Clone)]
pub(super) struct VaultFilterOutcome {
    pub(super) pools: Vec<Pool>,
    pub(super) dropped_empty_by_dex: HashMap<&'static str, usize>,
    pub(super) dropped_dust_by_dex: HashMap<&'static str, usize>,
    pub(super) unknown_by_dex: HashMap<&'static str, usize>,
    pub(super) unchecked_kept_by_dex: HashMap<&'static str, usize>,
    pub(super) dropped_keys: Vec<(Pubkey, &'static str, &'static str)>,
    pub(super) unknown_keys: Vec<Pubkey>,
}

/// Drop only pools whose two reserve/vault states prove one side is empty.
/// Missing, malformed, or uninitialized token accounts remain Unknown and are
/// kept for exact adapter validation; they are never converted into zero.
/// Only pools sharing a normalized mint pair are batch-checked.
pub(super) fn filter_pools_without_vault_liquidity(
    pools: Vec<Pool>,
    rpc_urls: &[String],
) -> Result<VaultFilterOutcome, Box<dyn Error>> {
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
        let mut unchecked_kept_by_dex: HashMap<&'static str, usize> = HashMap::new();
        let mut unknown_keys: Vec<Pubkey> = Vec::new();
        for (pool, needs_check) in pools.iter().zip(checked.iter()) {
            *unchecked_kept_by_dex.entry(pool.dex).or_default() += 1;
            if *needs_check {
                unknown_keys.push(pool.key);
            }
        }
        return Ok(VaultFilterOutcome {
            pools,
            dropped_empty_by_dex: HashMap::new(),
            dropped_dust_by_dex: HashMap::new(),
            unknown_by_dex: HashMap::new(),
            unchecked_kept_by_dex,
            dropped_keys: Vec::new(),
            unknown_keys,
        });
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
    let mut outcome = VaultFilterOutcome {
        pools: Vec::new(),
        dropped_empty_by_dex: HashMap::new(),
        dropped_dust_by_dex: HashMap::new(),
        unknown_by_dex: HashMap::new(),
        unchecked_kept_by_dex: HashMap::new(),
        dropped_keys: Vec::new(),
        unknown_keys: Vec::new(),
    };
    for (mut pool, needs_check) in pools.into_iter().zip(checked) {
        if needs_check {
            let x = amounts.get(&pool.vault_x).copied().flatten();
            let y = amounts.get(&pool.vault_y).copied().flatten();
            match classify_vault_liquidity_with_min(x, y, min_vault_raw) {
                VaultLiquidity::Funded { rank } => {
                    pool.rank = rank;
                    kept.push(pool);
                }
                VaultLiquidity::Empty => {
                    dropped_empty += 1;
                    *outcome.dropped_empty_by_dex.entry(pool.dex).or_default() += 1;
                    outcome
                        .dropped_keys
                        .push((pool.key, pool.dex, "vault_empty"));
                }
                VaultLiquidity::Dust => {
                    dropped_dust += 1;
                    *outcome.dropped_dust_by_dex.entry(pool.dex).or_default() += 1;
                    outcome
                        .dropped_keys
                        .push((pool.key, pool.dex, "vault_dust"));
                }
                VaultLiquidity::Unknown => {
                    unknown_vaults += 1;
                    *outcome.unknown_by_dex.entry(pool.dex).or_default() += 1;
                    outcome.unknown_keys.push(pool.key);
                    kept.push(pool);
                }
            }
        } else {
            *outcome.unchecked_kept_by_dex.entry(pool.dex).or_default() += 1;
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
    outcome.pools = kept;
    Ok(outcome)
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
/// Returns (kept, cap_dropped, dedupe_dropped): `dedupe_dropped` counts
/// identical-mint and duplicate-key losses in the first filter (funnel L0),
/// `cap_dropped` counts the explicit per-DEX cap shortfall (L2 demotion).
pub(super) fn select_route_universe(
    pools: Vec<Pool>,
    per_dex_limit: usize,
) -> (Vec<Pool>, usize, usize) {
    let input_count = pools.len();
    let mut seen = HashSet::new();
    let mut unique = pools
        .into_iter()
        .filter(|pool| pool.mint_x != pool.mint_y && seen.insert(pool.key))
        .collect::<Vec<_>>();
    let dedupe_dropped = input_count.saturating_sub(unique.len());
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
        return (unique, 0, dedupe_dropped);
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
    (kept, dropped, dedupe_dropped)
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
) -> (Vec<Pool>, usize, usize) {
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

fn validate_targeted_inventory_cluster(root: &serde_json::Value) -> Result<(), Box<dyn Error>> {
    let cluster = root["coverage"]["cluster"]
        .as_str()
        .or_else(|| root["cluster"].as_str())
        .ok_or("targeted inventory must declare coverage.cluster or top-level cluster")?;
    if cluster != "mainnet-beta" {
        return Err(format!(
            "targeted inventory cluster mismatch: expected mainnet-beta, got {cluster}"
        )
        .into());
    }
    Ok(())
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
    validate_targeted_inventory_cluster(&root)?;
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
    warn_if_cross_dex_rank_skew(&pools, &root);
    eprintln!(
        "Targeted Mainnet inventory loaded: pools={}, Kamino reserves={}, source=local-file; full program-account discovery skipped; live account state will be revalidated before quote",
        pools.len(),
        reserves.len()
    );
    Ok((pools, reserves))
}

/// Detect mixed-unit `rank` values across DEXes inside a targeted inventory
/// file (for example USD TVL on one venue alongside raw token amounts on
/// another). Emits a loud operator warning so dust pools cannot silently hide
/// behind incomparable rankings.
fn warn_if_cross_dex_rank_skew(pools: &[Pool], root: &serde_json::Value) {
    let rank_unit = root["coverage"]["rank_unit"].as_str();
    let mut by_dex: std::collections::BTreeMap<&'static str, Vec<u128>> =
        std::collections::BTreeMap::new();
    for pool in pools {
        if pool.rank > 0 {
            by_dex.entry(pool.dex).or_default().push(pool.rank);
        }
    }
    let mut medians: Vec<(&'static str, u128)> = by_dex
        .into_iter()
        .map(|(dex, mut ranks)| {
            ranks.sort_unstable();
            (dex, ranks[ranks.len() / 2])
        })
        .collect();
    if medians.len() < 2 {
        return;
    }
    medians.sort_by_key(|(_, med)| *med);
    let min_med = medians[0].1;
    let max_med = medians[medians.len() - 1].1;
    if min_med > 0 && max_med / min_med >= 1_000 {
        let summary = medians
            .iter()
            .map(|(dex, med)| format!("{dex}={med}"))
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!(
            "WARNING: targeted inventory rank skew across DEXes ({max_med}/{min_med} >= 1000x); rank_unit={}; medians=[{summary}]. Cross-DEX ranking and bottleneck liquidity ordering may be invalid unless all venues share the same USD rank unit.",
            rank_unit.unwrap_or("unspecified")
        );
    }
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

#[cfg(test)]
mod mint_hygiene_tests {
    use super::{
        build_gpa_v2_request_filtered, classify_mint_for_dex, classify_pools_from_snapshots,
        mint_account_passes_hygiene, ProgramScanFilter,
    };
    use solana_pubkey::Pubkey;

    fn token2022_owner() -> Pubkey {
        arb_config::pins::token_2022_program_id()
    }

    fn tlv(ext_type: u16, value: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&ext_type.to_le_bytes());
        out.extend_from_slice(&(value.len() as u16).to_le_bytes());
        out.extend_from_slice(value);
        out
    }

    fn mint_with_extensions(extensions: &[u8]) -> Vec<u8> {
        let mut data = vec![0u8; 82];
        data[45] = 1;
        if extensions.is_empty() {
            return data;
        }
        data.resize(165, 0);
        data.push(1); // AccountType::Mint
        data.extend_from_slice(extensions);
        data
    }

    fn transfer_fee_config(
        older_epoch: u64,
        older_bps: u16,
        newer_epoch: u64,
        newer_bps: u16,
    ) -> Vec<u8> {
        let mut value = vec![0u8; 72]; // authorities + withheld
        value.extend_from_slice(&older_epoch.to_le_bytes());
        value.extend_from_slice(&u64::MAX.to_le_bytes());
        value.extend_from_slice(&older_bps.to_le_bytes());
        value.extend_from_slice(&newer_epoch.to_le_bytes());
        value.extend_from_slice(&u64::MAX.to_le_bytes());
        value.extend_from_slice(&newer_bps.to_le_bytes());
        value
    }

    #[test]
    fn classic_and_plain_token2022_mints_pass() {
        let classic = {
            let mut data = vec![0u8; 82];
            data[45] = 1;
            data
        };
        let info = classify_mint_for_dex(
            Pubkey::new_unique(),
            &spl_token::ID,
            &classic,
            10,
            "Meteora-DLMM",
            &[],
        )
        .expect("classic ok");
        assert!(info.is_supported());
        assert!(!info.is_token2022);
        assert_eq!(info.epoch_transfer_fee_bps, 0);

        let plain_2022 = mint_with_extensions(&[]);
        let info = classify_mint_for_dex(
            Pubkey::new_unique(),
            &token2022_owner(),
            &plain_2022,
            10,
            "Meteora-DLMM",
            &[],
        )
        .expect("t22 ok");
        assert!(info.is_supported());
        assert!(info.is_token2022);
    }

    #[test]
    fn transfer_fee_epoch_selection_uses_newer_at_or_after_its_epoch() {
        let value = transfer_fee_config(0, 50, 100, 25);
        let data = mint_with_extensions(&tlv(1, &value));
        let info_pre = classify_mint_for_dex(
            Pubkey::new_unique(),
            &token2022_owner(),
            &data,
            99,
            "Meteora-DLMM",
            &[],
        )
        .expect("fee mint ok");
        assert_eq!(info_pre.epoch_transfer_fee_bps, 50);

        let info_post = classify_mint_for_dex(
            Pubkey::new_unique(),
            &token2022_owner(),
            &data,
            100,
            "Meteora-DLMM",
            &[],
        )
        .expect("fee mint ok");
        assert_eq!(info_post.epoch_transfer_fee_bps, 25);
    }

    #[test]
    fn dangerous_extensions_are_rejected() {
        // Active transfer hook: nonzero program pubkey in last 32 bytes.
        let hook_value = {
            let mut value = vec![0u8; 64];
            value[32..64].copy_from_slice(&Pubkey::new_unique().to_bytes());
            value
        };
        let data = mint_with_extensions(&tlv(14, &hook_value));
        assert!(!mint_account_passes_hygiene(&token2022_owner(), &data, 0));

        // Authority-only TransferHook (program_id == 0, authority != 0) is Unsafe -> rejected.
        let auth_only_hook = {
            let mut value = vec![0u8; 64];
            value[0..32].copy_from_slice(&Pubkey::new_unique().to_bytes());
            value
        };
        let data = mint_with_extensions(&tlv(14, &auth_only_hook));
        assert!(!mint_account_passes_hygiene(&token2022_owner(), &data, 0));

        // Fully revoked hook (zero authority + zero program) passes.
        let data = mint_with_extensions(&tlv(14, &[0u8; 64]));
        assert!(mint_account_passes_hygiene(&token2022_owner(), &data, 0));

        // PermanentDelegate (12) rejected when not enabled by adapter policy.
        let mut pd = vec![0u8; 32];
        pd.copy_from_slice(&Pubkey::new_unique().to_bytes());
        let data = mint_with_extensions(&tlv(12, &pd));
        assert!(!mint_account_passes_hygiene(&token2022_owner(), &data, 0));

        // NonTransferable (9) rejects on presence.
        let data = mint_with_extensions(&tlv(9, &[]));
        assert!(!mint_account_passes_hygiene(&token2022_owner(), &data, 0));

        // Pausable (26): `PausableConfig` is 32-byte authority + 1-byte paused PodBool = 33 bytes.
        let mut paused_cfg = vec![0u8; 33];
        paused_cfg[32] = 1;
        let data = mint_with_extensions(&tlv(26, &paused_cfg));
        assert!(!mint_account_passes_hygiene(&token2022_owner(), &data, 0));
        paused_cfg[32] = 0;
        let data = mint_with_extensions(&tlv(26, &paused_cfg));
        assert!(mint_account_passes_hygiene(&token2022_owner(), &data, 0));

        // DefaultAccountState (6): Frozen (2) rejects, Initialized (1) passes.
        let data = mint_with_extensions(&tlv(6, &[2]));
        assert!(!mint_account_passes_hygiene(&token2022_owner(), &data, 0));
        let data = mint_with_extensions(&tlv(6, &[1]));
        assert!(mint_account_passes_hygiene(&token2022_owner(), &data, 0));

        // Unsupported extension (MemoTransfer = 8) rejects.
        let data = mint_with_extensions(&tlv(8, &[0]));
        assert!(!mint_account_passes_hygiene(&token2022_owner(), &data, 0));

        // Passive MetadataPointer (18) passes.
        let data = mint_with_extensions(&tlv(18, &[0u8; 64]));
        assert!(mint_account_passes_hygiene(&token2022_owner(), &data, 0));
    }

    #[test]
    fn uninitialized_wrong_owner_and_malformed_mints_are_rejected() {
        let mut data = vec![0u8; 82];
        data[45] = 0;
        assert!(!mint_account_passes_hygiene(&spl_token::ID, &data, 0));
        assert!(!mint_account_passes_hygiene(
            &Pubkey::new_unique(),
            &data,
            0
        ));
        let truncated = mint_with_extensions(&[1, 0, 200, 0, 1, 2]);
        assert!(!mint_account_passes_hygiene(
            &token2022_owner(),
            &truncated,
            0
        ));
    }

    #[test]
    fn stage0_rejected_pools_never_enter_kept_set_for_scheduler() {
        let mint_wsol = super::WSOL_MINT;
        let mint_ok = Pubkey::new_unique();
        let mint_pump = Pubkey::new_unique();
        let mut spl_data = vec![0u8; 82];
        spl_data[45] = 1;
        spl_data[44] = 9;

        let mut hook_val = vec![0u8; 64];
        hook_val[0..32].copy_from_slice(&Pubkey::new_unique().to_bytes());
        let pump_data = mint_with_extensions(&tlv(14, &hook_val));

        let mut mint_accounts = super::HashMap::new();
        mint_accounts.insert(mint_wsol, (spl_token::ID, spl_data.clone()));
        mint_accounts.insert(mint_ok, (token2022_owner(), mint_with_extensions(&[])));
        mint_accounts.insert(mint_pump, (token2022_owner(), pump_data));

        let pool_ok = super::Pool {
            key: Pubkey::new_unique(),
            mint_x: mint_wsol,
            mint_y: mint_ok,
            dex: "Meteora-DLMM",
            vault_x: Pubkey::new_unique(),
            vault_y: Pubkey::new_unique(),
            rank: 10,
        };
        let pool_pump = super::Pool {
            key: Pubkey::new_unique(),
            mint_x: mint_wsol,
            mint_y: mint_pump,
            dex: "Meteora-DLMM",
            vault_x: Pubkey::new_unique(),
            vault_y: Pubkey::new_unique(),
            rank: 10,
        };
        let pool_classic_t22 = super::Pool {
            key: Pubkey::new_unique(),
            mint_x: mint_wsol,
            mint_y: mint_ok,
            dex: "Raydium-AMMv4",
            vault_x: Pubkey::new_unique(),
            vault_y: Pubkey::new_unique(),
            rank: 10,
        };

        let mut reserves = super::HashMap::new();
        let (kept, summary) = classify_pools_from_snapshots(
            vec![pool_ok.clone(), pool_pump, pool_classic_t22],
            &mut reserves,
            &mint_accounts,
            &super::HashMap::new(),
            0,
            &arb_config::RiskConfig::default(),
            &super::HashSet::new(),
            &super::HashSet::new(),
            &[],
        );

        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].key, pool_ok.key);
        assert_eq!(summary.pools_before, 3);
        assert_eq!(summary.pools_after, 1);
        assert_eq!(summary.eligible_for_route_construction, 1);
        assert_eq!(summary.rejected_by_extension, 1);
        assert_eq!(summary.rejected_by_adapter, 1);
    }

    #[test]
    fn program_scan_filter_matches_memcmp_datasize_and_min_len() {
        let damm_v1 = ProgramScanFilter::damm_v1_constant_product();
        let mut pool = vec![0u8; 900];
        pool[..8].copy_from_slice(&arb_meteora_damm_v1::POOL_DISCRIMINATOR);
        assert!(damm_v1.account_matches(&pool));
        pool[874] = 1;
        assert!(
            !damm_v1.account_matches(&pool),
            "stable curve tag must not match"
        );
        assert!(
            !damm_v1.account_matches(&pool[..874]),
            "below min_len must not match"
        );

        let amm_v4 = ProgramScanFilter::amm_v4();
        assert!(amm_v4.account_matches(&vec![0u8; 752]));
        assert!(!amm_v4.account_matches(&vec![0u8; 751]));

        let stable = ProgramScanFilter::raydium_stable();
        assert!(stable.account_matches(&vec![0u8; 1232]));
        let mut nonzero_tag = vec![0u8; 1232];
        nonzero_tag[0] = 1;
        assert!(!stable.account_matches(&nonzero_tag));

        let req = build_gpa_v2_request_filtered(&Pubkey::new_unique(), &damm_v1, 100, None);
        assert_eq!(req["params"][1]["filters"][1]["memcmp"]["offset"], 874);
        assert!(req["params"][1].get("paginationKey").is_none());
    }
}

#[cfg(test)]
mod gpa_v2_pagination_tests {
    use super::{
        collect_gpa_v2_pages, dedupe_account_rows, gpa_v2_max_pages_from_value, AccountRow,
        GpaV2Page,
    };
    use solana_pubkey::Pubkey;
    use std::cell::RefCell;
    use std::time::Duration;

    fn row(key: Pubkey) -> AccountRow {
        (
            key,
            solana_sdk::account::Account {
                lamports: 1,
                data: vec![0u8; 8],
                owner: Pubkey::new_unique(),
                executable: false,
                rent_epoch: 0,
            },
        )
    }

    fn keys_of(rows: &[AccountRow]) -> Vec<Pubkey> {
        rows.iter().map(|(key, _)| *key).collect()
    }

    type RecordedCursors = std::rc::Rc<RefCell<Vec<Option<String>>>>;

    /// Fake page source: serves `pages` in order (the last entry repeats
    /// if over-polled) and records every cursor it was called with.
    fn fake_source(
        pages: Vec<Result<GpaV2Page, String>>,
    ) -> (
        impl FnMut(Option<&str>) -> Result<GpaV2Page, String>,
        RecordedCursors,
    ) {
        let cursors = std::rc::Rc::new(RefCell::new(Vec::new()));
        let recorded = cursors.clone();
        let mut call = 0usize;
        let fetch = move |cursor: Option<&str>| {
            recorded.borrow_mut().push(cursor.map(ToOwned::to_owned));
            let page = &pages[call.min(pages.len() - 1)];
            call += 1;
            // Clone rows so the fake can be polled repeatedly; Pubkey and
            // Account are both Clone.
            match page {
                Ok((rows, next)) => Ok((
                    rows.iter()
                        .map(|(k, a)| (*k, a.clone()))
                        .collect::<Vec<_>>(),
                    next.clone(),
                )),
                Err(error) => Err(error.clone()),
            }
        };
        (fetch, cursors)
    }

    #[test]
    fn two_page_source_merges_all_and_dedupes_overlap() {
        let (a, b, c) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let pages = vec![
            Ok((vec![row(a), row(b)], Some("cursor-2".to_string()))),
            // `b` repeats across the page boundary and must not double-count.
            Ok((vec![row(b), row(c)], None)),
        ];
        let (fetch, cursors) = fake_source(pages);
        let collected =
            collect_gpa_v2_pages(0, Duration::ZERO, fetch).expect("exhausted scan is complete");
        assert!(collected.complete);
        assert_eq!(collected.pages, 2);
        assert_eq!(collected.duplicates_skipped, 1);
        assert_eq!(keys_of(&collected.accounts), vec![a, b, c]);
        assert_eq!(*cursors.borrow(), vec![None, Some("cursor-2".to_string())]);
    }

    #[test]
    fn unlimited_default_walks_past_the_old_400_page_cap() {
        // 401 one-row pages: the former hard-coded MAX_GPA_V2_PAGES=400
        // truncated exactly here. The default (0 = unlimited via
        // DISCOVERY_MAX_PAGES) must exhaust the cursor instead.
        let keys: Vec<Pubkey> = (0..401).map(|_| Pubkey::new_unique()).collect();
        let pages: Vec<Result<GpaV2Page, String>> = keys
            .iter()
            .enumerate()
            .map(|(index, key)| {
                let next = (index + 1 < keys.len()).then(|| format!("cursor-{index}"));
                Ok((vec![row(*key)], next))
            })
            .collect();
        let (fetch, _cursors) = fake_source(pages);
        let collected =
            collect_gpa_v2_pages(0, Duration::ZERO, fetch).expect("unlimited scan completes");
        assert!(collected.complete);
        assert_eq!(collected.pages, 401);
        assert_eq!(keys_of(&collected.accounts), keys);
    }

    #[test]
    fn mid_iteration_page_failure_is_incomplete_not_partial_success() {
        let pages = vec![
            Ok((
                vec![row(Pubkey::new_unique())],
                Some("cursor-2".to_string()),
            )),
            Err("provider exploded".to_string()),
        ];
        let (fetch, _cursors) = fake_source(pages);
        let error = collect_gpa_v2_pages(0, Duration::ZERO, fetch)
            .expect_err("a failed page must not yield a partial Ok");
        assert!(error.contains("page 2"), "error: {error}");
        assert!(
            error.contains("pagination_complete=false"),
            "error: {error}"
        );
        assert!(error.contains("provider exploded"), "error: {error}");
    }

    #[test]
    fn explicit_max_pages_cap_hit_is_incomplete_and_loud() {
        let pages = vec![
            Ok((
                vec![row(Pubkey::new_unique())],
                Some("cursor-2".to_string()),
            )),
            Ok((vec![row(Pubkey::new_unique())], None)),
        ];
        let (fetch, cursors) = fake_source(pages);
        let error = collect_gpa_v2_pages(1, Duration::ZERO, fetch)
            .expect_err("hitting DISCOVERY_MAX_PAGES must fail closed");
        assert!(error.contains("DISCOVERY_MAX_PAGES=1"), "error: {error}");
        assert!(
            error.contains("pagination_complete=false"),
            "error: {error}"
        );
        // The cap stops the walk before page 2 is ever requested.
        assert_eq!(cursors.borrow().len(), 1);
    }

    #[test]
    fn repeated_cursor_empty_page_and_no_progress_pages_are_incomplete() {
        let a = Pubkey::new_unique();
        // Repeated cursor: page 2 hands back the cursor it was called with.
        let (fetch, _) = fake_source(vec![
            Ok((vec![row(a)], Some("same".to_string()))),
            Ok((vec![row(Pubkey::new_unique())], Some("same".to_string()))),
        ]);
        let error = collect_gpa_v2_pages(0, Duration::ZERO, fetch).expect_err("repeated cursor");
        assert!(error.contains("repeated"), "error: {error}");
        assert!(
            error.contains("pagination_complete=false"),
            "error: {error}"
        );

        // Empty page that still carries a cursor is not exhaustion.
        let (fetch, _) = fake_source(vec![Ok((vec![], Some("cursor-2".to_string())))]);
        let error = collect_gpa_v2_pages(0, Duration::ZERO, fetch).expect_err("empty page");
        assert!(error.contains("empty page"), "error: {error}");
        assert!(
            error.contains("pagination_complete=false"),
            "error: {error}"
        );

        // A full page of already-seen rows with an advancing cursor makes
        // no progress and must not loop (or claim completeness).
        let (fetch, _) = fake_source(vec![
            Ok((vec![row(a)], Some("cursor-2".to_string()))),
            Ok((vec![row(a)], Some("cursor-3".to_string()))),
        ]);
        let error = collect_gpa_v2_pages(0, Duration::ZERO, fetch).expect_err("no progress");
        assert!(error.contains("no new accounts"), "error: {error}");
        assert!(
            error.contains("pagination_complete=false"),
            "error: {error}"
        );
    }

    #[test]
    fn max_pages_parser_defaults_to_unlimited() {
        assert_eq!(gpa_v2_max_pages_from_value(None), 0);
        assert_eq!(gpa_v2_max_pages_from_value(Some("0")), 0);
        assert_eq!(gpa_v2_max_pages_from_value(Some("3")), 3);
        assert_eq!(gpa_v2_max_pages_from_value(Some(" 7 ")), 7);
        assert_eq!(gpa_v2_max_pages_from_value(Some("invalid")), 0);
        assert_eq!(gpa_v2_max_pages_from_value(Some("")), 0);
    }

    #[test]
    fn dedupe_account_rows_keeps_first_occurrence_only() {
        let (a, b) = (Pubkey::new_unique(), Pubkey::new_unique());
        let deduped = dedupe_account_rows(vec![row(a), row(b), row(a), row(a), row(b)]);
        assert_eq!(keys_of(&deduped), vec![a, b]);
    }
}

#[cfg(test)]
mod pump_discovery_tests {
    use super::{
        build_pump_pool, discovery_snapshot, fetch_isolated_with_stats, pump_token_account_mint,
        select_pump_mint, validate_pump_curve, validate_targeted_inventory_cluster, FetchStats,
        ProgramScanFilter,
    };
    use arb_pump::{PumpFunAdapter, BONDING_CURVE_DISC, BONDING_CURVE_LEN};
    use arb_types::{AccountSnapshot, ProviderId};
    use solana_pubkey::Pubkey;
    use solana_sdk::account::Account;

    fn snapshot_with(key: Pubkey, data: Vec<u8>, owner: Pubkey) -> AccountSnapshot {
        discovery_snapshot(
            key,
            Account {
                lamports: 1,
                data,
                owner,
                executable: false,
                rent_epoch: 0,
            },
            &ProviderId::new("test"),
        )
    }

    fn fabricated_curve(adapter: &PumpFunAdapter, mint: &Pubkey) -> (Pubkey, AccountSnapshot) {
        let curve_key = adapter.curve_pda(mint);
        let mut data = vec![0u8; BONDING_CURVE_LEN];
        data[..8].copy_from_slice(&BONDING_CURVE_DISC);
        data[8..16].copy_from_slice(&1_000_000_000_000u64.to_le_bytes());
        data[16..24].copy_from_slice(&30_000_000_000u64.to_le_bytes());
        data[24..32].copy_from_slice(&123_456u64.to_le_bytes());
        data[40..48].copy_from_slice(&1_000_000_000_000_000u64.to_le_bytes());
        data[49..81].copy_from_slice(Pubkey::new_unique().as_ref());
        // quote_mint (83..115) left default: SOL-quoted per adapter policy.
        let account = Account {
            lamports: 1,
            data,
            owner: arb_pump::PUMP_PROGRAM_ID,
            executable: false,
            rent_epoch: 0,
        };
        (
            curve_key,
            discovery_snapshot(curve_key, account, &ProviderId::new("test")),
        )
    }

    #[test]
    fn valid_curve_row_becomes_pump_pool_with_correct_mints_and_venue() {
        let adapter = PumpFunAdapter::incomplete();
        let mint = Pubkey::new_unique();
        let (curve_key, snapshot) = fabricated_curve(&adapter, &mint);
        let curve = validate_pump_curve(&snapshot).expect("valid curve row");
        assert_eq!(curve.virtual_quote_reserves, 30_000_000_000);
        let pool = build_pump_pool(curve_key, &curve, mint, &adapter).expect("pool entry");
        assert_eq!(pool.key, curve_key);
        assert_eq!(pool.mint_x, mint);
        assert_eq!(pool.mint_y, arb_pump::WSOL_MINT);
        assert_eq!(pool.dex, "Pump");
        assert_eq!(pool.vault_x, Pubkey::default());
        assert_eq!(pool.vault_y, Pubkey::default());
        assert_eq!(pool.rank, 30_000_000_000);
    }

    #[test]
    fn wrong_discriminator_wrong_owner_and_short_rows_are_skipped() {
        let adapter = PumpFunAdapter::incomplete();
        let mint = Pubkey::new_unique();

        let (disc_key, valid) = fabricated_curve(&adapter, &mint);
        let mut bad_disc_data = valid.data.to_vec();
        bad_disc_data[0] = 0;
        let bad_disc = snapshot_with(disc_key, bad_disc_data, arb_pump::PUMP_PROGRAM_ID);
        assert_eq!(
            validate_pump_curve(&bad_disc).err(),
            Some("Pump: decode/owner")
        );

        let (_key, mut wrong_owner) = fabricated_curve(&adapter, &mint);
        wrong_owner.owner = Pubkey::new_unique();
        assert_eq!(
            validate_pump_curve(&wrong_owner).err(),
            Some("Pump: decode/owner")
        );

        let (key, short) = fabricated_curve(&adapter, &mint);
        let short_account = Account {
            lamports: 1,
            data: short.data.iter().take(100).copied().collect(),
            owner: arb_pump::PUMP_PROGRAM_ID,
            executable: false,
            rent_epoch: 0,
        };
        let short = discovery_snapshot(key, short_account, &ProviderId::new("test"));
        assert_eq!(
            validate_pump_curve(&short).err(),
            Some("Pump: decode/owner")
        );
    }

    #[test]
    fn complete_and_non_sol_quote_curves_are_skipped() {
        let adapter = PumpFunAdapter::incomplete();
        let mint = Pubkey::new_unique();

        let (complete_key, valid) = fabricated_curve(&adapter, &mint);
        let mut complete_data = valid.data.to_vec();
        complete_data[48] = 1;
        let complete = snapshot_with(complete_key, complete_data, arb_pump::PUMP_PROGRAM_ID);
        assert_eq!(validate_pump_curve(&complete).err(), Some("Pump: complete"));

        let (non_sol_key, valid) = fabricated_curve(&adapter, &mint);
        let mut non_sol_data = valid.data.to_vec();
        non_sol_data[83..115].copy_from_slice(Pubkey::new_unique().as_ref());
        let non_sol = snapshot_with(non_sol_key, non_sol_data, arb_pump::PUMP_PROGRAM_ID);
        assert_eq!(
            validate_pump_curve(&non_sol).err(),
            Some("Pump: non-SOL quote mint")
        );
    }

    #[test]
    fn pump_filter_matches_only_exact_curve_rows() {
        let adapter = PumpFunAdapter::incomplete();
        let mint = Pubkey::new_unique();
        let (_key, snapshot) = fabricated_curve(&adapter, &mint);
        let filter = ProgramScanFilter::pump_bonding_curve();
        assert!(filter.account_matches(&snapshot.data));
        assert!(!filter.account_matches(&snapshot.data[..BONDING_CURVE_LEN - 1]));
        let mut wrong_disc = snapshot.data.to_vec();
        wrong_disc[0] = 0;
        assert!(!filter.account_matches(&wrong_disc));
        let mut oversized = snapshot.data.to_vec();
        oversized.push(0);
        assert!(!filter.account_matches(&oversized));
    }

    #[test]
    fn token_account_candidate_requires_ata_and_curve_pda() {
        let adapter = PumpFunAdapter::incomplete();
        let mint = Pubkey::new_unique();
        let curve_key = adapter.curve_pda(&mint);
        let mut data = vec![0u8; 165];
        data[0..32].copy_from_slice(mint.as_ref());
        data[32..64].copy_from_slice(curve_key.as_ref());
        data[64..72].copy_from_slice(&123_456u64.to_le_bytes());
        data[108] = 1;
        let ata = arb_pump::associated_token_address(&curve_key, &spl_token::ID, &mint);
        assert_eq!(
            pump_token_account_mint(&curve_key, &spl_token::ID, &ata, &data, &adapter),
            Some((mint, 123_456))
        );
        // Right body, wrong account key (not the canonical ATA): reject.
        assert_eq!(
            pump_token_account_mint(
                &curve_key,
                &spl_token::ID,
                &Pubkey::new_unique(),
                &data,
                &adapter,
            ),
            None
        );
        // Owner field naming a different curve: reject.
        let mut wrong_owner = data.clone();
        wrong_owner[32..64].copy_from_slice(Pubkey::new_unique().as_ref());
        assert_eq!(
            pump_token_account_mint(&curve_key, &spl_token::ID, &ata, &wrong_owner, &adapter),
            None
        );
    }

    #[test]
    fn select_pump_mint_prefers_real_reserves_match_and_fails_closed_on_ambiguity() {
        let (a, b) = (Pubkey::new_unique(), Pubkey::new_unique());
        assert_eq!(select_pump_mint(&[(a, 1)], 999), Some(a));
        assert_eq!(select_pump_mint(&[], 0), None);
        assert_eq!(select_pump_mint(&[(a, 1), (b, 2)], 2), Some(b));
        assert_eq!(select_pump_mint(&[(a, 1), (b, 2)], 3), None);
    }

    #[test]
    fn build_pump_pool_rejects_mint_whose_pda_is_not_the_curve() {
        let adapter = PumpFunAdapter::incomplete();
        let mint = Pubkey::new_unique();
        let (curve_key, snapshot) = fabricated_curve(&adapter, &mint);
        let curve = validate_pump_curve(&snapshot).expect("valid curve row");
        assert_eq!(
            build_pump_pool(curve_key, &curve, Pubkey::new_unique(), &adapter).err(),
            Some("Pump: mint PDA mismatch")
        );
    }

    #[test]
    fn fetch_isolated_continues_without_a_failed_venue() {
        // One venue failing must yield zero rows + one recorded failure,
        // never abort the remaining discovery stages.
        let mut failures = Vec::new();
        let (rows, stats) = fetch_isolated_with_stats(
            "damm_v2_program_accounts",
            Err("provider quota exhausted".into()),
            &mut failures,
        );
        assert!(rows.is_empty());
        assert_eq!(stats, FetchStats::default());
        assert_eq!(failures.len(), 1);
        assert!(failures[0].starts_with("damm_v2_program_accounts:"));

        let key = Pubkey::new_unique();
        let account = solana_sdk::account::Account::default();
        let (rows, _stats) = fetch_isolated_with_stats(
            "dlmm_program_accounts",
            Ok((vec![(key, account)], FetchStats::default())),
            &mut failures,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(failures.len(), 1, "successful stages record no failure");
    }

    #[test]
    fn targeted_inventory_cluster_accepts_explicit_mainnet_tags_only() {
        let top_level = serde_json::json!({"cluster": "mainnet-beta"});
        let coverage = serde_json::json!({"coverage": {"cluster": "mainnet-beta"}});
        let devnet = serde_json::json!({"cluster": "devnet"});
        let untagged = serde_json::json!({"pools": [], "reserves": []});

        assert!(validate_targeted_inventory_cluster(&top_level).is_ok());
        assert!(validate_targeted_inventory_cluster(&coverage).is_ok());
        assert!(validate_targeted_inventory_cluster(&devnet).is_err());
        assert!(validate_targeted_inventory_cluster(&untagged).is_err());
    }
}
