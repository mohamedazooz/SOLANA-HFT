//! Prometheus text-exposition endpoint over a plain TCP listener.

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
    let _ = stream.read(&mut request);
    let body = metrics.render_prometheus();
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/plain; version=0.0.4\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}
