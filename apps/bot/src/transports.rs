//! Execution transports: simulation, blockhash, local signing and
//! submission, and the durable pre-dispatch submission observer.

use crate::submission_journal::{
    JournalOutcome, LifecycleStage, PendingRef, PendingSubmission, SubmissionJournal,
};
use arb_errors::{ArbError, ArbResult};
use arb_executor::{
    BlockhashContext, BlockhashSource, SimulationReport, Simulator, SubmissionIntentSink, Submitter,
};
use arb_provider::PooledRpcTransport;
use arb_strategy::risk::RiskLedger;
use arb_tx::{KeypairV1, SealedV1};
use serde_json::json;
use solana_pubkey::Pubkey;
use solana_sdk::hash::Hash;
use solana_sdk::signature::Signature;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::util::now_ms;

/// Persists the transaction signature synchronously before the signed bytes
/// leave the process. A failed dispatch still leaves a recoverable intent.
pub(crate) struct DurableSubmissionObserver {
    pub(crate) journal: Arc<Mutex<SubmissionJournal>>,
    pub(crate) risk_ledger: Arc<RiskLedger>,
    pub(crate) wallet: String,
    pub(crate) raw_per_lamport: Option<(u64, u64)>,
    pub(crate) tip_accounts: Vec<String>,
}
impl SubmissionIntentSink for DurableSubmissionObserver {
    fn before_dispatch(&self, signature: &str) -> ArbResult<()> {
        let intent = PendingSubmission {
            reference: PendingRef::Signature(signature.to_owned()),
            fee_lamports: 0,
            cost_lamports: 0,
            expected_net_profit_lamports: None,
            submitted_at_ms: now_ms(),
            outcome: JournalOutcome::AwaitingFinality,
            lifecycle_stage: LifecycleStage::Dispatched,
            blockhash: None,
            transaction_signature: Some(signature.to_owned()),
            bundle_id: None,
            bundle_correlation_checked: false,
            wallet: self.wallet.clone(),
            loan_ata: String::new(),
            loan_mint: String::new(),
            raw_per_lamport: self.raw_per_lamport,
            oracle_id: None,
            oracle_slot: None,
            oracle_timestamp_ms: None,
            oracle_source: None,
            expected_gross_raw: 0,
            expected_p_land_bps: 0,
            tip_accounts: self.tip_accounts.clone(),
            tip_accounts_captured: true,
            expected_tip_lamports: 0,
            expected_fee_entries: Vec::new(),
            expected_compute_unit_limit: None,
            expected_compute_units_consumed: None,
            reconciled: false,
            realized_pnl_lamports: None,
        };
        let inserted = self
            .journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(intent)
            .map_err(ArbError::Executor)?;
        if !inserted {
            return Err(ArbError::Executor("transaction signature already exists in durable journal; refusing duplicate dispatch".into()));
        }
        self.risk_ledger.record_trade(now_ms());
        Ok(())
    }

    fn after_bundle_dispatch(&self, signature: &str, bundle_id: &str) -> ArbResult<()> {
        let updated = self
            .journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_bundle_id(&format!("sig:{signature}"), bundle_id)
            .map_err(ArbError::Executor)?;
        if !updated {
            return Err(ArbError::Executor(
                "pre-dispatch intent missing while persisting Jito bundle id".into(),
            ));
        }
        Ok(())
    }
}

/// Unified RPC `simulateTransaction` transport backed by `PooledRpcTransport` (P1/P2/B7).
pub(crate) struct RpcSimulator {
    pub(crate) transport: Arc<PooledRpcTransport>,
}

