use crate::probe::redact_url;
use arb_errors::{ArbError, ArbResult, ProviderError};
use serde_json::{json, Value};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::warn;

#[derive(Debug, Clone)]
pub struct RpcTransportPolicy {
    pub request_timeout: Duration,
    pub max_failures_before_cooldown: u32,
    pub cooldown: Duration,
}

impl Default for RpcTransportPolicy {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(10),
            max_failures_before_cooldown: 3,
            cooldown: Duration::from_millis(1_000),
        }
    }
}

#[derive(Debug, Default)]
struct EndpointHealth {
    consecutive_failures: u32,
    unavailable_until_ms: u64,
}

/// Connection-pooled JSON-RPC client with ordered endpoint failover and
/// health cooldown tracking (unifies `arb-provider`, bot `rpc_call`, and scanner).
pub struct PooledRpcTransport {
    agent: ureq::Agent,
    endpoints: Vec<String>,
    health: Mutex<Vec<EndpointHealth>>,
    policy: RpcTransportPolicy,
}

impl PooledRpcTransport {
    pub fn new(endpoints: Vec<String>, policy: RpcTransportPolicy) -> ArbResult<Self> {
        let cleaned: Vec<String> = endpoints
            .into_iter()
            .filter(|u| !u.trim().is_empty())
            .collect();
        if cleaned.is_empty() {
            return Err(ArbError::Provider(ProviderError::NoProvider));
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(policy.request_timeout))
            .build()
            .into();
        let health = (0..cleaned.len())
            .map(|_| EndpointHealth::default())
            .collect();
        Ok(Self {
            agent,
            endpoints: cleaned,
            health: Mutex::new(health),
            policy,
        })
    }

    pub fn endpoints(&self) -> &[String] {
        &self.endpoints
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn is_available(&self, idx: usize, now_ms: u64) -> bool {
        let guard = self
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .get(idx)
            .map(|h| h.unavailable_until_ms <= now_ms)
            .unwrap_or(false)
    }

    fn mark_success(&self, idx: usize) {
        let mut guard = self
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(h) = guard.get_mut(idx) {
            h.consecutive_failures = 0;
            h.unavailable_until_ms = 0;
        }
    }

    fn mark_failure(&self, idx: usize) {
        let mut guard = self
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(h) = guard.get_mut(idx) {
            h.consecutive_failures = h.consecutive_failures.saturating_add(1);
            if h.consecutive_failures >= self.policy.max_failures_before_cooldown.max(1) {
                h.unavailable_until_ms =
                    Self::now_ms().saturating_add(self.policy.cooldown.as_millis() as u64);
                warn!(
                    endpoint = %redact_url(&self.endpoints[idx]),
                    failures = h.consecutive_failures,
                    "pooled rpc endpoint entered cooldown"
                );
            }
        }
    }

    /// Calls a single explicit URL using the shared connection pool.
    pub fn call_url(&self, url: &str, method: &str, params: Value) -> ArbResult<Value> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let response = self
            .agent
            .post(url)
            .header("content-type", "application/json")
            .send_json(&body)
            .map_err(|e| {
                let msg = e.to_string().replace(url, &redact_url(url));
                ArbError::Provider(ProviderError::Transport(format!("{method}: {msg}")))
            })?;
        if !response.status().is_success() {
            return Err(ArbError::Provider(ProviderError::Transport(format!(
                "{method}: http status {}",
                response.status()
            ))));
        }
        let value: Value = response.into_body().read_json().map_err(|e| {
            let msg = e.to_string().replace(url, &redact_url(url));
            ArbError::Provider(ProviderError::Transport(format!("{method}: {msg}")))
        })?;
        if let Some(err) = value.get("error") {
            return Err(ArbError::Provider(ProviderError::Transport(format!(
                "{method}: rpc error {err}"
            ))));
        }
        value.get("result").cloned().ok_or_else(|| {
            ArbError::Provider(ProviderError::Transport(format!(
                "{method}: response missing result"
            )))
        })
    }

    /// Calls `method` across healthy endpoints with automatic failover.
    /// If all endpoints are currently in cooldown, tries them once in order as a last resort.
    pub fn call_with_failover(&self, method: &str, params: Value) -> ArbResult<Value> {
        let now = Self::now_ms();
        let mut tried_any = false;
        let mut last_err = None;
        for (idx, url) in self.endpoints.iter().enumerate() {
            if !self.is_available(idx, now) {
                continue;
            }
            tried_any = true;
            match self.call_url(url, method, params.clone()) {
                Ok(val) => {
                    self.mark_success(idx);
                    return Ok(val);
                }
                Err(err) => {
                    self.mark_failure(idx);
                    last_err = Some(err);
                }
            }
        }
        if !tried_any {
            for (idx, url) in self.endpoints.iter().enumerate() {
                match self.call_url(url, method, params.clone()) {
                    Ok(val) => {
                        self.mark_success(idx);
                        return Ok(val);
                    }
                    Err(err) => {
                        self.mark_failure(idx);
                        last_err = Some(err);
                    }
                }
            }
        }
        Err(last_err.unwrap_or(ArbError::Provider(ProviderError::NoProvider)))
    }

    /// Unified Transaction v1 simulation across the pooled endpoints (P1).
    pub fn simulate_v1_wire(
        &self,
        unsigned_wire_b64: &str,
        commitment: &str,
        inner_instructions: bool,
    ) -> ArbResult<Value> {
        let result = self.call_with_failover(
            "simulateTransaction",
            json!([
                unsigned_wire_b64,
                {
                    "sigVerify": false,
                    "replaceRecentBlockhash": true,
                    "encoding": "base64",
                    "commitment": commitment,
                    "innerInstructions": inner_instructions
                }
            ]),
        )?;
        result.get("value").cloned().ok_or_else(|| {
            ArbError::Provider(ProviderError::Transport(
                "simulateTransaction: response missing value".to_string(),
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn pooled_transport_fails_over_and_simulates_v1() {
        let bad_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let bad_addr = bad_listener.local_addr().unwrap();
        drop(bad_listener);

        let good_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let good_addr = good_listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = good_listener.accept().unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 2048];
            let header_end = loop {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break None;
                }
                req.extend_from_slice(&buf[..n]);
                if let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(pos + 4);
                }
            };
            if let Some(hdr_end) = header_end {
                let headers = String::from_utf8_lossy(&req[..hdr_end]);
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while req.len() < hdr_end + content_len {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                }
            }
            let body = r#"{"jsonrpc":"2.0","id":1,"result":{"value":{"err":null,"unitsConsumed":12345,"logs":["ok"]}}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.flush().unwrap();
            let _ = stream.shutdown(std::net::Shutdown::Write);
        });

        let transport = PooledRpcTransport::new(
            vec![format!("http://{bad_addr}"), format!("http://{good_addr}")],
            RpcTransportPolicy {
                request_timeout: Duration::from_secs(2),
                max_failures_before_cooldown: 1,
                cooldown: Duration::from_secs(5),
            },
        )
        .unwrap();

        let sim = transport
            .simulate_v1_wire("gQ==", "confirmed", true)
            .unwrap();
        assert_eq!(
            sim.get("unitsConsumed").and_then(Value::as_u64),
            Some(12345)
        );
        handle.join().unwrap();
    }
}
