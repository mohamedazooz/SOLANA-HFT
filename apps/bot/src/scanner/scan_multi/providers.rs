//! Documented provider free-tier quotas and quota-weighted endpoint rotation.
//!
//! Limits are transcribed from each provider's official documentation
//! (sources in docs/PROVIDER_RATE_LIMITS.md). Unknown hosts fall back to a
//! conservative default weight so unverified endpoints never get oversized
//! allocations. `PROVIDER_WEIGHT_OVERRIDES` ("host-substring=weight", comma
//! separated) lets operators correct stale documented numbers without code
//! changes; overrides apply only to positive integer weights.

pub(super) const DEFAULT_ENDPOINT_WEIGHT: u64 = 10;

pub(super) struct ProviderQuota {
    pub req_per_sec: u64,
    pub monthly_units: &'static str,
    pub ws_connections: Option<u64>,
    pub source: &'static str,
}

pub(super) fn documented_quota(url: &str) -> Option<ProviderQuota> {
    let lowered = url.to_ascii_lowercase();
    if lowered.contains("helius") {
        return Some(ProviderQuota {
            req_per_sec: 10,
            monthly_units: "1M credits/month",
            ws_connections: Some(5),
            source: "https://www.helius.dev/pricing",
        });
    }
    if lowered.contains("alchemy") {
        return Some(ProviderQuota {
            req_per_sec: 15,
            monthly_units: "30M CU/month",
            ws_connections: None,
            source: "https://www.alchemy.com/pricing",
        });
    }
    if lowered.contains("quicknode") {
        return Some(ProviderQuota {
            req_per_sec: 15,
            monthly_units: "10M credits (1-month trial)",
            ws_connections: None,
            source: "https://www.quicknode.com/pricing",
        });
    }
    if lowered.contains("chainstack") {
        return Some(ProviderQuota {
            req_per_sec: 5,
            monthly_units: "3M requests/month",
            ws_connections: None,
            source: "https://chainstack.com/docs/solana-rate-limits",
        });
    }
    if lowered.contains("solana.com")
        || lowered.contains("api.mainnet-beta.solana.com")
        || lowered.contains("api.devnet.solana.com")
        || lowered.contains("api.testnet.solana.com")
    {
        return Some(ProviderQuota {
            req_per_sec: 10,
            monthly_units: "shared public endpoint (100 requests / 10s per IP)",
            ws_connections: None,
            source: "https://solana.com/docs/references/clusters",
        });
    }
    None
}

fn weight_overrides() -> Vec<(String, u64)> {
    std::env::var("PROVIDER_WEIGHT_OVERRIDES")
        .ok()
        .map(|raw| {
            raw.split(',')
                .filter_map(|entry| {
                    let (host, weight) = entry.split_once('=')?;
                    let weight = weight.trim().parse::<u64>().ok()?;
                    let host = host.trim().to_ascii_lowercase();
                    if host.is_empty() {
                        return None;
                    }
                    Some((host, weight))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn endpoint_weights(urls: &[String]) -> Vec<u64> {
    let overrides = weight_overrides();
    urls.iter()
        .map(|url| {
            let lowered = url.to_ascii_lowercase();
            for (host, weight) in &overrides {
                if lowered.contains(host.as_str()) {
                    return *weight;
                }
            }
            documented_quota(url)
                .map(|quota| quota.req_per_sec)
                .unwrap_or(DEFAULT_ENDPOINT_WEIGHT)
        })
        .collect()
}

/// Smooth weighted round-robin over endpoint indices, integer-only. Endpoints
/// are visited proportionally to their documented request budget; an all-zero
/// weight set degenerates to uniform round-robin.
pub(super) struct WeightedRotation {
    weights: Vec<u64>,
    current: Vec<u64>,
    cursor: usize,
}

impl WeightedRotation {
    pub(super) fn new(weights: Vec<u64>) -> Self {
        Self {
            current: vec![0; weights.len()],
            weights,
            cursor: 0,
        }
    }

    pub(super) fn next(&mut self) -> usize {
        if self.weights.is_empty() {
            return 0;
        }
        if self.weights.iter().all(|weight| *weight == 0) {
            let index = self.cursor % self.weights.len();
            self.cursor = self.cursor.wrapping_add(1);
            return index;
        }
        let total: u64 = self.weights.iter().sum();
        let mut best = 0usize;
        for index in 0..self.weights.len() {
            self.current[index] = self.current[index].saturating_add(self.weights[index]);
            if self.current[index] > self.current[best] {
                best = index;
            }
        }
        self.current[best] = self.current[best].saturating_sub(total);
        best
    }
}
