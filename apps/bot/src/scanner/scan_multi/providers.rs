//! Documented provider free-tier quotas and quota-weighted endpoint rotation.
//!
//! Quota values come from the typed capability registry in
//! `arb_provider::capabilities`, which is transcribed from official provider
//! documentation (sources in docs/PROVIDER_RATE_LIMITS.md). This module no
//! longer duplicates that table. Unknown hosts fall back to a conservative
//! default weight so unverified endpoints never get oversized allocations.
//! `PROVIDER_WEIGHT_OVERRIDES` ("host-substring=weight", comma separated)
//! lets operators correct stale documented numbers without code changes;
//! overrides apply only to positive integer weights.
//!
//! `WeightedRotation` only assigns WebSocket shards to endpoints; it is not a
//! quota manager. Proactive request quota management lives in
//! `arb_provider::quota::QuotaManager`.

use arb_provider::capabilities::{capabilities_for_url, QuotaValue};

pub(super) const DEFAULT_ENDPOINT_WEIGHT: u64 = 10;

pub(super) struct ProviderQuota {
    pub req_per_sec: u64,
    pub monthly_units: &'static str,
    pub ws_connections: Option<u64>,
    pub source: &'static str,
}

pub(super) fn documented_quota(url: &str) -> Option<ProviderQuota> {
    let caps = capabilities_for_url(url)?;
    // A verified provider without a documented request rate is reported as
    // unverified rather than inventing a numerical limit.
    let QuotaValue::Known(req_per_sec) = caps.limits.requests_per_sec else {
        return None;
    };
    let ws_connections = match caps.limits.concurrent_connections {
        QuotaValue::Known(connections) => Some(connections),
        _ => None,
    };
    Some(ProviderQuota {
        req_per_sec,
        monthly_units: caps.limits.monthly_documented.unwrap_or("not documented"),
        ws_connections,
        source: caps.limits.source,
    })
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
