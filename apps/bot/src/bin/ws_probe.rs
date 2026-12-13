use arb_ingestion::{DataFeedProvider, FeedEvent, SolanaWebSocketProvider};
use solana_pubkey::Pubkey;
use std::{
    cmp::Reverse,
    collections::{BTreeSet, HashMap},
    env, fs,
    str::FromStr,
    time::{Duration, Instant},
};

/// Load the local operator .env without overriding explicitly exported variables.
/// This mirrors the bot's startup behavior and never logs endpoint values.
fn load_dotenv_file() -> Result<(), Box<dyn std::error::Error>> {
    let raw = match fs::read_to_string(".env") {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };

    let raw = raw.trim_start_matches('\u{feff}');
    for (index, line) in raw.lines().enumerate() {
        let line = line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let (key, raw_value) = line.split_once('=').ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(".env line {} is missing '='", index + 1),
            )
        })?;
        let key = key.trim();
        if key.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(".env line {} has an empty key", index + 1),
            )
            .into());
        }
        if env::var_os(key).is_some() {
            continue;
        }

        let value = raw_value.trim();
        let value = if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            value[1..value.len() - 1].to_string()
        } else {
            value
                .split_once(" #")
                .map(|(value, _)| value.trim_end().to_string())
                .unwrap_or_else(|| value.to_string())
        };
        env::set_var(key, value);
    }
    Ok(())
}

/// Keep the scanner's endpoint order and deduplicate repeated provider URLs.
fn parse_ws_endpoints(primary: Option<&str>, fallbacks: Option<&str>) -> Vec<String> {
    let mut endpoints = Vec::new();
    let mut seen = BTreeSet::new();

    if let Some(primary) = primary {
        let endpoint = primary.trim();
        if !endpoint.is_empty() && seen.insert(endpoint.to_string()) {
            endpoints.push(endpoint.to_string());
        }
    }

    if let Some(fallbacks) = fallbacks {
        for endpoint in fallbacks.split([',', ';']) {
            let endpoint = endpoint.trim();
            if !endpoint.is_empty() && seen.insert(endpoint.to_string()) {
                endpoints.push(endpoint.to_string());
            }
        }
    }

    endpoints
}

fn configured_ws_endpoints() -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let endpoints = parse_ws_endpoints(
        env::var("WS_URL").ok().as_deref(),
        env::var("WS_FALLBACK_URLS").ok().as_deref(),
    );
    if endpoints.is_empty() {
        return Err(
            "no WebSocket endpoint configured; set WS_URL or WS_FALLBACK_URLS in .env".into(),
        );
    }
    Ok(endpoints)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    load_dotenv_file()?;
    let endpoints = configured_ws_endpoints()?;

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

    let mut feed = SolanaWebSocketProvider::connect(endpoints)?;
    eprintln!(
        "probe connected; provider={}; subscribing to {} accounts; healthy={}",
        feed.describe(),
        accounts.len(),
        feed.is_healthy()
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
        accounts.len(),
        first_slot,
        feed.is_healthy()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_ws_endpoints;

    #[test]
    fn websocket_endpoint_list_preserves_order_and_deduplicates() {
        assert_eq!(
            parse_ws_endpoints(
                Some("  wss://primary.example  "),
                Some("wss://backup-a.example,wss://primary.example; wss://backup-b.example")
            ),
            vec![
                "wss://primary.example",
                "wss://backup-a.example",
                "wss://backup-b.example",
            ]
        );
    }

    #[test]
    fn websocket_endpoint_list_accepts_fallbacks_without_primary() {
        assert_eq!(
            parse_ws_endpoints(None, Some(" ; wss://backup.example, ")),
            vec!["wss://backup.example"]
        );
    }

    #[test]
    fn websocket_endpoint_list_ignores_empty_values() {
        assert!(parse_ws_endpoints(Some(" "), Some(" , ; ")).is_empty());
    }
}
