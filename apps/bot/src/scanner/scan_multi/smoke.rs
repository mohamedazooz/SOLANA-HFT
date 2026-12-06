use super::*;

pub(super) fn run_devnet_smoke(
    rpc_urls: &[String],
    ws_urls: &[String],
    seconds: u64,
) -> Result<(), Box<dyn Error>> {
    let snapshot = fetch_snapshot_view(rpc_urls, &[CLOCK_SYSVAR_ID])?;
    let clock_account = snapshot
        .get(&CLOCK_SYSVAR_ID)
        .ok_or("Devnet getMultipleAccounts did not return the Clock sysvar")?;
    let snapshot_slot = clock_account.slot.0;

    let mut feed = SolanaWebSocketProvider::connect(ws_urls.to_vec())
        .map_err(|_| std::io::Error::other("could not connect to Devnet WebSocket"))?;
    feed.subscribe(&[CLOCK_SYSVAR_ID])?;

    let deadline = Instant::now() + Duration::from_secs(seconds);
    let min_notifications = std::env::var("SCAN_DEVNET_SMOKE_MIN_NOTIFICATIONS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(5)
        .clamp(2, 60);
    let mut notification_count = 0usize;
    let mut observed_slots = HashSet::new();
    while Instant::now() < deadline {
        if let Some(event) = feed.next_event(Duration::from_millis(500))? {
            match event {
                FeedEvent::Account(update) if update.pubkey == CLOCK_SYSVAR_ID => {
                    notification_count += 1;
                    observed_slots.insert(update.slot);
                    println!(
                        "{}",
                        serde_json::json!({
                            "event": "devnet_clock_account_notification",
                            "timestamp_unix_ns": now_unix_ns(),
                            "slot": update.slot,
                            "notification_count": notification_count
                        })
                    );
                }

                FeedEvent::Connected { provider } => {
                    eprintln!("Devnet WebSocket connected: {provider}");
                }
                FeedEvent::Disconnected { provider, reason } => {
                    return Err(
                        format!("Devnet WebSocket disconnected ({provider}): {reason}").into(),
                    );
                }
                _ => {}
            }
        }
    }

    if !feed.is_healthy()
        || notification_count < min_notifications
        || observed_slots.len() < min_notifications
    {
        return Err(format!(
            "Devnet WebSocket smoke failed: healthy={}, notifications={} (minimum={}), distinct_slots={} (minimum={})",
            feed.is_healthy(),
            notification_count,
            min_notifications,
            observed_slots.len(),
            min_notifications
        )
        .into());
    }
    println!(
        "{}",
        serde_json::json!({
            "event": "devnet_rpc_ws_smoke_passed",
            "rpc_snapshot": "passed",
            "snapshot_slot": snapshot_slot,
            "ws_account_notifications": notification_count,
            "distinct_notification_slots": observed_slots.len(),
            "minimum_notifications_required": min_notifications,
            "transaction_submitted": false
        })
    );
    Ok(())
}
