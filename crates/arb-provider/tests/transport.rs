//! Integration tests for the pooled RPC transport: failover, typed 429
//! handling, cooldown enforcement in every failover path, and proactive
//! quota reservation. All servers are loopback-only; no external network.
//!
//! Every server handles exactly the requests the correct implementation is
//! expected to make and then exits. A regression that produces extra network
//! requests fails these tests via connection refusal or timeout instead of
//! hanging.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use arb_errors::{ArbError, ProviderError};
use arb_provider::quota::QuotaManager;
use arb_provider::{PooledRpcTransport, RpcTransportPolicy};
use serde_json::{json, Value};

fn drain_http_request(stream: &mut TcpStream) {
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
}

fn respond(stream: &mut TcpStream, status: &str, extra_headers: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{extra_headers}connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).unwrap();
    stream.flush().unwrap();
    let _ = stream.shutdown(Shutdown::Write);
}

fn ok_body(value: Value) -> String {
    json!({"jsonrpc":"2.0","id":1,"result":value}).to_string()
}

fn policy(timeout_ms: u64, max_failures: u32, cooldown_ms: u64) -> RpcTransportPolicy {
    RpcTransportPolicy {
        request_timeout: Duration::from_millis(timeout_ms),
        max_failures_before_cooldown: max_failures,
        cooldown: Duration::from_millis(cooldown_ms),
    }
}

#[test]
fn pooled_transport_fails_over_and_simulates_v1() {
    let bad_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let bad_addr = bad_listener.local_addr().unwrap();
    drop(bad_listener);

    let good_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let good_addr = good_listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = good_listener.accept().unwrap();
        drain_http_request(&mut stream);
        respond(
            &mut stream,
            "200 OK",
            "",
            r#"{"jsonrpc":"2.0","id":1,"result":{"value":{"err":null,"unitsConsumed":12345,"logs":["ok"]}}}"#,
        );
    });

    let transport = PooledRpcTransport::new(
        vec![format!("http://{bad_addr}"), format!("http://{good_addr}")],
        policy(2_000, 1, 5_000),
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

#[test]
fn first_429_immediately_cools_down_and_fails_over_without_wait() {
    let rl_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let rl_addr = rl_listener.local_addr().unwrap();
    let rl_handle = std::thread::spawn(move || {
        let (mut stream, _) = rl_listener.accept().unwrap();
        drain_http_request(&mut stream);
        respond(&mut stream, "429 Too Many Requests", "", "");
    });

    let ok_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ok_addr = ok_listener.local_addr().unwrap();
    let ok_handle = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = ok_listener.accept().unwrap();
            drain_http_request(&mut stream);
            respond(&mut stream, "200 OK", "", &ok_body(json!(42)));
        }
    });

    let transport = PooledRpcTransport::new(
        vec![format!("http://{rl_addr}"), format!("http://{ok_addr}")],
        // Even with threshold=3, a 429 must immediately cool down on hit #1.
        policy(2_000, 3, 10_000),
    )
    .unwrap();

    let v1 = transport
        .call_with_failover("getBlockHeight", json!([]))
        .unwrap();
    assert_eq!(v1.as_u64(), Some(42));
    // Second call must skip rl_addr immediately (already in cooldown) and hit ok_addr.
    let v2 = transport
        .call_with_failover("getBlockHeight", json!([]))
        .unwrap();
    assert_eq!(v2.as_u64(), Some(42));
    rl_handle.join().unwrap();
    ok_handle.join().unwrap();
}

/// Regression (F-005): an endpoint in active cooldown must never be retried,
/// including the former last-resort pass. A single 429 endpoint receives
/// exactly one HTTP request; every later call fails closed with a typed
/// rate-limit error without network I/O.
#[test]
fn cooldown_is_enforced_in_all_failover_paths() {
    let requests = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let counter = Arc::clone(&requests);
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        counter.fetch_add(1, Ordering::SeqCst);
        drain_http_request(&mut stream);
        respond(&mut stream, "429 Too Many Requests", "", "");
    });

    let transport =
        PooledRpcTransport::new(vec![format!("http://{addr}")], policy(2_000, 3, 10_000)).unwrap();

    let first = transport.call_with_failover("getBlockHeight", json!([]));
    assert!(matches!(
        first,
        Err(ArbError::Provider(ProviderError::RateLimited { .. }))
    ));
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // Immediate retry: the endpoint is in cooldown and must not be contacted.
    // The server has already exited, so any network attempt fails differently
    // and is caught by the assertions below.
    let second = transport.call_with_failover("getBlockHeight", json!([]));
    assert!(matches!(
        second,
        Err(ArbError::Provider(ProviderError::RateLimited {
            retry_after_ms: Some(_)
        }))
    ));
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "a cooling-down endpoint was retried"
    );
    handle.join().unwrap();
}

/// A `Retry-After` header is parsed into the typed error and extends the
/// cooldown beyond the default.
#[test]
fn retry_after_header_is_typed_and_extends_cooldown() {
    let requests = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let counter = Arc::clone(&requests);
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        counter.fetch_add(1, Ordering::SeqCst);
        drain_http_request(&mut stream);
        respond(
            &mut stream,
            "429 Too Many Requests",
            "retry-after: 30\r\n",
            "",
        );
    });

    let transport =
        PooledRpcTransport::new(vec![format!("http://{addr}")], policy(2_000, 3, 10)).unwrap();

    let err = transport
        .call_with_failover("getBlockHeight", json!([]))
        .unwrap_err();
    match err {
        ArbError::Provider(ProviderError::RateLimited { retry_after_ms }) => {
            assert_eq!(retry_after_ms, Some(30_000));
        }
        other => panic!("expected typed RateLimited, got {other:?}"),
    }
    // Cooldown now lasts 30s: an immediate retry performs no HTTP request.
    let again = transport.call_with_failover("getBlockHeight", json!([]));
    assert!(again.is_err());
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    handle.join().unwrap();
}