impl Simulator for RpcSimulator {
    fn simulate(&self, sealed: &SealedV1) -> ArbResult<SimulationReport> {
        let value =
            self.transport
                .simulate_v1_wire(&sealed.unsigned_wire_base64(), "confirmed", false)?;
        if let Some(err) = value.get("err") {
            if !err.is_null() {
                let logs = value
                    .get("logs")
                    .and_then(|l| l.as_array())
                    .map(|l| {
                        l.iter()
                            .filter_map(|entry| entry.as_str())
                            .collect::<Vec<_>>()
                            .join(" | ")
                    })
                    .unwrap_or_default();
                return Err(ArbError::Simulation(arb_errors::SimulationError::Failed(
                    if logs.is_empty() {
                        format!("{err}")
                    } else {
                        format!("{err}; logs=[{logs}]")
                    },
                )));
            }
        }
        let units_consumed = parse_simulation_units_consumed(&value)?;
        let logs = value
            .get("logs")
            .and_then(|l| l.as_array())
            .map(|l| {
                l.iter()
                    .filter_map(|entry| entry.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Ok(SimulationReport {
            units_consumed,
            logs,
        })
    }
}

fn parse_simulation_units_consumed(value: &serde_json::Value) -> ArbResult<u64> {
    value
        .get("unitsConsumed")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            ArbError::Simulation(arb_errors::SimulationError::Failed(
                "simulateTransaction response is missing a valid unitsConsumed value".into(),
            ))
        })
}

const DEFAULT_BLOCKHASH_CACHE_TTL: Duration = Duration::from_millis(2_500);
const DEFAULT_BLOCKHASH_SOFT_REFRESH_TTL: Duration = Duration::from_millis(1_250);

/// RPC blockhash transport with 2,500ms TTL caching, parallel blockhash +
/// block_height fetch on cold/expired misses, proactive non-blocking soft
/// refresh, and immediate pooled failover across configured RPC endpoints.
#[derive(Default)]
pub(crate) struct BlockhashCache {
    pub(crate) blockhash: Option<(Instant, BlockhashContext)>,
    pub(crate) height: Option<(Instant, u64)>,
}

/// pooled failover across all configured RPC endpoints on 429 or transport error.
pub(crate) struct RpcBlockhashSource {
    pub(crate) transport: Arc<PooledRpcTransport>,
    pub(crate) cache: Arc<Mutex<BlockhashCache>>,
    pub(crate) ttl: Duration,
    pub(crate) soft_refresh_ttl: Duration,
    refresh_in_flight: Arc<std::sync::atomic::AtomicBool>,
}

impl RpcBlockhashSource {
    pub(crate) fn new(transport: Arc<PooledRpcTransport>) -> Self {
        Self {
            transport,
            cache: Arc::new(Mutex::new(BlockhashCache::default())),
            ttl: DEFAULT_BLOCKHASH_CACHE_TTL,
            soft_refresh_ttl: DEFAULT_BLOCKHASH_SOFT_REFRESH_TTL,
            refresh_in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn fetch_latest_blockhash(transport: &PooledRpcTransport) -> ArbResult<BlockhashContext> {
        let result = transport
            .call_with_failover("getLatestBlockhash", json!([{"commitment": "confirmed"}]))?;
        let value = result.get("value").ok_or_else(|| {
            ArbError::Provider(arb_errors::ProviderError::Transport(
                "getLatestBlockhash: response missing value".into(),
            ))
        })?;
        let hash_str = value
            .get("blockhash")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                ArbError::Provider(arb_errors::ProviderError::Transport(
                    "getLatestBlockhash: response missing blockhash".into(),
                ))
            })?;
        let hash = Hash::from_str(hash_str).map_err(|e| {
            ArbError::Provider(arb_errors::ProviderError::Transport(format!(
                "getLatestBlockhash: invalid blockhash {hash_str}: {e}"
            )))
        })?;
        let last_valid_block_height = value
            .get("lastValidBlockHeight")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                ArbError::Provider(arb_errors::ProviderError::Transport(
                    "getLatestBlockhash: response missing lastValidBlockHeight".into(),
                ))
            })?;
        Ok(BlockhashContext {
            hash,
            last_valid_block_height,
        })
    }

    fn fetch_block_height(transport: &PooledRpcTransport) -> ArbResult<u64> {
        let val =
            transport.call_with_failover("getBlockHeight", json!([{"commitment": "confirmed"}]))?;
        val.as_u64().ok_or_else(|| {
            ArbError::Provider(arb_errors::ProviderError::Transport(
                "getBlockHeight: response is not u64".into(),
            ))
        })
    }

    fn fetch_pair_parallel(
        transport: &PooledRpcTransport,
    ) -> (ArbResult<BlockhashContext>, ArbResult<u64>) {
        std::thread::scope(|scope| {
            let bh_handle = scope.spawn(|| Self::fetch_latest_blockhash(transport));
            let height_handle = scope.spawn(|| Self::fetch_block_height(transport));
            let bh = bh_handle.join().unwrap_or_else(|_| {
                Err(ArbError::Provider(arb_errors::ProviderError::Transport(
                    "getLatestBlockhash worker panicked".into(),
                )))
            });
            let height = height_handle.join().unwrap_or_else(|_| {
                Err(ArbError::Provider(arb_errors::ProviderError::Transport(
                    "getBlockHeight worker panicked".into(),
                )))
            });
            (bh, height)
        })
    }

    fn spawn_background_refresh(&self) {
        use std::sync::atomic::{AtomicBool, Ordering};
        if self
            .refresh_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let transport = Arc::clone(&self.transport);
        let cache = Arc::clone(&self.cache);
        let in_flight = Arc::clone(&self.refresh_in_flight);
        if std::thread::Builder::new()
            .name("blockhash-cache-refresh".into())
            .spawn(move || {
                struct ResetFlag(Arc<AtomicBool>);
                impl Drop for ResetFlag {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _reset = ResetFlag(in_flight);
                let (bh_res, height_res) = Self::fetch_pair_parallel(&transport);
                let now = Instant::now();
                if let Ok(mut guard) = cache.lock() {
                    if let Ok(ctx) = bh_res {
                        guard.blockhash = Some((now, ctx));
                    }
                    if let Ok(height) = height_res {
                        guard.height = Some((now, height));
                    }
                }
            })
            .is_err()
        {
            self.refresh_in_flight.store(false, Ordering::Release);
        }
    }
}

