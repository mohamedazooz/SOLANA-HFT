//! Devnet WebSocket-triggered Raydium quote re-evaluation smoke test.
//! Each notification triggers a fresh coherent HTTP snapshot and a Rust CLMM quote.
use arb_ingestion::{DataFeedProvider, FeedEvent, SolanaWebSocketProvider};
use arb_protocol_interface::DexAdapter;
use arb_raydium::RaydiumClmmAdapter;
use arb_types::{
    now_unix_ns, AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY,
    WriteVersion,
};
use solana_client::rpc_client::RpcClient;
use solana_pubkey::Pubkey;
use solana_sdk::{commitment_config::CommitmentConfig, sysvar::clock::ID as CLOCK_SYSVAR_ID};
use std::{
    collections::HashMap,
    env,
    error::Error,
    str::FromStr,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const PROGRAM: &str = "DRayAUgENGQBKVaX8owNhgzkEDyoHTGVEGHVJT1E9pfH";
const DEFAULT_POOL: &str = "5TWCQFnBzRm4qkSScLqBP3VhoZ6TdzFAKBpmsbaqgSjB";

fn read_i64(data: &[u8], offset: usize) -> Result<i64, Box<dyn Error>> {
    Ok(i64::from_le_bytes(
        data.get(offset..offset + 8)
            .ok_or("short Clock data")?
            .try_into()?,
    ))
}

fn fetch_view(rpc: &RpcClient, keys: &[Pubkey]) -> Result<SnapshotView, Box<dyn Error>> {
    let mut unique = keys.to_vec();
    unique.push(CLOCK_SYSVAR_ID);
    unique.sort();
    unique.dedup();
    if unique.len() > 100 {
        return Err(format!(
            "WS requote snapshot has {} accounts; max single coherent batch is 100",
            unique.len()
        )
        .into());
    }
    let received = now_unix_ns();
    let response =
        rpc.get_multiple_accounts_with_commitment(&unique, CommitmentConfig::confirmed())?;
    let slot = Slot(response.context.slot);
    let mut entries = HashMap::new();
    let mut clock_data = None;
    for (key, account) in unique.iter().zip(response.value) {
        let Some(account) = account else { continue };
        if *key == CLOCK_SYSVAR_ID {
            clock_data = Some(account.data.clone());
        }
        entries.insert(
            *key,
            AccountSnapshot {
                pubkey: *key,
                owner: account.owner,
                data: Arc::from(account.data.as_slice()),
                slot,
                write_version: WriteVersion(0),
                provider: ProviderId::new("devnet-ws-requote"),
                received_at_ns: received,
            },
        );
    }
    let data = clock_data.ok_or("Clock sysvar missing")?;
    let view = SnapshotView::new(
        ClockContext {
            slot,
            epoch: u64::try_from(read_i64(&data, 16)?)?,
            unix_timestamp: read_i64(&data, 32)?,
        },
        entries,
    );
    view.coherent(0)?;
    Ok(view)
}

fn quote_from_fresh_snapshot(
    rpc: &RpcClient,
    adapter: &RaydiumClmmAdapter,
    pool: &Pubkey,
    min_context_slot: u64,
) -> Result<(SnapshotView, u64, arb_protocol_interface::ProtocolQuote), Box<dyn Error>> {
    let bootstrap = fetch_view(rpc, &[*pool])?;
    let pair = adapter.pool_mints(pool, &bootstrap)?;
    let direction = SwapForY::X_TO_Y;
    let mut keys = vec![*pool, pair.x, pair.y];
    let discovered = adapter.discover_account_keys(pool, &bootstrap, direction)?;
    keys.extend(discovered.required);
    keys.extend(discovered.optional);
    keys.sort();
    keys.dedup();

    let first = fetch_view(rpc, &keys)?;
    let discovered = adapter.discover_account_keys(pool, &first, direction)?;
    keys.extend(discovered.required);
    keys.extend(discovered.optional);
    keys.sort();
    keys.dedup();

    let view = fetch_view(rpc, &keys)?;
    if view.clock.slot.0 < min_context_slot {
        return Err(format!(
            "HTTP snapshot slot {} is behind WebSocket event slot {}",
            view.clock.slot.0, min_context_slot
        )
        .into());
    }
    let final_keys = adapter.discover_account_keys(pool, &view, SwapForY::X_TO_Y)?;
    for key in final_keys.required {
        view.require(&key)?;
    }
    let decimals = *view
        .get(&pair.x)
        .ok_or("input mint X missing from snapshot")?
        .data
        .get(44)
        .ok_or("input mint layout short")?;
    let base = 10u64
        .checked_pow(u32::from(decimals))
        .ok_or("mint decimal overflow")?;
    let amount_in = (base / 1_000).max(1);
    let quote = adapter.quote_exact_in(pool, &view, amount_in, direction)?;
    Ok((view, amount_in, quote))
}

fn main() -> Result<(), Box<dyn Error>> {
    let http =
        env::var("DEVNET_RPC_HTTP_URL").unwrap_or_else(|_| "https://api.devnet.solana.com".into());
    let ws = env::var("DEVNET_WS_URL")?;
    let pool =
        Pubkey::from_str(&env::var("RAYDIUM_WS_POOL").unwrap_or_else(|_| DEFAULT_POOL.into()))?;
    let watch_seconds = env::var("RAYDIUM_WS_REQUOTE_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(30);
    let min_updates = env::var("RAYDIUM_WS_REQUOTE_MIN_UPDATES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(3);

    let rpc = RpcClient::new_with_timeout_and_commitment(
        http,
        Duration::from_secs(30),
        CommitmentConfig::confirmed(),
    );
    let program_id = Pubkey::from_str(PROGRAM)?;
    let adapter = RaydiumClmmAdapter::new(program_id, 8, 0)?;
    let mut feed = SolanaWebSocketProvider::connect(vec![ws])?;
    feed.subscribe(&[CLOCK_SYSVAR_ID, pool])?;

    let (initial_view, initial_amount, initial_quote) =
        quote_from_fresh_snapshot(&rpc, &adapter, &pool, 0)?;
    println!(
        "INITIAL_QUOTE slot={} amount_in={} amount_out={} fee={} impact_bps={:?} next_tick={:?}",
        initial_view.clock.slot.0,
        initial_amount,
        initial_quote.amount_out,
        initial_quote.fee.saturating_add(initial_quote.protocol_fee),
        initial_quote.price_impact_bps,
        initial_quote.next_initialized_tick,
    );

    let deadline = Instant::now() + Duration::from_secs(watch_seconds);
    let mut connected = false;
    let mut account_updates = 0u64;
    let mut re_quotes = 0u64;
    let mut changed_quotes = 0u64;
    let mut last_slot = initial_view.clock.slot.0;
    let mut last_event_slot = initial_view.clock.slot.0;
    let mut last_signature = (
        initial_quote.amount_out,
        initial_quote.fee,
        initial_quote.protocol_fee,
        initial_quote.next_initialized_tick,
    );

    while Instant::now() < deadline && re_quotes < min_updates {
        let Some(event) = feed.next_event(Duration::from_secs(5))? else {
            continue;
        };
        let (event_slot, event_count) = match event {
            FeedEvent::Connected { provider } => {
                connected = true;
                println!("WS_CONNECTED provider={provider}");
                continue;
            }
            FeedEvent::Slot { .. } | FeedEvent::ProgramLogs { .. } => continue,
            FeedEvent::Account(update) => (update.slot, 1u64),
            FeedEvent::AccountBatch(updates) => {
                if updates.is_empty() {
                    continue;
                }
                (
                    updates
                        .iter()
                        .map(|item| item.slot)
                        .max()
                        .unwrap_or(last_event_slot),
                    updates.len() as u64,
                )
            }
            FeedEvent::Disconnected { provider, reason } => {
                return Err(format!("WebSocket disconnected: {provider}: {reason}").into());
            }
        };
        // Ignore accountSubscribe initial-state notifications; only process a
        // strictly newer account update received after the initial quote.
        if event_slot <= last_event_slot {
            continue;
        }
        last_event_slot = event_slot;
        account_updates += event_count;

        // A notification is only a trigger. Re-read the entire account set in one
        // getMultipleAccounts response and reject if HTTP has not reached its slot.
        let (view, amount_in, quote) = {
            let mut result = None;
            let mut last_error = None;
            for _ in 0..4 {
                match quote_from_fresh_snapshot(&rpc, &adapter, &pool, event_slot) {
                    Ok(value) => {
                        result = Some(value);
                        break;
                    }
                    Err(error) => {
                        last_error = Some(error.to_string());
                        thread::sleep(Duration::from_millis(350));
                    }
                }
            }
            result.ok_or_else(|| last_error.unwrap_or_else(|| "quote refresh failed".into()))?
        };
        let signature = (
            quote.amount_out,
            quote.fee,
            quote.protocol_fee,
            quote.next_initialized_tick,
        );
        let quote_changed = signature != last_signature;
        if quote_changed {
            changed_quotes += 1;
        }
        last_signature = signature;
        re_quotes += 1;
        last_slot = view.clock.slot.0;
        println!(
            "WS_REQUOTE event_slot={} snapshot_slot={} amount_in={} amount_out={} fee={} impact_bps={:?} next_tick={:?} quote_changed={}",
            event_slot,
            view.clock.slot.0,
            amount_in,
            quote.amount_out,
            quote.fee.saturating_add(quote.protocol_fee),
            quote.price_impact_bps,
            quote.next_initialized_tick,
            quote_changed,
        );
    }

    println!(
        "WS_REQUOTE_SUMMARY connected={} account_updates={} requotes={} changed_quotes={} last_snapshot_slot={}",
        connected, account_updates, re_quotes, changed_quotes, last_slot
    );
    if !connected || account_updates == 0 || re_quotes < min_updates {
        return Err("WebSocket-triggered quote re-evaluation did not meet thresholds".into());
    }
    Ok(())
}
