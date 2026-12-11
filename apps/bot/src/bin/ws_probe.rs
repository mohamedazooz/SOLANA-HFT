use arb_ingestion::{DataFeedProvider, FeedEvent, SolanaWebSocketProvider};
use solana_pubkey::Pubkey;
use std::{
    cmp::Reverse,
    collections::HashMap,
    env, fs,
    str::FromStr,
    time::{Duration, Instant},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = env::var("WS_URL")?;
    let accounts = if let Ok(path) = env::var("WS_PROBE_KEYS_FILE") {
        let raw = fs::read_to_string(path)?;
        let keys: Vec<String> = serde_json::from_str(&raw)?;
        keys.iter()
            .map(|key| Pubkey::from_str(key))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        vec![
            Pubkey::from_str("BGm1tav58oGcsQJehL9WXBFXF7D27vZsKefj4xJKD5Y")?,
            Pubkey::from_str("D6q6wuQSrifJKZYpR1M8R4YawnLDtDsMmWM1NbBmgJ59")?,
        ]
    };
    let mut feed = SolanaWebSocketProvider::connect(vec![endpoint])?;
    eprintln!(
        "probe connected; subscribing to {} accounts",
        accounts.len()
    );
    feed.subscribe(&accounts)?;
    eprintln!(
        "probe subscription acknowledgements received; healthy={}",
        feed.is_healthy()
    );
    let watch_seconds = env::var("WS_PROBE_SECONDS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(15)
        .clamp(5, 120);
    let started = Instant::now();
    let mut slots = 0u64;
    let mut first_slot = None::<u64>;
    let mut last_slot = 0u64;
    let mut account_updates = 0u64;
    let mut account_update_counts = HashMap::<String, u64>::new();
    let mut disconnects = 0u64;
    let mut reconnects = 0u64;
    while started.elapsed() < Duration::from_secs(watch_seconds) {
        match feed.next_event(Duration::from_millis(500))? {
            Some(FeedEvent::Slot { slot }) => {
                slots += 1;
                first_slot.get_or_insert(slot);
                last_slot = last_slot.max(slot);
            }
            Some(FeedEvent::Account(update)) => {
                account_updates += 1;
                *account_update_counts
                    .entry(update.pubkey.to_string())
                    .or_default() += 1;
                first_slot.get_or_insert(update.slot);
                last_slot = last_slot.max(update.slot);
            }
            Some(FeedEvent::AccountBatch(updates)) => {
                for update in updates {
                    account_updates += 1;
                    *account_update_counts
                        .entry(update.pubkey.to_string())
                        .or_default() += 1;
                    first_slot.get_or_insert(update.slot);
                    last_slot = last_slot.max(update.slot);
                }
            }
            Some(FeedEvent::Disconnected { provider, reason }) => {
                disconnects += 1;
                eprintln!("DISCONNECTED provider={provider} reason={reason}");
            }
            Some(FeedEvent::Connected { provider }) => {
                reconnects += 1;
                eprintln!("CONNECTED provider={provider}");
            }
            Some(_) | None => {}
        }
    }
    let mut changed_accounts = account_update_counts.into_iter().collect::<Vec<_>>();
    changed_accounts.sort_unstable_by_key(|account| Reverse(account.1));
    println!(
        "PROBE watch_seconds={watch_seconds} subscribed_accounts={} slots={slots} first_slot={:?} last_slot={last_slot} account_updates={account_updates} changed_accounts={changed_accounts:?} disconnects={disconnects} reconnects={reconnects} healthy={}",
        accounts.len(), first_slot, feed.is_healthy()
    );
    Ok(())
}