impl BlockhashSource for RpcBlockhashSource {
    fn latest_blockhash(&self) -> ArbResult<BlockhashContext> {
        let mut need_height_refresh = true;
        if let Ok(guard) = self.cache.lock() {
            if let Some((fetched_at, ctx)) = guard.blockhash.as_ref() {
                let bh_age = fetched_at.elapsed();
                if bh_age < self.ttl {
                    let height_needs_soft_refresh = guard
                        .height
                        .as_ref()
                        .is_none_or(|(h_at, _)| h_at.elapsed() >= self.soft_refresh_ttl);
                    if bh_age >= self.soft_refresh_ttl || height_needs_soft_refresh {
                        self.spawn_background_refresh();
                    }
                    return Ok(*ctx);
                }
            }
            if let Some((h_at, _)) = guard.height.as_ref() {
                if h_at.elapsed() < self.soft_refresh_ttl {
                    need_height_refresh = false;
                }
            }
        }
        let (ctx, height_opt) = if need_height_refresh {
            let (bh_res, height_res) = Self::fetch_pair_parallel(&self.transport);
            (bh_res?, height_res.ok())
        } else {
            (Self::fetch_latest_blockhash(&self.transport)?, None)
        };
        let fetched_at = Instant::now();
        if let Ok(mut guard) = self.cache.lock() {
            guard.blockhash = Some((fetched_at, ctx));
            if let Some(h) = height_opt {
                guard.height = Some((fetched_at, h));
            }
        }
        Ok(ctx)
    }

    fn block_height(&self) -> ArbResult<u64> {
        if let Ok(guard) = self.cache.lock() {
            if let Some((fetched_at, height)) = guard.height.as_ref() {
                let age = fetched_at.elapsed();
                if age < self.ttl {
                    if age >= self.soft_refresh_ttl {
                        self.spawn_background_refresh();
                    }
                    return Ok(*height);
                }
            }
        }
        let height = Self::fetch_block_height(&self.transport)?;
        if let Ok(mut guard) = self.cache.lock() {
            guard.height = Some((Instant::now(), height));
        }
        Ok(height)
    }
}

/// Signs the sealed v1 envelope locally and submits via pooled RPC transport.
pub(crate) struct KeypairSubmitter {
    pub(crate) transport: Arc<PooledRpcTransport>,
    pub(crate) keypair: KeypairV1,
    pub(crate) skip_preflight: bool,
}

impl Submitter for KeypairSubmitter {
    fn signed_wire(
        &self,
        _admitted: &arb_executor::AdmittedExecution,
        sealed: &SealedV1,
    ) -> ArbResult<String> {
        sealed.signed_wire_base64(&self.keypair)
    }

    fn submit(
        &self,
        admitted: &arb_executor::AdmittedExecution,
        sealed: &SealedV1,
    ) -> ArbResult<Signature> {
        let wire = self.signed_wire(admitted, sealed)?;
        self.submit_signed_wire(admitted, sealed, &wire)
    }

