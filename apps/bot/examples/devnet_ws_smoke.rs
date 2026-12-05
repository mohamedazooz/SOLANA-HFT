use arb_ingestion::{DataFeedProvider, FeedEvent, SolanaWebSocketProvider};
use solana_sdk::pubkey::Pubkey;
use std::{
    env,
    error::Error,
    str::FromStr,
    time::{Duration, Instant},
};

fn main() -> Result<(), Box<dyn Error>> {
    let endpoint = env::var("DEVNET_WS_URL")?;
    let watch_seconds = env::var("DEVNET_SMOKE_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(20);
    let min_slot_updates = env::var("DEVNET_SMOKE_MIN_SLOT_UPDATES")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(2);
    let min_account_updates = env::var("DEVNET_SMOKE_MIN_ACCOUNT_UPDATES")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(1);

    let clock = Pubkey::from_str("SysvarC1ock11111111111111111111111111111111")?;
    let mut feed = SolanaWebSocketProvider::connect(vec![endpoint])?;
    feed.subscribe(&[clock])?;

    let deadline = Instant::now() + Duration::from_secs(watch_seconds);
    let mut connected = false;
    let mut slot_updates = 0u64;
    let mut account_updates = 0u64;
    let mut last_slot = 0u64;
    let mut last_account_slot = 0u64;

    while Instant::now() < deadline
        && (slot_updates < min_slot_updates || account_updates < min_account_updates)
    {
        if let Some(event) = feed.next_event(Duration::from_secs(3))? {
            match event {
                FeedEvent::Connected { provider } => {
                    connected = true;
                    println!("WS_CONNECTED provider={provider}");
                }
                FeedEvent::Slot { slot } => {
                    slot_updates += 1;
                    last_slot = slot;
                }
                FeedEvent::Account(update) => {
                    account_updates += 1;
                    last_account_slot = update.slot;
                }
                FeedEvent::AccountBatch(updates) => {
                    account_updates += updates.len() as u64;
                    if let Some(update) = updates.last() {
                        last_account_slot = update.slot;
                    }
                }
                FeedEvent::Disconnected { provider, reason } => {
                    return Err(
                        format!("Devnet WebSocket disconnected: {provider}: {reason}").into(),
                    );
                }
                FeedEvent::ProgramLogs { .. } => {
                    // Telemetry only; the smoke check requires slot and account
                    // traffic, not program log notifications.
                }
            }
        }
    }

    println!("DEVNET_WS_SMOKE connected={connected} slot_updates={slot_updates} account_updates={account_updates} last_slot={last_slot} last_account_slot={last_account_slot}");
    if !connected || slot_updates < min_slot_updates || account_updates < min_account_updates {
        return Err(
            "Devnet WebSocket smoke did not meet the configured notification thresholds".into(),
        );
    }
    Ok(())
}
