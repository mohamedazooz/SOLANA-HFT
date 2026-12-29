//! Typed, evidence-based provider capability registry.
//!
//! Every value is transcribed from `docs/PROVIDER_RATE_LIMITS.md`, which
//! records official provider documentation. Anything the documentation does
//! not state is `Unknown`: WebSocket availability is never inferred from HTTP
//! availability, Yellowstone compatibility is never assumed from a standard
//! WebSocket, and unknown quota is never treated as unlimited.
//!
//! Runtime health (cooldowns, failures) is tracked separately in
//! `rpc_transport` and `quota`; this registry describes static, documented
//! capabilities only.

/// Tri-state support level. `Unknown` must fail conservative at the call
/// site; it is not evidence of support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    /// Documentation explicitly states the feature is available.
    Supported,
    /// Documentation explicitly states the feature is unavailable.
    Unsupported,
    /// Documentation does not state support either way; callers must fail
    /// conservative and never infer support from it.
    Unknown,
}

/// Documented quota value. `Unknown` and `Unlimited` are distinct: only an
/// explicitly documented unmetered allowance is `Unlimited`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaValue {
    /// Documented numeric limit, in the units this field describes
    /// (requests/second, connections, or the provider's documented quota unit).
    Known(u64),
    /// No documented value; never treated as unlimited.
    Unknown,
    /// Explicitly documented as unmetered.
    Unlimited,
}

/// Documented free-tier limits for one provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderLimits {
    /// Sustained request rate in requests/second.
    pub requests_per_sec: QuotaValue,
    /// Concurrent WebSocket connections.
    pub concurrent_connections: QuotaValue,
    /// Documented monthly allowance exactly as stated by the provider
    /// (credits, CU, or requests — units differ per provider).
    pub monthly_documented: Option<&'static str>,
    /// Explicitly documented as unmetered (distinct from unknown).
    pub monthly_unmetered: bool,
    /// Official documentation source URL.
    pub source: &'static str,
}

/// Static documented capabilities of one provider's free tier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCapabilities {
    /// Documented HTTP JSON-RPC availability.
    pub http_rpc: Support,
    /// Documented WebSocket availability; never inferred from `http_rpc`.
    pub websocket: Support,
    /// Documented `sendTransaction` availability.
    pub transaction_submission: Support,
    /// `getMultipleAccounts` batch account retrieval.
    pub batch_account_retrieval: Support,
    /// Standard WebSocket `programSubscribe`. This is NOT Yellowstone gRPC.
    pub program_notifications: Support,
    /// Yellowstone/Geyser gRPC on the free tier (LaserStream and equivalents
    /// are paid add-ons for every provider in the verified table).
    pub yellowstone_grpc_free_tier: Support,
    /// Documented method-specific rate limits, e.g. Helius
    /// `getProgramAccounts` at 5 req/s (10 credits each).
    pub method_requests_per_sec: &'static [(&'static str, u64)],
    /// Documented free-tier rate and quota limits for this provider.
    pub limits: ProviderLimits,
    /// True when the record comes from unverified or third-party sources and
    /// must be treated as an assumption.
    pub is_assumption: bool,
}

impl ProviderCapabilities {
    /// Resolves the documented support level for an RPC method. Standard
    /// read methods follow `http_rpc`; submission and batch retrieval follow
    /// their dedicated fields; anything else is `Unknown`.
    pub fn supports_method(&self, method: &str) -> Support {
        match method {
            "sendTransaction" => self.transaction_submission,
            "getMultipleAccounts" => self.batch_account_retrieval,
            // Standard Solana RPC read methods are part of the HTTP RPC
            // interface itself.
            "getAccountInfo"
            | "getBlockHeight"
            | "getLatestBlockhash"
            | "getSlot"
            | "getRecentPrioritizationFees"
            | "getHealth"
            | "getVersion" => self.http_rpc,
            _ => Support::Unknown,
        }
    }

    /// Documented per-method rate override, if any. The `"*"` entry applies
    /// to every method without a more specific override (e.g. the Solana
    /// public endpoint's per-method limit).
    pub fn method_rate(&self, method: &str) -> Option<u64> {
        self.method_requests_per_sec
            .iter()
            .find_map(|(name, rate)| (*name == method).then_some(*rate))
            .or_else(|| {
                self.method_requests_per_sec
                    .iter()
                    .find_map(|(name, rate)| (*name == "*").then_some(*rate))
            })
    }
}

const HELIUS_SOURCE: &str = "https://www.helius.dev/docs/billing/rate-limits";
const ALCHEMY_SOURCE: &str = "https://www.alchemy.com/docs/reference/throughput";
const QUICKNODE_SOURCE: &str = "https://www.quicknode.com/pricing";
const CHAINSTACK_SOURCE: &str = "https://chainstack.com/learn/compare/free-solana-rpc/";
const SOLANA_PUBLIC_SOURCE: &str = "https://solana.com/docs/references/clusters";

