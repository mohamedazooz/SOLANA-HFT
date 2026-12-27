//! Prometheus text-exposition endpoint over a plain TCP listener.
//!
//! Routing (fail-closed, D2): metrics are served only for
//! `GET /metrics`. A `?query` suffix is stripped before the path compare,
//! so `GET /metrics?x=1` also serves. Any other path is `404` with a tiny
//! plain-text body and no metrics. A non-GET method on `/metrics` is
//! `405` with an `Allow: GET` header (the path is checked before the
//! method, so a non-GET elsewhere is `404`). A malformed or unparseable
//! request line (empty, non-UTF-8, not exactly `METHOD TARGET VERSION`,
//! or a non-`HTTP/` version) is also `404` with no metrics — never serve
//! metrics for a request we could not parse.

use arb_errors::{ArbError, ArbResult, ConfigError};
use arb_executor::metrics::Metrics;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

/// for an internal interface; bind it to loopback unless the network is
/// trusted.
///
/// Each connection is handled inside `catch_unwind` with read/write timeouts
/// so one misbehaving client cannot panic the thread or stall the accept loop
/// and take observability down with it.
pub(crate) fn spawn_metrics_server(
    bind: &str,
    metrics: Arc<Metrics>,
    read_timeout_ms: u64,
    write_timeout_ms: u64,
) -> ArbResult<()> {
    let listener = TcpListener::bind(bind).map_err(|e| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "strategy.metrics_bind",
            reason: format!("cannot bind {bind}: {e}"),
        })
    })?;
    let read_timeout = Duration::from_millis(read_timeout_ms.max(1));
    let write_timeout = Duration::from_millis(write_timeout_ms.max(1));
    std::thread::Builder::new()
        .name("metrics-endpoint".to_string())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    serve_metrics_connection(&mut stream, &metrics, read_timeout, write_timeout);
                }));
                if handled.is_err() {
                    warn!("metrics connection handler panicked; continuing to serve");
                }
            }
        })
        .map_err(|e| {
            ArbError::Config(ConfigError::InvalidValue {
                field: "strategy.metrics_bind",
                reason: format!("cannot spawn metrics thread: {e}"),
            })
        })?;
    Ok(())
}

/// Routing decision for one connection, derived purely from the request
/// head (see the module docs for the semantics).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetricsRouteDecision {
    /// `GET /metrics` (query stripped): serve the Prometheus body.
    ServeMetrics,
    /// Any other path, or a malformed/unparseable request line: `404`,
    /// tiny plain-text body, no metrics.
    NotFound,
    /// Non-GET method on `/metrics`: `405` with `Allow: GET`, no metrics.
    MethodNotAllowed,
}

/// Parse the request line (`METHOD SP TARGET SP VERSION`) from the bounded
/// request head and decide the route. Only the first line is considered;
/// anything past the first `\n` is ignored. Pure and total: every input
/// maps to a decision, and anything unparseable fails closed to
/// [`MetricsRouteDecision::NotFound`].
fn parse_metrics_route(request_head: &[u8]) -> MetricsRouteDecision {
    let line_end = request_head
        .iter()
        .position(|&b| b == b'\n')
        .unwrap_or(request_head.len());
    let line = std::str::from_utf8(&request_head[..line_end])
        .unwrap_or_default()
        .trim_end_matches(['\r', '\n']);
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return MetricsRouteDecision::NotFound;
    };
    if !version.starts_with("HTTP/") {
        return MetricsRouteDecision::NotFound;
    }
    // Strip any `?query` before comparing: the path alone must be `/metrics`.
    let path = target.split('?').next().unwrap_or_default();
    if path != "/metrics" {
        return MetricsRouteDecision::NotFound;
    }
    if method != "GET" {
        return MetricsRouteDecision::MethodNotAllowed;
    }
    MetricsRouteDecision::ServeMetrics
}

const NOT_FOUND_BODY: &str = "not found\n";
const METHOD_NOT_ALLOWED_BODY: &str = "method not allowed\n";