    fn submit_signed_wire(
        &self,
        _admitted: &arb_executor::AdmittedExecution,
        sealed: &SealedV1,
        wire_b64: &str,
    ) -> ArbResult<Signature> {
        let signature = signature_from_sealed_wire(sealed, wire_b64);
        send_signed_wire_reconciled(&self.transport, wire_b64, self.skip_preflight, signature)
    }
}

/// Extract the fee-payer signature from a signed V1 wire envelope:
/// `message_bytes | signatures[num_signatures]`, fee-payer signature first.
fn signature_from_sealed_wire(sealed: &SealedV1, wire_b64: &str) -> Option<Signature> {
    use base64::Engine;
    let wire = base64::engine::general_purpose::STANDARD
        .decode(wire_b64.trim())
        .ok()?;
    let sig_count = usize::from(sealed.num_signatures);
    if sig_count == 0 || wire.len() != sealed.size_bytes || wire.len() < sig_count * 64 {
        return None;
    }
    let start = wire.len() - sig_count * 64;
    let bytes: [u8; 64] = wire.get(start..start + 64)?.try_into().ok()?;
    Some(Signature::from(bytes))
}

#[cfg(test)]
fn send_signed_wire(
    transport: &PooledRpcTransport,
    wire_b64: &str,
    skip_preflight: bool,
) -> ArbResult<Signature> {
    send_signed_wire_reconciled(transport, wire_b64, skip_preflight, None)
}

fn send_signed_wire_reconciled(
    transport: &PooledRpcTransport,
    wire_b64: &str,
    skip_preflight: bool,
    known_signature: Option<Signature>,
) -> ArbResult<Signature> {
    let mut options = serde_json::Map::new();
    options.insert("encoding".into(), json!("base64"));
    options.insert("skipPreflight".into(), json!(skip_preflight));
    options.insert("preflightCommitment".into(), json!("confirmed"));
    options.insert("maxRetries".into(), json!(0));
    let params = json!([wire_b64, serde_json::Value::Object(options)]);
    // Single dispatch (O-001/G-01): exactly one network attempt for
    // `sendTransaction`, no blind retry and no failover resend. On an
    // ambiguous failure (timeout / dropped connection) the signed bytes
    // are NEVER resubmitted; instead the precomputed signature is queried
    // via `getSignatureStatuses` (read-only, safe to retry) and the caller
    // reconciles by signature through the durable submission journal.
    let result = match transport.call_with_failover("sendTransaction", params) {
        Ok(result) => result,
        Err(err) => {
            let reconciliation = match known_signature {
                Some(sig) => {
                    let status = transport
                        .call_with_failover(
                            "getSignatureStatuses",
                            json!([[sig.to_string()], {"searchTransactionHistory": false}]),
                        )
                        .map(|v| {
                            v.get("value")
                                .and_then(|a| a.as_array())
                                .and_then(|a| a.first())
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| "not-found".to_string())
                        })
                        .unwrap_or_else(|_| "unknown".to_string());
                    format!(
                        "signature={sig} (queried getSignatureStatuses: {status}); \
                         transaction NOT resubmitted — reconcile by signature"
                    )
                }
                None => "signature unavailable for reconciliation; \
                         transaction NOT resubmitted"
                    .to_string(),
            };
            return Err(ArbError::Executor(format!(
                "sendTransaction ambiguous outcome: {err}; {reconciliation}"
            )));
        }
    };
    result
        .as_str()
        .ok_or_else(|| {
            ArbError::Executor("sendTransaction: result is not a signature string".to_string())
        })?
        .parse::<Signature>()
        .map_err(|e| ArbError::Executor(format!("sendTransaction: bad signature: {e}")))
}

/// SPL Associated Token Account program (verified against the SPL
/// program-registry; same address on every cluster).
const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    solana_sdk::pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

/// Derives the associated token account for `mint` under `token_program`
/// (canonical ATA derivation seeds: wallet, token program, mint).
pub(crate) fn derive_ata(wallet: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[wallet.as_ref(), token_program.as_ref(), mint.as_ref()],
        &ASSOCIATED_TOKEN_PROGRAM_ID,
    )
    .0
}

#[cfg(test)]
mod simulation_cu_tests {
    use super::parse_simulation_units_consumed;
    use serde_json::json;