/// True when `url` is a WebSocket-only / streaming endpoint (for example
/// `wss://solana-mainnet-fra.streaming.alchemy.com` or `ws.*` / `wss.*` hosts)
/// that must never be used as an HTTP JSON-RPC fallback.
pub fn is_ws_only_endpoint(url: &str) -> bool {
    let trimmed = url.trim();
    let without_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let host_port = without_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let authority_host = host_port.rsplit('@').next().unwrap_or(host_port);
    let host = authority_host
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host.starts_with("ws.")
        || host.starts_with("wss.")
        || host.ends_with(".streaming.alchemy.com")
        || host == "streaming.alchemy.com"
}

/// Returns the verified capability record for a provider URL, or `None` when
/// the host is not in the verified table. Callers must then apply the
/// conservative assumption policy from `quota::QuotaPolicy::unknown()`.
pub fn capabilities_for_url(url: &str) -> Option<ProviderCapabilities> {
    let lowered = url.to_ascii_lowercase();
    if lowered.contains("streaming.alchemy.com") {
        return Some(ProviderCapabilities {
            http_rpc: Support::Unsupported,
            websocket: Support::Supported,
            transaction_submission: Support::Unsupported,
            batch_account_retrieval: Support::Unsupported,
            program_notifications: Support::Unknown,
            yellowstone_grpc_free_tier: Support::Unsupported,
            method_requests_per_sec: &[],
            limits: ProviderLimits {
                requests_per_sec: QuotaValue::Known(15),
                concurrent_connections: QuotaValue::Unknown,
                monthly_documented: Some("30M CU/month"),
                monthly_unmetered: false,
                source: ALCHEMY_SOURCE,
            },
            is_assumption: false,
        });
    }
    if lowered.contains("helius") {
        return Some(ProviderCapabilities {
            http_rpc: Support::Supported,
            websocket: Support::Supported,
            transaction_submission: Support::Supported, // doc: 1 sendTransaction/s
            batch_account_retrieval: Support::Unknown,
            program_notifications: Support::Unknown,
            yellowstone_grpc_free_tier: Support::Unsupported, // LaserStream is paid
            method_requests_per_sec: &[("getProgramAccounts", 5)],
            limits: ProviderLimits {
                requests_per_sec: QuotaValue::Known(10),
                concurrent_connections: QuotaValue::Known(5),
                monthly_documented: Some("1M credits/month"),
                monthly_unmetered: false,
                source: HELIUS_SOURCE,
            },
            is_assumption: false,
        });
    }
    if lowered.contains("alchemy") {
        return Some(ProviderCapabilities {
            http_rpc: Support::Supported,
            websocket: Support::Supported, // doc: included
            transaction_submission: Support::Unknown,
            batch_account_retrieval: Support::Unknown,
            program_notifications: Support::Unknown,
            yellowstone_grpc_free_tier: Support::Unsupported, // paid add-on
            method_requests_per_sec: &[],
            limits: ProviderLimits {
                requests_per_sec: QuotaValue::Known(15), // doc: 300 CU/s ~ 15 req/s
                concurrent_connections: QuotaValue::Unknown,
                monthly_documented: Some("30M CU/month"),
                monthly_unmetered: false,
                source: ALCHEMY_SOURCE,
            },
            is_assumption: false,
        });
    }
    if lowered.contains("quicknode") {
        return Some(ProviderCapabilities {
            http_rpc: Support::Supported,
            websocket: Support::Supported, // doc: included
            transaction_submission: Support::Unknown,
            batch_account_retrieval: Support::Unknown,
            program_notifications: Support::Unknown,
            yellowstone_grpc_free_tier: Support::Unsupported, // from Scale plan
            method_requests_per_sec: &[],
            limits: ProviderLimits {
                requests_per_sec: QuotaValue::Known(15),
                concurrent_connections: QuotaValue::Unknown,
                monthly_documented: Some("10M credits (1-month trial)"),
                monthly_unmetered: false,
                source: QUICKNODE_SOURCE,
            },
            is_assumption: false,
        });
    }
    if lowered.contains("chainstack") {
        return Some(ProviderCapabilities {
            http_rpc: Support::Supported,
            websocket: Support::Supported, // doc: included
            transaction_submission: Support::Unknown,
            batch_account_retrieval: Support::Unknown,
            program_notifications: Support::Unknown,
            yellowstone_grpc_free_tier: Support::Unsupported, // paid add-on
            method_requests_per_sec: &[],
            limits: ProviderLimits {
                requests_per_sec: QuotaValue::Known(5), // doc: Solana mainnet Developer plan
                concurrent_connections: QuotaValue::Unknown,
                monthly_documented: Some("3M requests/month"),
                monthly_unmetered: false,
                source: CHAINSTACK_SOURCE,
            },
            is_assumption: false,
        });
    }
    if lowered.contains("solana.com") {
        return Some(ProviderCapabilities {
            http_rpc: Support::Supported,
            websocket: Support::Supported, // doc: rate-limited
            transaction_submission: Support::Unknown,
            batch_account_retrieval: Support::Unknown,
            program_notifications: Support::Unknown,
            yellowstone_grpc_free_tier: Support::Unsupported, // doc: none
            method_requests_per_sec: &[("*", 4)],             // doc: 40 per 10s per single method
            limits: ProviderLimits {
                requests_per_sec: QuotaValue::Known(10), // doc: 100 requests / 10s per IP
                concurrent_connections: QuotaValue::Known(40),
                monthly_documented: Some("unmetered, no SLA"),
                monthly_unmetered: true,
                source: SOLANA_PUBLIC_SOURCE,
            },
            is_assumption: false,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_providers_match_the_documented_table() {
        let helius = capabilities_for_url("https://mainnet.helius-rpc.com/?api-key=x").unwrap();
        assert!(!helius.is_assumption);
        assert_eq!(helius.limits.requests_per_sec, QuotaValue::Known(10));
        assert_eq!(helius.limits.concurrent_connections, QuotaValue::Known(5));
        assert_eq!(helius.websocket, Support::Supported);
        assert_eq!(helius.yellowstone_grpc_free_tier, Support::Unsupported);
        assert_eq!(helius.method_rate("getProgramAccounts"), Some(5));

        let alchemy = capabilities_for_url("https://solana-mainnet.g.alchemy.com/v2/key").unwrap();
        assert_eq!(alchemy.limits.requests_per_sec, QuotaValue::Known(15));
        assert_eq!(alchemy.websocket, Support::Supported);

        let quicknode = capabilities_for_url("https://solana-mainnet.g.quicknode.com/").unwrap();
        assert_eq!(quicknode.limits.requests_per_sec, QuotaValue::Known(15));

        let chainstack = capabilities_for_url("https://solana.mainnet.chainstack.com/").unwrap();
        assert_eq!(chainstack.limits.requests_per_sec, QuotaValue::Known(5));

        let public = capabilities_for_url("https://api.mainnet-beta.solana.com").unwrap();
        assert_eq!(public.limits.requests_per_sec, QuotaValue::Known(10));
        assert_eq!(public.limits.concurrent_connections, QuotaValue::Known(40));
        assert!(public.limits.monthly_unmetered);
        assert_eq!(public.method_rate("getAccountInfo"), Some(4));
    }

    #[test]
    fn unknown_hosts_are_not_invented() {
        assert!(capabilities_for_url("https://rpc.example-node.io").is_none());
    }

    #[test]
    fn websocket_is_never_inferred_from_http() {
        // Every verified entry states WebSocket support explicitly in the
        // source table; unknown hosts yield no record at all rather than a
        // guessed one.
        for url in [
            "https://mainnet.helius-rpc.com/",
            "https://solana-mainnet.g.alchemy.com/v2/key",
            "https://solana-mainnet.g.quicknode.com/",
            "https://solana.mainnet.chainstack.com/",
            "https://api.mainnet-beta.solana.com",
        ] {
            let caps = capabilities_for_url(url).unwrap();
            assert_eq!(caps.http_rpc, Support::Supported);
            assert_eq!(caps.websocket, Support::Supported);
        }
    }

    #[test]
    fn yellowstone_is_never_assumed_from_standard_websocket() {
        for url in [
            "https://mainnet.helius-rpc.com/",
            "https://solana-mainnet.g.alchemy.com/v2/key",
            "https://api.mainnet-beta.solana.com",
        ] {
            let caps = capabilities_for_url(url).unwrap();
            assert_eq!(caps.websocket, Support::Supported);
            assert_eq!(caps.yellowstone_grpc_free_tier, Support::Unsupported);
        }
    }

    #[test]
    fn method_support_is_typed_not_inferred() {
        let helius = capabilities_for_url("https://mainnet.helius-rpc.com/").unwrap();
        assert_eq!(
            helius.supports_method("sendTransaction"),
            Support::Supported
        );
        assert_eq!(helius.supports_method("getAccountInfo"), Support::Supported);
        assert_eq!(
            helius.supports_method("getMultipleAccounts"),
            Support::Unknown
        );
        assert_eq!(helius.supports_method("someCustomMethod"), Support::Unknown);
    }

    #[test]
    fn redacted_keys_strip_credentials_and_query() {
        use crate::probe::redact_url;
        assert_eq!(
            redact_url("https://mainnet.helius-rpc.com/?api-key=secret"),
            "https://mainnet.helius-rpc.com"
        );
        assert_eq!(
            redact_url("https://user:pass@rpc.example.com/v2/key"),
            "https://rpc.example.com"
        );
    }
}
