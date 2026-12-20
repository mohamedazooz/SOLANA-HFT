//! Unified JSON-RPC access for the scanner (route unification, ADR 0007).
//!
//! Every scanner HTTP RPC call goes through one shared, quota-managed
//! `PooledRpcTransport`: ordered failover, typed 429/`Retry-After` handling,
//! endpoint cooldowns, and per-provider/per-method quota reservation.
//! This module only builds JSON-RPC params — by serializing the same
//! `solana_client` config types that `RpcClient` would send — and decodes
//! responses into the SDK types the scanner already consumes. It introduces
//! no new wire formats and no new dependencies.

use arb_errors::{ArbError, ArbResult, ProviderError};
use arb_provider::quota::QuotaManager;
use arb_provider::{PooledRpcTransport, RpcTransportPolicy};
use base64::Engine as _;
use serde_json::{json, Value};
use solana_account_decoder_client_types::UiAccountEncoding;
use solana_client::rpc_config::{RpcAccountInfoConfig, RpcProgramAccountsConfig};
use solana_client::rpc_filter::{Memcmp, RpcFilterType};
use solana_sdk::account::Account;
use solana_sdk::commitment_config::CommitmentConfig;
use solana_sdk::pubkey::Pubkey;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

type SharedTransportCache = Mutex<HashMap<String, Arc<PooledRpcTransport>>>;

static SHARED_TRANSPORT_CACHE: OnceLock<SharedTransportCache> = OnceLock::new();

const MAX_CACHED_TRANSPORTS: usize = 8;

fn transport_error(message: impl Into<String>) -> ArbError {
    ArbError::Provider(ProviderError::Transport(message.into()))
}

/// Returns the shared quota-managed transport for an endpoint set and
/// timeout policy. Connections are pooled per endpoint set, so repeated
/// snapshot, fee, discovery, and simulation calls reuse one transport
/// instead of constructing a new HTTP agent per call.
pub(super) fn shared_scanner_transport(
    urls: &[String],
    timeout: Duration,
) -> ArbResult<Arc<PooledRpcTransport>> {
    if urls.is_empty() {
        return Err(ArbError::Provider(ProviderError::NoProvider));
    }
    let timeout_ms = timeout.as_millis() as u64;
    let key = format!("{}|{timeout_ms}", urls.join(","));
    let cache = SHARED_TRANSPORT_CACHE.get_or_init(Default::default);
    {
        let guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(transport) = guard.get(&key) {
            return Ok(Arc::clone(transport));
        }
    }
    let transport = Arc::new(PooledRpcTransport::new_quota_managed(
        urls.to_vec(),
        RpcTransportPolicy {
            request_timeout: timeout,
            max_failures_before_cooldown: 2,
            cooldown: Duration::from_millis(1_000),
        },
        QuotaManager::for_endpoints(urls),
    )?);
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = guard.get(&key) {
        return Ok(Arc::clone(existing));
    }
    if guard.len() >= MAX_CACHED_TRANSPORTS {
        guard.clear();
    }
    guard.insert(key, Arc::clone(&transport));
    Ok(transport)
}

fn account_info_config() -> RpcAccountInfoConfig {
    RpcAccountInfoConfig {
        encoding: Some(UiAccountEncoding::Base64),
        data_slice: None,
        commitment: Some(CommitmentConfig::confirmed()),
        min_context_slot: None,
    }
}