    #[test]
    fn simulation_cu_is_required_and_never_defaults_to_zero() {
        assert_eq!(
            parse_simulation_units_consumed(&json!({"unitsConsumed": 123})).unwrap(),
            123
        );
        assert!(parse_simulation_units_consumed(&json!({"logs": []})).is_err());
        assert!(parse_simulation_units_consumed(&json!({"unitsConsumed": null})).is_err());
    }

    fn drain_http_request(stream: &mut std::net::TcpStream) -> String {
        use std::io::Read;
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
            if let Some(headers_end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&request[..headers_end]);
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (name, val) = line.split_once(':')?;
                        if name.eq_ignore_ascii_case("content-length") {
                            val.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                if request.len() >= headers_end + 4 + content_len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&request).into_owned()
    }

    #[test]
    fn block_height_populates_cache_on_miss() {
        use arb_executor::BlockhashSource;
        use arb_provider::{PooledRpcTransport, RpcTransportPolicy};
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock rpc");
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = drain_http_request(&mut stream);
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let body = json!({"jsonrpc":"2.0","id":1,"result":987_654u64}).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.flush().unwrap();
            let _ = stream.shutdown(std::net::Shutdown::Write);
        });

        let transport = Arc::new(
            PooledRpcTransport::new(
                vec![format!("http://{addr}")],
                RpcTransportPolicy::default(),
            )
            .expect("transport"),
        );
        let source = super::RpcBlockhashSource::new(transport);
        assert_eq!(source.block_height().expect("first height"), 987_654);
        assert_eq!(source.block_height().expect("cached height"), 987_654);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        handle.join().unwrap();
    }

    #[test]
    fn send_transaction_is_single_attempt_and_never_blind_retries_on_failover() {
        // O-001: after a network attempt, `sendTransaction` must not be
        // dispatched again to another endpoint — the first attempt may
        // already have reached the cluster. The second endpoint must
        // receive zero requests and the ambiguous failure must surface.
        use arb_provider::{PooledRpcTransport, RpcTransportPolicy};
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let bad_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind bad rpc");
        let bad_addr = bad_listener.local_addr().unwrap();
        let bad_handle = std::thread::spawn(move || {
            let (mut stream, _) = bad_listener.accept().unwrap();
            let request = drain_http_request(&mut stream);
            let body_json = request
                .split("\r\n\r\n")
                .nth(1)
                .expect("request body present");
            let parsed: serde_json::Value =
                serde_json::from_str(body_json).expect("request body is json");
            assert_eq!(parsed["method"], "sendTransaction");
            assert_eq!(parsed["params"][1]["encoding"], "base64");
            assert_eq!(parsed["params"][1]["skipPreflight"], true);
            assert_eq!(parsed["params"][1]["maxRetries"], 0);
            let body = json!({"jsonrpc":"2.0","id":1,"error":{"code":-32005,"message":"busy"}})
                .to_string();
            let resp = format!(
                "HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.flush().unwrap();
            let _ = stream.shutdown(std::net::Shutdown::Write);
        });

        let good_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind good rpc");
        let good_addr = good_listener.local_addr().unwrap();
        good_listener.set_nonblocking(true).unwrap();
        let good_hits = Arc::new(AtomicUsize::new(0));
        let good_hits_thread = Arc::clone(&good_hits);
        let good_handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_millis(1_500);
            while Instant::now() < deadline {
                match good_listener.accept() {
                    Ok(_) => {
                        good_hits_thread.fetch_add(1, Ordering::SeqCst);
                        break;
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let transport = Arc::new(
            PooledRpcTransport::new(
                vec![format!("http://{bad_addr}"), format!("http://{good_addr}")],
                RpcTransportPolicy::default(),
            )
            .expect("transport"),
        );
        let result = super::send_signed_wire(&transport, "AQID", true);
        assert!(
            result.is_err(),
            "single-attempt sendTransaction must surface the first attempt's failure"
        );
        bad_handle.join().unwrap();
        good_handle.join().unwrap();
        assert_eq!(
            good_hits.load(Ordering::SeqCst),
            0,
            "second endpoint must never receive a blind-retried sendTransaction"
        );
    }

    #[test]
    fn blockhash_source_caches_2500ms_and_populates_height_without_sequential_blocking() {
        use arb_executor::BlockhashSource;
        use arb_provider::{PooledRpcTransport, RpcTransportPolicy};
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock rpc");
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let bh = solana_sdk::hash::Hash::new_unique().to_string();
        let bh_bg = bh.clone();

        // Expect exactly 2 parallel requests on cold miss (getLatestBlockhash + getBlockHeight),
        // then 0 additional requests on repeated reads within the 2,500ms TTL.
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let req = drain_http_request(&mut stream);
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("");
                let parsed: serde_json::Value = serde_json::from_str(body_str).unwrap();
                let body = match parsed["method"].as_str().unwrap_or("") {
                    "getLatestBlockhash" => json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "result": {
                            "context": { "slot": 500 },
                            "value": { "blockhash": bh_bg, "lastValidBlockHeight": 12_345u64 }
                        }
                    }),
                    _ => json!({"jsonrpc":"2.0","id":1,"result":12_000u64}),
                }
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.flush().unwrap();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        });

        let transport = Arc::new(
            PooledRpcTransport::new(
                vec![format!("http://{addr}")],
                RpcTransportPolicy::default(),
            )
            .expect("transport"),
        );
        let source = super::RpcBlockhashSource::new(transport);
        assert_eq!(source.ttl, Duration::from_millis(2_500));

        let ctx1 = source.latest_blockhash().expect("first blockhash");
        assert_eq!(ctx1.last_valid_block_height, 12_345);
        // Height was populated in parallel; calling block_height() hits cache.
        assert_eq!(source.block_height().expect("cached height"), 12_000);
        // Repeated cycle calls inside 2,500ms TTL perform zero HTTP calls.
        let ctx2 = source.latest_blockhash().expect("cached blockhash");
        assert_eq!(ctx2.hash, ctx1.hash);
        assert_eq!(source.block_height().expect("still cached height"), 12_000);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        handle.join().unwrap();
    }

    #[test]
    fn blockhash_source_soft_refresh_updates_cache_without_blocking_caller() {
        use arb_executor::{BlockhashContext, BlockhashSource};
        use arb_provider::{PooledRpcTransport, RpcTransportPolicy};
        use std::io::Write;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock rpc");
        let addr = listener.local_addr().unwrap();
        let new_hash = solana_sdk::hash::Hash::new_unique();
        let new_hash_str = new_hash.to_string();

        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let req = drain_http_request(&mut stream);
                // Simulate slow RPC to prove caller does not block during soft refresh.
                std::thread::sleep(Duration::from_millis(120));
                let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("");
                let parsed: serde_json::Value = serde_json::from_str(body_str).unwrap();
                let body = match parsed["method"].as_str().unwrap_or("") {
                    "getLatestBlockhash" => json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "result": {
                            "context": { "slot": 600 },
                            "value": { "blockhash": new_hash_str, "lastValidBlockHeight": 99_999u64 }
                        }
                    }),
                    _ => json!({"jsonrpc":"2.0","id":1,"result":99_500u64}),
                }
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.flush().unwrap();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        });

        let transport = Arc::new(
            PooledRpcTransport::new(
                vec![format!("http://{addr}")],
                RpcTransportPolicy::default(),
            )
            .expect("transport"),
        );
        let mut source = super::RpcBlockhashSource::new(transport);
        source.ttl = Duration::from_millis(2_500);
        source.soft_refresh_ttl = Duration::from_millis(15);

        let initial_hash = solana_sdk::hash::Hash::new_unique();
        {
            let mut guard = source.cache.lock().unwrap();
            let old = Instant::now() - Duration::from_millis(30);
            guard.blockhash = Some((
                old,
                BlockhashContext {
                    hash: initial_hash,
                    last_valid_block_height: 10_000,
                },
            ));
            guard.height = Some((old, 9_900));
        }

        let started = Instant::now();
        let immediate = source.latest_blockhash().expect("returns cached entry");
        assert_eq!(immediate.hash, initial_hash);
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "soft refresh must not block hot cycle caller"
        );

        handle.join().unwrap();
        let wait_deadline = Instant::now() + Duration::from_secs(1);
        while source.latest_blockhash().unwrap().hash != new_hash && Instant::now() < wait_deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(source.latest_blockhash().unwrap().hash, new_hash);
        assert_eq!(source.block_height().unwrap(), 99_500);
    }
}