fn serve_metrics_connection(
    stream: &mut std::net::TcpStream,
    metrics: &Metrics,
    read_timeout: Duration,
    write_timeout: Duration,
) {
    let _ = stream.set_read_timeout(Some(read_timeout));
    let _ = stream.set_write_timeout(Some(write_timeout));
    // Drain (a bounded prefix of) the request so the client sees a clean
    // response instead of a reset on close.
    let mut request = [0u8; 1024];
    let n = stream.read(&mut request).unwrap_or(0);
    let response = match parse_metrics_route(&request[..n]) {
        MetricsRouteDecision::ServeMetrics => {
            let body = metrics.render_prometheus();
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain; version=0.0.4\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        }
        MetricsRouteDecision::NotFound => format!(
            "HTTP/1.1 404 Not Found\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            NOT_FOUND_BODY.len(),
            NOT_FOUND_BODY
        ),
        MetricsRouteDecision::MethodNotAllowed => format!(
            "HTTP/1.1 405 Method Not Allowed\r\nallow: GET\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            METHOD_NOT_ALLOWED_BODY.len(),
            METHOD_NOT_ALLOWED_BODY
        ),
    };
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::{
        parse_metrics_route, serve_metrics_connection, MetricsRouteDecision, NOT_FOUND_BODY,
    };
    use arb_executor::metrics::Metrics;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    #[test]
    fn route_get_metrics_serves() {
        assert_eq!(
            parse_metrics_route(b"GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n"),
            MetricsRouteDecision::ServeMetrics
        );
    }

    #[test]
    fn route_get_metrics_with_query_serves() {
        // `?query` is stripped before the path compare (module docs).
        assert_eq!(
            parse_metrics_route(b"GET /metrics?stale=1 HTTP/1.1\r\n\r\n"),
            MetricsRouteDecision::ServeMetrics
        );
    }

    #[test]
    fn route_root_and_garbage_paths_are_not_found() {
        assert_eq!(
            parse_metrics_route(b"GET / HTTP/1.1\r\n\r\n"),
            MetricsRouteDecision::NotFound
        );
        assert_eq!(
            parse_metrics_route(b"GET /qa-nonexistent-path HTTP/1.1\r\n\r\n"),
            MetricsRouteDecision::NotFound
        );
        assert_eq!(
            parse_metrics_route(b"GET /metrics/ HTTP/1.1\r\n\r\n"),
            MetricsRouteDecision::NotFound
        );
    }

    #[test]
    fn route_non_get_on_metrics_is_method_not_allowed() {
        for method in ["POST", "HEAD", "PUT", "DELETE"] {
            let head = format!("{method} /metrics HTTP/1.1\r\n\r\n");
            assert_eq!(
                parse_metrics_route(head.as_bytes()),
                MetricsRouteDecision::MethodNotAllowed,
                "{method} /metrics"
            );
        }
        // Path wins over method: non-GET elsewhere stays 404.
        assert_eq!(
            parse_metrics_route(b"POST / HTTP/1.1\r\n\r\n"),
            MetricsRouteDecision::NotFound
        );
    }

    #[test]
    fn route_malformed_request_line_is_not_found() {
        for head in [
            &b""[..],
            b"garbage\r\n\r\n",
            b"GET /metrics\r\n\r\n",
            b"GET /metrics HTTP/1.1 extra\r\n\r\n",
            b"GET /metrics NOTHTTP\r\n\r\n",
            b"\xff\xfe\x00binary\r\n\r\n",
        ] {
            assert_eq!(
                parse_metrics_route(head),
                MetricsRouteDecision::NotFound,
                "head: {head:?}"
            );
        }
    }

    /// Send one raw request through the real socket handler and return the
    /// full response. Mirrors the production loopback accept path.
    fn exchange(request: &[u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let mut client = std::net::TcpStream::connect(addr).expect("connect");
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("client read timeout");
        client.write_all(request).expect("write request");
        let (mut server_stream, _) = listener.accept().expect("accept");
        serve_metrics_connection(
            &mut server_stream,
            &Metrics::new(),
            Duration::from_secs(5),
            Duration::from_secs(5),
        );
        // Close the server side so the client's `read_to_string` sees EOF
        // (`connection: close`) instead of waiting out its read timeout.
        drop(server_stream);
        let mut response = String::new();
        client.read_to_string(&mut response).expect("read response");
        response
    }

    #[test]
    fn socket_get_metrics_returns_200_with_prometheus_body() {
        let response = exchange(b"GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response:?}");
        assert!(
            response.contains("content-type: text/plain; version=0.0.4\r\n"),
            "{response:?}"
        );
        assert!(response.contains("hft_cycles_total"), "{response:?}");
    }

    #[test]
    fn socket_root_returns_404_without_metrics() {
        let response = exchange(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(
            response.starts_with("HTTP/1.1 404 Not Found\r\n"),
            "{response:?}"
        );
        assert!(response.ends_with(NOT_FOUND_BODY), "{response:?}");
        assert!(!response.contains("hft_cycles_total"), "{response:?}");
    }

    #[test]
    fn socket_garbage_path_returns_404_without_metrics() {
        let response = exchange(b"GET /qa-nonexistent-path HTTP/1.1\r\n\r\n");
        assert!(
            response.starts_with("HTTP/1.1 404 Not Found\r\n"),
            "{response:?}"
        );
        assert!(response.ends_with(NOT_FOUND_BODY), "{response:?}");
        assert!(!response.contains("hft_cycles_total"), "{response:?}");
    }

    #[test]
    fn socket_malformed_request_line_returns_404_without_metrics() {
        let response = exchange(b"garbage\r\n\r\n");
        assert!(
            response.starts_with("HTTP/1.1 404 Not Found\r\n"),
            "{response:?}"
        );
        assert!(response.ends_with(NOT_FOUND_BODY), "{response:?}");
        assert!(!response.contains("hft_cycles_total"), "{response:?}");
    }

    #[test]
    fn socket_post_metrics_returns_405_with_allow_without_metrics() {
        let response = exchange(b"POST /metrics HTTP/1.1\r\nContent-Length: 0\r\n\r\n");
        assert!(
            response.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"),
            "{response:?}"
        );
        assert!(response.contains("\r\nallow: GET\r\n"), "{response:?}");
        assert!(!response.contains("hft_cycles_total"), "{response:?}");
    }
}