/// Fetches accounts with one `getMultipleAccounts` call through the unified
/// transport. Returns the context slot and the decoded accounts in the same
/// order as `keys`; a missing account is `None`, a malformed entry is an
/// error (fail closed, never silently dropped).
pub(super) fn get_multiple_accounts(
    transport: &PooledRpcTransport,
    keys: &[Pubkey],
) -> ArbResult<(u64, Vec<Option<Account>>)> {
    let config_json = serde_json::to_value(account_info_config())
        .map_err(|error| transport_error(format!("getMultipleAccounts config: {error}")))?;
    let params = json!([
        keys.iter().map(|key| key.to_string()).collect::<Vec<_>>(),
        config_json
    ]);
    let result = transport.call_with_failover("getMultipleAccounts", params)?;
    let slot = result
        .pointer("/context/slot")
        .and_then(Value::as_u64)
        .ok_or_else(|| transport_error("getMultipleAccounts: response missing context.slot"))?;
    let values = result
        .get("value")
        .and_then(Value::as_array)
        .ok_or_else(|| transport_error("getMultipleAccounts: response missing value array"))?;
    if values.len() != keys.len() {
        return Err(transport_error(format!(
            "getMultipleAccounts: unexpected account count {} != {}",
            values.len(),
            keys.len()
        )));
    }
    let accounts = values
        .iter()
        .map(|value| {
            if value.is_null() {
                return Ok(None);
            }
            parse_account_json(value)
                .map(Some)
                .ok_or_else(|| transport_error("getMultipleAccounts: malformed account entry"))
        })
        .collect::<ArbResult<Vec<_>>>()?;
    Ok((slot, accounts))
}

/// Runs a filtered `getProgramAccounts` scan through the unified transport
/// and decodes `(pubkey, account)` rows.
pub(super) fn get_program_accounts(
    transport: &PooledRpcTransport,
    program_id: &Pubkey,
    discriminator: &[u8],
    data_size: usize,
) -> ArbResult<Vec<(Pubkey, Account)>> {
    let config = RpcProgramAccountsConfig {
        filters: Some(vec![
            RpcFilterType::Memcmp(Memcmp::new_base58_encoded(0, discriminator)),
            RpcFilterType::DataSize(data_size as u64),
        ]),
        account_config: account_info_config(),
        with_context: Some(false),
        sort_results: None,
    };
    let config_json = serde_json::to_value(&config)
        .map_err(|error| transport_error(format!("getProgramAccounts config: {error}")))?;
    let params = json!([program_id.to_string(), config_json]);
    let result = transport.call_with_failover("getProgramAccounts", params)?;
    let rows = result
        .as_array()
        .ok_or_else(|| transport_error("getProgramAccounts: response is not an array"))?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let pubkey = row
            .get("pubkey")
            .and_then(Value::as_str)
            .ok_or_else(|| transport_error("getProgramAccounts: row missing pubkey"))
            .and_then(|raw| {
                Pubkey::from_str(raw).map_err(|error| {
                    transport_error(format!("getProgramAccounts: bad pubkey: {error}"))
                })
            })?;
        let account = row
            .get("account")
            .and_then(parse_account_json)
            .ok_or_else(|| transport_error("getProgramAccounts: malformed account entry"))?;
        out.push((pubkey, account));
    }
    Ok(out)
}

/// Fetches recent prioritization-fee samples through the unified transport.
pub(super) fn get_recent_prioritization_fees(
    transport: &PooledRpcTransport,
    accounts: &[Pubkey],
) -> ArbResult<Vec<u64>> {
    let params = json!([accounts
        .iter()
        .map(|account| account.to_string())
        .collect::<Vec<_>>()]);
    let result = transport.call_with_failover("getRecentPrioritizationFees", params)?;
    let rows = result
        .as_array()
        .ok_or_else(|| transport_error("getRecentPrioritizationFees: response is not an array"))?;
    rows.iter()
        .map(|row| {
            row.get("prioritizationFee")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    transport_error("getRecentPrioritizationFees: row missing prioritizationFee")
                })
        })
        .collect()
}

/// Decodes one RPC account object (base64 wire form) into the SDK `Account`.
fn parse_account_json(value: &Value) -> Option<Account> {
    let lamports = value.get("lamports")?.as_u64()?;
    let owner = Pubkey::from_str(value.get("owner")?.as_str()?).ok()?;
    let data = match value.get("data")? {
        Value::Array(parts) => decode_base64(parts.first()?.as_str()?)?,
        Value::String(encoded) => decode_base64(encoded)?,
        _ => return None,
    };
    Some(Account {
        lamports,
        data,
        owner,
        executable: value
            .get("executable")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        rent_epoch: value.get("rentEpoch").and_then(Value::as_u64).unwrap_or(0),
    })
}