/// `call_url` on an explicit URL also returns the typed 429 error.
#[test]
fn call_url_returns_typed_rate_limit() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        drain_http_request(&mut stream);
        respond(&mut stream, "429 Too Many Requests", "", "");
    });

    let transport =
        PooledRpcTransport::new(vec![format!("http://{addr}")], policy(2_000, 3, 10)).unwrap();
    let err = transport
        .call_url(
            &format!("http://{addr}"),
            "getBundleStatuses",
            json!([["b"]]),
        )
        .unwrap_err();
    assert!(matches!(
        err,
        ArbError::Provider(ProviderError::RateLimited { .. })
    ));
    assert!(err.is_rate_limited());
    handle.join().unwrap();
}

/// Proactive quota: an unknown host gets the conservative assumption policy
/// (effective 1 req/s). Once the bucket is spent, later calls are rejected
/// before any network I/O.
#[test]
fn quota_manager_blocks_requests_before_network_io() {
    let requests = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let counter = Arc::clone(&requests);
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        counter.fetch_add(1, Ordering::SeqCst);
        drain_http_request(&mut stream);
        respond(&mut stream, "200 OK", "", &ok_body(json!(42)));
    });

    let url = format!("http://{addr}");
    let quota = QuotaManager::for_endpoints(std::slice::from_ref(&url));
    let transport =
        PooledRpcTransport::new_quota_managed(vec![url], policy(2_000, 3, 10), quota).unwrap();

    let first = transport.call_with_failover("getBlockHeight", json!([]));
    assert_eq!(first.unwrap().as_u64(), Some(42));
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // Unknown-host assumption policy: effective 1 req/s, bucket now empty.
    let second = transport.call_with_failover("getBlockHeight", json!([]));
    assert!(matches!(
        second,
        Err(ArbError::Provider(ProviderError::RateLimited { .. }))
    ));
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "quota-exhausted request reached the network"
    );
    handle.join().unwrap();
}

/// Ambiguous outcome (timeout after the request was sent) keeps the quota
/// consumed — the conservative choice. The next call is quota-blocked without
/// a second HTTP request.
#[test]
fn ambiguous_timeout_keeps_quota_consumed() {
    let requests = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let counter = Arc::clone(&requests);
    let handle = std::thread::spawn(move || {
        // Accept one request and never respond: the client times out after
        // the request was sent.
        let (mut stream, _) = listener.accept().unwrap();
        counter.fetch_add(1, Ordering::SeqCst);
        drain_http_request(&mut stream);
        std::thread::sleep(Duration::from_secs(2));
    });

    let url = format!("http://{addr}");
    let quota = QuotaManager::for_endpoints(std::slice::from_ref(&url));
    let transport =
        PooledRpcTransport::new_quota_managed(vec![url], policy(300, 99, 10), quota).unwrap();

    let first = transport.call_with_failover("getBlockHeight", json!([]));
    assert!(first.is_err(), "expected a timeout error");
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // Quota was committed on the ambiguous outcome: no second request.
    let second = transport.call_with_failover("getBlockHeight", json!([]));
    assert!(matches!(
        second,
        Err(ArbError::Provider(ProviderError::RateLimited { .. }))
    ));
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    handle.join().unwrap();
}

/// O-001: `sendTransaction` is single-attempt. When the first endpoint
/// accepts the request and then produces an ambiguous failure (closes
/// without responding), the signed bytes must NOT be dispatched to the
/// next endpoint — that would risk duplicate execution.
#[test]
fn send_transaction_never_blind_retries_after_ambiguous_failure() {
    let ambiguous_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ambiguous_addr = ambiguous_listener.local_addr().unwrap();
    let ambiguous_handle = std::thread::spawn(move || {
        // Accept one request, drain it, then close without responding.
        let (mut stream, _) = ambiguous_listener.accept().unwrap();
        drain_http_request(&mut stream);
        let _ = stream.shutdown(Shutdown::Write);
    });

    let second_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let second_addr = second_listener.local_addr().unwrap();
    second_listener.set_nonblocking(true).unwrap();
    let second_hits = Arc::new(AtomicUsize::new(0));
    let second_hits_thread = Arc::clone(&second_hits);
    let second_handle = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_millis(2_000);
        while std::time::Instant::now() < deadline {
            match second_listener.accept() {
                Ok(_) => {
                    second_hits_thread.fetch_add(1, Ordering::SeqCst);
                    break;
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let transport = PooledRpcTransport::new(
        vec![
            format!("http://{ambiguous_addr}"),
            format!("http://{second_addr}"),
        ],
        policy(2_000, 99, 10),
    )
    .unwrap();

    let result = transport.call_with_failover("sendTransaction", json!(["AQID", {}]));
    assert!(result.is_err(), "ambiguous single attempt must fail closed");
    ambiguous_handle.join().unwrap();
    second_handle.join().unwrap();
    assert_eq!(
        second_hits.load(Ordering::SeqCst),
        0,
        "sendTransaction was blind-retried on the next endpoint"
    );
}
