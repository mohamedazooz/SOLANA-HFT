use super::*;

pub(super) fn latency_percentile_us(samples: &[u64], percentile: usize) -> Option<u64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let index = (sorted.len() - 1) * percentile.min(100) / 100;
    sorted.get(index).copied()
}

pub(super) fn websocket_to_http(url: &str) -> Option<String> {
    if let Some(rest) = url.strip_prefix("wss://") {
        Some(format!("https://{rest}"))
    } else {
        url.strip_prefix("ws://")
            .map(|rest| format!("http://{rest}"))
    }
}

/// A WebSocket endpoint is not automatically a valid HTTP RPC provider.
/// Require an explicit opt-in before deriving HTTP URLs from WS feeds.
pub(super) fn ws_http_fallback_enabled_from_value(value: Option<&str>) -> bool {
    value.is_some_and(|raw| {
        ["1", "true", "yes", "on"]
            .iter()
            .any(|accepted| raw.trim().eq_ignore_ascii_case(accepted))
    })
}

pub(super) fn ws_http_fallback_enabled() -> bool {
    ws_http_fallback_enabled_from_value(
        std::env::var("SCAN_ALLOW_WS_HTTP_FALLBACKS")
            .ok()
            .as_deref(),
    )
}
pub(super) fn env_urls_or_default(primary: &str, fallbacks: &[&str], default: &str) -> Vec<String> {
    let mut urls = env_urls(primary, fallbacks).unwrap_or_default();
    if urls.is_empty() {
        urls.push(default.to_string());
    }
    urls
}

/// Quote-depth knobs shared with the bot. Defaults match `Config`: take 6,
/// max bin arrays 8, slot skew 2. The max is raised to the take so the adapter
/// constructor accepts the pair.
pub(super) fn execution_quote_depth() -> (u8, usize, u64) {
    let take = std::env::var("METEORA_QUOTE_BIN_ARRAYS_TAKE")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(6)
        .clamp(1, 255) as u8;
    let max_bins = std::env::var("MAX_BIN_ARRAYS_PER_SWAP")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(8)
        .max(usize::from(take));
    let slot_skew = std::env::var("MAX_SLOT_SKEW")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(2);
    (take, max_bins, slot_skew)
}

pub(super) fn configured_clmm_tick_arrays() -> usize {
    std::env::var("RAYDIUM_CLMM_TICK_ARRAYS_PER_QUOTE")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(8)
}

pub(super) fn env_urls(primary: &str, fallbacks: &[&str]) -> Result<Vec<String>, Box<dyn Error>> {
    let mut urls = Vec::new();
    if let Ok(value) = std::env::var(primary) {
        let value = value.trim().to_string();
        if !value.is_empty() {
            urls.push(value);
        }
    }
    for key in fallbacks {
        if let Ok(value) = std::env::var(key) {
            for url in value.split([',', ';']) {
                let url = url.trim();
                if !url.is_empty() && !urls.iter().any(|existing| existing == url) {
                    urls.push(url.to_string());
                }
            }
        }
    }
    if urls.is_empty() {
        return Err(format!("no endpoint configured in {primary} or fallback variables").into());
    }
    Ok(urls)
}

/// Sensitive-key blocklist unified with `apps/bot/scripts/scan_multi.ps1`
/// (`$blockedEnvKeyPattern`): wallet/signing/service secrets are never
/// imported into the read-only scanner process, whichever launcher is used.
/// RPC URLs (which embed read credentials) and provider `*_API_KEY` names do
/// not match and still load, preserving operator workflows. Matching is
/// case-insensitive: substring `PRIVATE|SECRET|SEED|MNEMONIC|KEYPAIR|DBI_`, or
/// prefix `TELEGRAM_|WALLET_|JWT_`, or exact `SENTINEL_WS_SECRET`.
/// (`DBI_` as a substring also covers `JITO_DBI_UUID`.)
pub(super) fn is_blocked_dotenv_key(key: &str) -> bool {
    let upper = key.trim().to_ascii_uppercase();
    upper.contains("PRIVATE")
        || upper.contains("SECRET")
        || upper.contains("SEED")
        || upper.contains("MNEMONIC")
        || upper.contains("KEYPAIR")
        || upper.contains("DBI_")
        || upper.starts_with("TELEGRAM_")
        || upper.starts_with("WALLET_")
        || upper.starts_with("JWT_")
        || upper == "SENTINEL_WS_SECRET"
}

pub(super) fn load_dotenv() -> Result<(), Box<dyn Error>> {
    let raw = match std::fs::read_to_string(".env") {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let raw = raw.trim_start_matches('\u{feff}');
    for line in raw.lines() {
        let line = line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, raw_value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || is_blocked_dotenv_key(key) || std::env::var_os(key).is_some() {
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
        std::env::set_var(key, value);
    }
    Ok(())
}

#[cfg(test)]
mod dotenv_blocklist_tests {
    use super::env_urls;

    #[test]
    fn mainnet_rpc_fallback_alias_is_included_and_deduplicated() {
        let keys = [
            "RPC_HTTP_URL",
            "RPC_HTTP_FALLBACK_URLS",
            "SOLANA_MAINNET_RPC_FALLBACK",
        ];
        let previous = keys.map(|key| (key, std::env::var_os(key)));
        for key in keys {
            std::env::remove_var(key);
        }
        std::env::set_var("RPC_HTTP_URL", "https://primary.example");
        std::env::set_var(
            "RPC_HTTP_FALLBACK_URLS",
            "https://alchemy.example,https://solami.example",
        );
        std::env::set_var("SOLANA_MAINNET_RPC_FALLBACK", "https://solami.example");

        let urls = env_urls(
            "RPC_HTTP_URL",
            &["RPC_HTTP_FALLBACK_URLS", "SOLANA_MAINNET_RPC_FALLBACK"],
        )
        .expect("configured mainnet providers");
        assert_eq!(
            urls,
            vec![
                "https://primary.example",
                "https://alchemy.example",
                "https://solami.example"
            ]
        );

        for (key, value) in previous {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }

    use super::is_blocked_dotenv_key;

    #[test]
    fn dotenv_blocklist_matches_scan_multi_ps1_sensitive_keys() {
        for blocked in [
            "SOLANA_PRIVATE_KEY",
            "EVM_PRIVATE_KEY",
            "OPERATOR_PRIVATE_KEY",
            "JWT_SECRET",
            "SENTINEL_WS_SECRET",
            "TELEGRAM_BOT_TOKEN",
            "WALLET_PUBKEY",
            "SIGNER_KEYPAIR_JSON",
            "DBI_UUID",
            "JITO_DBI_UUID",
            "SOME_SEED_PHRASE",
            "MNEMONIC_VALUE",
            "lowercase_private_key",
        ] {
            assert!(is_blocked_dotenv_key(blocked), "{blocked} must be blocked");
        }
        for allowed in [
            "RPC_HTTP_URL",
            "HELIUS_API_KEY",
            "WS_COMMITMENT",
            "SOLANA_CLUSTER",
            "APP_MODE",
            "SCAN_MAX_WS_ACCOUNT_SUBSCRIPTIONS",
        ] {
            assert!(!is_blocked_dotenv_key(allowed), "{allowed} must load");
        }
    }
}