fn decode_base64(encoded: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_account_json() -> Value {
        // 8-byte little-endian amount 1000 at offset 0, owner = system program.
        let mut data = vec![0u8; 8];
        data[..8].copy_from_slice(&1000u64.to_le_bytes());
        let encoded = base64::engine::general_purpose::STANDARD.encode(&data);
        json!({
            "data": [encoded, "base64"],
            "executable": false,
            "lamports": 2039280,
            "owner": "11111111111111111111111111111111",
            "rentEpoch": 45
        })
    }

    #[test]
    fn account_json_decodes_base64_wire_form() {
        let account = parse_account_json(&sample_account_json()).expect("account decodes");
        assert_eq!(account.lamports, 2_039_280);
        assert_eq!(account.data.len(), 8);
        assert_eq!(
            u64::from_le_bytes(account.data[..8].try_into().unwrap()),
            1000
        );
        assert_eq!(
            account.owner.to_string(),
            "11111111111111111111111111111111"
        );
        assert!(!account.executable);
        assert_eq!(account.rent_epoch, 45);
    }

    #[test]
    fn malformed_account_json_is_rejected() {
        assert!(parse_account_json(&json!({"lamports": 1})).is_none());
        assert!(parse_account_json(&json!({
            "lamports": 1,
            "owner": "11111111111111111111111111111111",
            "data": ["!!!not-base64!!!", "base64"]
        }))
        .is_none());
    }

    #[test]
    fn shared_transport_is_reused_per_endpoint_set_and_timeout() {
        let urls = vec!["http://127.0.0.1:18899".to_string()];
        let first = shared_scanner_transport(&urls, Duration::from_secs(12)).unwrap();
        let second = shared_scanner_transport(&urls, Duration::from_secs(12)).unwrap();
        let other_timeout = shared_scanner_transport(&urls, Duration::from_secs(4)).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &other_timeout));
    }

    #[test]
    fn empty_endpoint_set_is_rejected() {
        assert!(shared_scanner_transport(&[], Duration::from_secs(1)).is_err());
    }

    /// Integration (loopback only): `get_multiple_accounts` decodes through
    /// the shared quota-managed transport, and once the unknown-host
    /// assumption bucket (effective 1 req/s) is spent, the next call is
    /// rejected before any network I/O.
    #[test]
    fn get_multiple_accounts_decodes_and_quota_blocks_before_network() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let requests = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let counter = Arc::clone(&requests);
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            counter.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let data = base64::engine::general_purpose::STANDARD.encode([7u8; 8]);
            let body = format!(
                r#"{{"jsonrpc":"2.0","id":1,"result":{{"context":{{"slot":99}},"value":[{{"data":["{data}","base64"],"executable":false,"lamports":5,"owner":"11111111111111111111111111111111","rentEpoch":0}},null]}}}}"#
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
        });

        let url = format!("http://{addr}");
        let transport = shared_scanner_transport(&[url], Duration::from_secs(2)).unwrap();
        let keys = vec![
            Pubkey::new_from_array([1u8; 32]),
            Pubkey::new_from_array([2u8; 32]),
        ];

        let (slot, accounts) = get_multiple_accounts(&transport, &keys).unwrap();
        assert_eq!(slot, 99);
        assert_eq!(accounts.len(), 2);
        let first = accounts[0].as_ref().expect("first account decoded");
        assert_eq!(first.lamports, 5);
        assert_eq!(first.data, vec![7u8; 8]);
        assert!(accounts[1].is_none(), "null entry must decode to None");
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // Unknown-host assumption policy: bucket spent -> typed rejection with
        // no second HTTP request (the server has already exited).
        let second = get_multiple_accounts(&transport, &keys);
        assert!(matches!(
            second,
            Err(ArbError::Provider(ProviderError::RateLimited { .. }))
        ));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        handle.join().unwrap();
    }
}
