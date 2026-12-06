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
pub(super) fn env_urls_or_default(primary: &str, fallbacks: &[&str], default: &str) -> Vec<String> {
    let mut urls = env_urls(primary, fallbacks).unwrap_or_default();
    if urls.is_empty() {
        urls.push(default.to_string());
    }
    urls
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

pub(super) fn load_dotenv() -> Result<(), Box<dyn Error>> {
    let raw = match std::fs::read_to_string(".env") {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, raw_value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || std::env::var_os(key).is_some() {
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
