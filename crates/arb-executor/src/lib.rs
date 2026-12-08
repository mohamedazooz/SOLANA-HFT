//! Simulation-first executor (docs/05, docs/07, docs/09).
//!
//! Every plan passes, in order: landing-window safety, the deterministic risk
//! gate, off-chain simulation (CU accounting), and only then — when the
//! execution policy explicitly allows it — live submission. Everything else
//! ends in a typed, observable outcome; nothing is silently dropped or
//! re-sent.

use arb_config::AppMode;
use arb_errors::{ArbError, ArbResult, SimulationError};
pub use arb_strategy::risk::AdmittedExecution;
use arb_strategy::risk::{KillSwitch, RiskGate};
use arb_strategy::ArbPlan;
use arb_tx::{ComposedFlashArb, SealedV1};
use arb_types::SnapshotView;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde_json::json;
use solana_sdk::signature::Signature;

/// One simulation result as reported by the transport layer.
#[derive(Debug, Clone)]
pub struct SimulationReport {
    pub units_consumed: u64,
    pub logs: Vec<String>,
}

/// Transport-level simulation (RPC `simulateTransaction` on the unsigned v1
/// wire envelope with `sigVerify: false`, or a replay harness).
pub trait Simulator: Send + Sync {
    fn simulate(&self, sealed: &SealedV1) -> ArbResult<SimulationReport>;
}

/// Transport-level signed submission. Implementations own the signing
/// material; this trait receives only the sealed v1 message and returns the
/// signature of the submitted transaction.
pub trait Submitter: Send + Sync {
    /// Serializes and signs the sealed v1 envelope, returning the base64
    /// wire form used by both RPC submission and bundle dispatch. The
    /// required `AdmittedExecution` proves the risk gate admitted this exact
    /// message; only [`RiskGate`] can construct one.
    fn signed_wire(&self, _admitted: &AdmittedExecution, sealed: &SealedV1) -> ArbResult<String>;
    /// Submits the sealed v1 transaction and returns its signature.
    fn submit(&self, admitted: &AdmittedExecution, sealed: &SealedV1) -> ArbResult<Signature>;
    /// Sends the exact already-signed wire bytes that were journaled. The
    /// default preserves compatibility for deterministic test submitters.
    fn submit_signed_wire(
        &self,
        admitted: &AdmittedExecution,
        sealed: &SealedV1,
        wire_b64: &str,
    ) -> ArbResult<Signature> {
        let _ = (admitted, sealed, wire_b64);
        self.submit(admitted, sealed)
    }
    /// Extracts the first transaction signature from the exact signed V1 wire
    /// bytes. This allows durable bundle correlation before dispatch returns.
    fn signature_from_wire(&self, sealed: &SealedV1, wire_b64: &str) -> ArbResult<Signature> {
        let wire = BASE64
            .decode(wire_b64)
            .map_err(|e| ArbError::Executor(format!("signed V1 wire base64 decode failed: {e}")))?;
        if wire.len() != sealed.size_bytes {
            return Err(ArbError::Executor(format!(
                "signed V1 wire size mismatch: expected {}, received {}",
                sealed.size_bytes,
                wire.len()
            )));
        }
        let signature_bytes = usize::from(sealed.num_signatures)
            .checked_mul(64)
            .ok_or_else(|| ArbError::Executor("V1 signature byte count overflow".into()))?;
        if sealed.num_signatures == 0 || wire.len() < signature_bytes {
            return Err(ArbError::Executor(
                "signed V1 wire is missing signature tail".into(),
            ));
        }
        let start = wire.len() - signature_bytes;
        let first: [u8; 64] = wire
            .get(start..start + 64)
            .ok_or_else(|| ArbError::Executor("signed V1 first signature missing".into()))?
            .try_into()
            .map_err(|_| ArbError::Executor("signed V1 signature has invalid length".into()))?;
        Ok(Signature::from(first))
    }
}

/// Durable intent hook invoked after signing but before any network dispatch.
/// Implementations must synchronously persist the signature or reject submission.
pub trait SubmissionIntentSink: Send + Sync {
    fn before_dispatch(&self, signature: &str) -> ArbResult<()>;
    fn after_bundle_dispatch(&self, signature: &str, bundle_id: &str) -> ArbResult<()>;
}

/// Maximum number of transactions Jito accepts atomically inside one bundle.
pub const MAX_JITO_BUNDLE_TXS: usize = 5;

/// Decoded bundle status entry from Jito `getBundleStatuses` / `getInflightBundleStatuses`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JitoBundleStatus {
    pub bundle_id: String,
    pub confirmation_status: Option<String>,
    pub slot: Option<u64>,
    pub err: Option<serde_json::Value>,
    pub transactions: Vec<String>,
}

/// Transport-level Jito bundle dispatch. Receives the already-signed base64
/// v1 envelope and submits it as a single-transaction bundle; the returned
/// string is the bundle id (`received` does not imply `landed`; status must
/// be polled via `getBundleStatuses`).
pub trait BundleDispatcher: Send + Sync {
    fn dispatch(&self, tx_b64: &str) -> ArbResult<String>;
}

/// Jito bundle dispatcher with version-aware routing:
/// - <= 1,232 bytes: established Block Engine path (keeps small bundles unchanged).
/// - v1 > 1,232 and <= 4,096 bytes: allowlisted BAM DBI JSON-RPC path.
/// - legacy/v0 > 1,232 or any transaction > 4,096: reject before network I/O.
pub struct JitoBundleDispatcher {
    block_engine_url: String,
    fallback_block_engine_urls: Vec<String>,
    dbi: Option<JitoDbiEndpoint>,
    agent: ureq::Agent,
}

struct JitoDbiEndpoint {
    url: String,
    auth_uuid: String,
}

fn redacted_endpoint(url: &str) -> String {
    let without_query = url
        .split('?')
        .next()
        .unwrap_or(url)
        .split('#')
        .next()
        .unwrap_or(url);
    let (scheme, rest) = without_query
        .split_once("://")
        .unwrap_or(("https", without_query));
    let authority = rest.split('/').next().unwrap_or("unknown");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    format!("{scheme}://{host}")
}

fn redacted_transport_error(url: &str, error: impl std::fmt::Display) -> String {
    error.to_string().replace(url, &redacted_endpoint(url))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JitoBundleRoute {
    BlockEngine,
    BamDbi,
}

fn classify_bundle_wire(wire: &[u8]) -> ArbResult<JitoBundleRoute> {
    let is_v1 = wire.first() == Some(&0x81);
    let max_size = if is_v1 { 4_096 } else { 1_232 };
    if wire.is_empty() || wire.len() > max_size {
        return Err(ArbError::Executor(format!(
            "Jito transaction size/version mismatch: {} bytes; {} transaction limit is {max_size}",
            wire.len(),
            if is_v1 { "v1" } else { "legacy/v0" }
        )));
    }
    Ok(if wire.len() > 1_232 {
        JitoBundleRoute::BamDbi
    } else {
        JitoBundleRoute::BlockEngine
    })
}

impl JitoBundleDispatcher {
    pub fn new(block_engine_url: String) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .max_redirects(0)
            .timeout_global(Some(std::time::Duration::from_secs(5)))
            .build()
            .into();
        Self {
            block_engine_url,
            fallback_block_engine_urls: Vec::new(),
            dbi: None,
            agent,
        }
    }

    /// Configures ordered regional fallback Jito Block Engine URLs (Phase 5 §10.1).
    pub fn with_fallback_urls(mut self, urls: Vec<String>) -> Self {
        self.fallback_block_engine_urls = urls
            .into_iter()
            .filter(|u| !u.trim().is_empty() && u != &self.block_engine_url)
            .collect();
        self
    }

    /// Enables the separate DBI credential/endpoint for large v1 bundles.
    /// A Block Engine UUID is not interchangeable with a DBI UUID.
    pub fn with_dbi(mut self, url: String, auth_uuid: String) -> Self {
        self.dbi = Some(JitoDbiEndpoint { url, auth_uuid });
        self
    }

    fn send_bundle(
        &self,
        url: &str,
        txs_b64: &[&str],
        auth_uuid: Option<&str>,
    ) -> ArbResult<String> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "sendBundle",
            "params": [txs_b64, {"encoding": "base64"}],
        });
        let mut request = self
            .agent
            .post(url)
            .header("content-type", "application/json");
        if let Some(uuid) = auth_uuid {
            request = request.header("x-jito-auth", uuid);
        }
        let response = request.send_json(&body).map_err(|e| {
            ArbError::Executor(format!(
                "Jito sendBundle transport error: {}",
                redacted_transport_error(url, e)
            ))
        })?;
        if !response.status().is_success() {
            return Err(ArbError::Executor(format!(
                "Jito sendBundle HTTP status {}",
                response.status()
            )));
        }
        let response: serde_json::Value = response.into_body().read_json().map_err(|e| {
            ArbError::Executor(format!("Jito sendBundle response decode error: {e}"))
        })?;
        if let Some(err) = response.get("error") {
            return Err(ArbError::Executor(format!(
                "Jito sendBundle RPC error: {err}"
            )));
        }
        response
            .get("result")
            .and_then(|r| r.as_str())
            .map(str::to_owned)
            .ok_or_else(|| {
                ArbError::Executor("Jito sendBundle response missing bundle ID".to_string())
            })
    }

    fn post_jito_json(
        &self,
        url: &str,
        body: &serde_json::Value,
        auth_uuid: Option<&str>,
        method: &str,
    ) -> ArbResult<serde_json::Value> {
        let mut request = self
            .agent
            .post(url)
            .header("content-type", "application/json");
        if let Some(uuid) = auth_uuid {
            request = request.header("x-jito-auth", uuid);
        }
        let response = request.send_json(body).map_err(|e| {
            ArbError::Executor(format!(
                "Jito {method} transport error: {}",
                redacted_transport_error(url, e)
            ))
        })?;
        if !response.status().is_success() {
            return Err(ArbError::Executor(format!(
                "Jito {method} HTTP status {}",
                response.status()
            )));
        }
        let parsed: serde_json::Value = response
            .into_body()
            .read_json()
            .map_err(|e| ArbError::Executor(format!("Jito {method} response decode error: {e}")))?;
        if let Some(err) = parsed.get("error") {
            return Err(ArbError::Executor(format!(
                "Jito {method} RPC error: {err}"
            )));
        }
        Ok(parsed)
    }

    /// Dispatch a multi-transaction bundle (`1..=5` transactions), enforcing
    /// Jito's 5-tx atomicity limit and version/size packet caps before I/O.
    pub fn dispatch_bundle(&self, txs_b64: &[&str]) -> ArbResult<String> {
        if txs_b64.is_empty() {
            return Err(ArbError::Executor(
                "Jito bundle must contain at least 1 transaction".into(),
            ));
        }
        if txs_b64.len() > MAX_JITO_BUNDLE_TXS {
            return Err(ArbError::Executor(format!(
                "Jito bundle has {} transactions exceeding max {MAX_JITO_BUNDLE_TXS}",
                txs_b64.len()
            )));
        }
        let mut route = JitoBundleRoute::BlockEngine;
        let mut max_len = 0usize;
        for tx_b64 in txs_b64 {
            let wire = BASE64.decode(tx_b64).map_err(|e| {
                ArbError::Executor(format!("signed transaction is not valid base64: {e}"))
            })?;
            max_len = max_len.max(wire.len());
            if classify_bundle_wire(&wire)? == JitoBundleRoute::BamDbi {
                route = JitoBundleRoute::BamDbi;
            }
        }
        match route {
            JitoBundleRoute::BlockEngine => {
                let mut last_err = self.send_bundle(&self.block_engine_url, txs_b64, None);
                if last_err.is_ok() {
                    return last_err;
                }
                for fallback in &self.fallback_block_engine_urls {
                    match self.send_bundle(fallback, txs_b64, None) {
                        Ok(id) => return Ok(id),
                        Err(err) => last_err = Err(err),
                    }
                }
                last_err
            }
            JitoBundleRoute::BamDbi => {
                let dbi = self.dbi.as_ref().ok_or_else(|| ArbError::Executor(format!(
                    "{max_len}-byte v1 transaction requires BAM DBI; configure JITO_DBI_URL and JITO_DBI_UUID. The Block Engine small-packet route remains limited to 1232 bytes"
                )))?;
                self.send_bundle(&dbi.url, txs_b64, Some(&dbi.auth_uuid))
            }
        }
    }

    /// Query `getTipAccounts` from the configured Block Engine URL (with fallbacks).
    pub fn get_tip_accounts(&self) -> ArbResult<Vec<solana_pubkey::Pubkey>> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "getTipAccounts",
            "params": []
        });
        let mut urls = vec![self.block_engine_url.as_str()];
        urls.extend(self.fallback_block_engine_urls.iter().map(String::as_str));
        let mut last_err = None;
        for url in urls {
            match self.post_jito_json(url, &body, None, "getTipAccounts") {
                Ok(val) => {
                    let arr = val
                        .get("result")
                        .and_then(|r| r.as_array())
                        .ok_or_else(|| {
                            ArbError::Executor("Jito getTipAccounts missing result array".into())
                        })?;
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        let s = item.as_str().ok_or_else(|| {
                            ArbError::Executor("Jito getTipAccounts non-string entry".into())
                        })?;
                        let pk: solana_pubkey::Pubkey = s.parse().map_err(|e| {
                            ArbError::Executor(format!(
                                "Jito getTipAccounts invalid pubkey {s}: {e}"
                            ))
                        })?;
                        out.push(pk);
                    }
                    return Ok(out);
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| ArbError::Executor("no Jito endpoints configured".into())))
    }

    /// Query `getBundleStatuses` for landed/finalized status tracking.
    pub fn get_bundle_statuses(&self, bundle_ids: &[&str]) -> ArbResult<Vec<JitoBundleStatus>> {
        self.query_bundle_statuses("getBundleStatuses", bundle_ids)
    }

    /// Query `getInflightBundleStatuses` for recent/in-flight bundle tracking.
    pub fn get_inflight_bundle_statuses(
        &self,
        bundle_ids: &[&str],
    ) -> ArbResult<Vec<JitoBundleStatus>> {
        self.query_bundle_statuses("getInflightBundleStatuses", bundle_ids)
    }

    fn query_bundle_statuses(
        &self,
        method: &str,
        bundle_ids: &[&str],
    ) -> ArbResult<Vec<JitoBundleStatus>> {
        if bundle_ids.is_empty() {
            return Ok(Vec::new());
        }
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": [bundle_ids]
        });
        let val = self.post_jito_json(&self.block_engine_url, &body, None, method)?;
        let entries = val
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(|v| v.as_array())
            .ok_or_else(|| {
                ArbError::Executor(format!("Jito {method} missing result.value array"))
            })?;
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            let bundle_id = entry
                .get("bundle_id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
            let confirmation_status = entry
                .get("confirmation_status")
                .or_else(|| entry.get("status"))
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            let slot = entry
                .get("slot")
                .or_else(|| entry.get("landed_slot"))
                .and_then(|v| v.as_u64());
            let err = entry.get("err").filter(|v| !v.is_null()).cloned();
            let transactions = entry
                .get("transactions")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            out.push(JitoBundleStatus {
                bundle_id,
                confirmation_status,
                slot,
                err,
                transactions,
            });
        }
        Ok(out)
    }
}

impl BundleDispatcher for JitoBundleDispatcher {
    fn dispatch(&self, tx_b64: &str) -> ArbResult<String> {
        self.dispatch_bundle(&[tx_b64])
    }
}

/// Transport-level blockhash context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockhashContext {
    pub hash: solana_sdk::hash::Hash,
    pub last_valid_block_height: u64,
}

pub trait BlockhashSource: Send + Sync {
    fn latest_blockhash(&self) -> ArbResult<BlockhashContext>;
    fn block_height(&self) -> ArbResult<u64>;
}

/// What the current configuration permits for one candidate transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LandingDecision {
    LiveSubmit,
    SimulateOnly { reason: &'static str },
}

/// Mode-based submission policy (docs/09 mode ladder).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionPolicy {
    pub app_mode: AppMode,
    pub enable_live_submit: bool,
}

impl ExecutionPolicy {
    pub fn decide(&self) -> LandingDecision {
        // Fail closed: live submission requires BOTH an app mode on the live
        // rung of the ladder AND an explicit configuration opt-in. ReadOnly,
        // Shadow, and any disabled config stay simulation-only. The kill
        // switch, risk admission, signer policy, and blockhash margin still
        // reject a live attempt downstream.
        if !self.enable_live_submit {
            return LandingDecision::SimulateOnly {
                reason: "live submission disabled by configuration",
            };
        }
        if !self.app_mode.allows_live_submission() {
            return LandingDecision::SimulateOnly {
                reason: "app mode does not allow live submission",
            };
        }
        LandingDecision::LiveSubmit
    }
}

pub mod engine;
pub mod funnel;
pub mod landing;
pub mod loop_eval;
pub mod metrics;
pub mod priority_fee;

pub use funnel::{DiscoveryFunnel, DiscoveryFunnelSnapshot};
pub use loop_eval::{LoopEvaluationOutcome, PreparedLoop};

/// Terminal result of one execution attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionOutcome {
    Submitted {
        signature: String,
        units_consumed: u64,
    },
    BundleSubmitted {
        bundle_id: String,
        signature: String,
        units_consumed: u64,
    },
    SimulatedOnly {
        units_consumed: u64,
        reason: String,
    },
}

/// Minimum block height margin required between the current height and the
/// blockhash expiry before a submission is considered safe.
pub const MIN_BLOCKHASH_MARGIN: u64 = 2;

/// Simulation-first executor.
pub struct Executor {
    pub policy: ExecutionPolicy,
    pub simulator: Box<dyn Simulator>,
    pub submitter: Option<Box<dyn Submitter>>,
    pub bundle_dispatcher: Option<Box<dyn BundleDispatcher>>,
    pub submission_intent_sink: Option<std::sync::Arc<dyn SubmissionIntentSink>>,
    pub signer_policy: Option<arb_tx::SignerPolicy>,
    pub min_blockhash_margin: u64,
    pub kill_switch: KillSwitch,
}

impl Executor {
    pub fn new(
        policy: ExecutionPolicy,
        simulator: Box<dyn Simulator>,
        submitter: Option<Box<dyn Submitter>>,
        kill_switch: KillSwitch,
    ) -> Self {
        Self {
            policy,
            simulator,
            submitter,
            bundle_dispatcher: None,
            submission_intent_sink: None,
            signer_policy: None,
            min_blockhash_margin: MIN_BLOCKHASH_MARGIN,
            kill_switch,
        }
    }

    /// Configures the minimum blockhash validity margin (C10).
    pub fn with_min_blockhash_margin(mut self, margin: u64) -> Self {
        self.min_blockhash_margin = margin.max(1);
        self
    }

    /// Installs the pre-signing allowlist policy enforced before any key touches the tx.
    pub fn with_signer_policy(mut self, policy: arb_tx::SignerPolicy) -> Self {
        self.signer_policy = Some(policy);
        self
    }

    /// Attaches a Jito bundle dispatcher; when set, live submissions are
    /// routed as bundles instead of plain RPC sends.
    pub fn with_bundle_dispatcher(mut self, dispatcher: Box<dyn BundleDispatcher>) -> Self {
        self.bundle_dispatcher = Some(dispatcher);
        self
    }

    /// Installs the durable pre-dispatch journal hook. Live submission is
    /// rejected if the hook cannot synchronously persist the signed tx id.
    pub fn with_submission_intent_sink(
        mut self,
        sink: std::sync::Arc<dyn SubmissionIntentSink>,
    ) -> Self {
        self.submission_intent_sink = Some(sink);
        self
    }

    /// Run the full pre-submission pipeline for one composed transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        &self,
        plan: &ArbPlan,
        view: &SnapshotView,
        head_slot: u64,
        _composed: &ComposedFlashArb,
        sealed: &SealedV1,
        blockhash: &BlockhashContext,
        block_height: u64,
        risk: &arb_config::RiskConfig,
    ) -> ArbResult<ExecutionOutcome> {
        let message_hash = solana_sdk::hash::hash(&sealed.unsigned_wire()).to_bytes();
        let admitted = RiskGate::new(risk, &self.kill_switch).admit_for_execution(
            plan,
            view,
            head_slot,
            message_hash,
        )?;
        let verify_intact = |admitted: &AdmittedExecution| -> ArbResult<()> {
            let current = solana_sdk::hash::hash(&sealed.unsigned_wire()).to_bytes();
            admitted.verify_message_hash(&current)
        };

        let remaining_valid_height = blockhash
            .last_valid_block_height
            .saturating_sub(block_height);
        if remaining_valid_height < self.min_blockhash_margin {
            return Err(ArbError::Executor(format!(
                "blockhash margin unsafe: {} valid heights remaining below required margin {}",
                remaining_valid_height, self.min_blockhash_margin
            )));
        }

        let remaining_valid_height = blockhash
            .last_valid_block_height
            .saturating_sub(block_height);
        if remaining_valid_height < self.min_blockhash_margin {
            return Err(ArbError::Executor(format!(
                "blockhash margin unsafe: {} valid heights remaining below required margin {}",
                remaining_valid_height, self.min_blockhash_margin
            )));
        }

        let report = self
            .simulator
            .simulate(sealed)
            .map_err(|e| ArbError::Simulation(SimulationError::Failed(e.to_string())))?;
        if report.units_consumed > u64::from(risk.compute_unit_limit) {
            return Err(ArbError::Simulation(SimulationError::Failed(format!(
                "measured compute units {} exceed the execution compute-unit limit {}",
                report.units_consumed, risk.compute_unit_limit
            ))));
        }

        match self.policy.decide() {
            LandingDecision::LiveSubmit => {
                let submitter = self.submitter.as_ref().ok_or_else(|| {
                    ArbError::Executor(
                        "live submission enabled but no submitter is configured".into(),
                    )
                })?;
                let policy = self.signer_policy.as_ref().ok_or_else(|| {
                    ArbError::Risk(arb_errors::RiskRejection::SignerPolicyViolation(
                        "live submission attempted with no signer policy installed".into(),
                    ))
                })?;
                policy.validate(sealed, &_composed.instructions)?;
                if let Some(dispatcher) = &self.bundle_dispatcher {
                    verify_intact(&admitted)?;
                    let tx_b64 = submitter.signed_wire(&admitted, sealed)?;
                    let signature = submitter.signature_from_wire(sealed, &tx_b64)?.to_string();
                    if let Some(sink) = &self.submission_intent_sink {
                        sink.before_dispatch(&signature)?;
                    }
                    let bundle_id = dispatcher.dispatch(&tx_b64)?;
                    if let Some(sink) = &self.submission_intent_sink {
                        sink.after_bundle_dispatch(&signature, &bundle_id)?;
                    }
                    return Ok(ExecutionOutcome::BundleSubmitted {
                        bundle_id,
                        signature,
                        units_consumed: report.units_consumed,
                    });
                }
                verify_intact(&admitted)?;
                let wire = submitter.signed_wire(&admitted, sealed)?;
                let expected_signature = submitter.signature_from_wire(sealed, &wire)?;
                if let Some(sink) = &self.submission_intent_sink {
                    sink.before_dispatch(&expected_signature.to_string())?;
                }
                let signature = submitter.submit_signed_wire(&admitted, sealed, &wire)?;
                if signature != expected_signature {
                    return Err(ArbError::Executor("submitted transaction signature differs from the durably journaled signed V1 payload".into()));
                }
                Ok(ExecutionOutcome::Submitted {
                    signature: signature.to_string(),
                    units_consumed: report.units_consumed,
                })
            }
            LandingDecision::SimulateOnly { reason } => Ok(ExecutionOutcome::SimulatedOnly {
                units_consumed: report.units_consumed,
                reason: reason.to_string(),
            }),
        }
    }

    /// Re-usable guard for callers that only want risk admission.
    pub fn admit_only(
        &self,
        plan: &ArbPlan,
        view: &SnapshotView,
        head_slot: u64,
        risk: &arb_config::RiskConfig,
        max_staleness_slots: u64,
    ) -> ArbResult<()> {
        let _ = max_staleness_slots;
        RiskGate::new(risk, &self.kill_switch).admit_with_staleness_limit(
            plan,
            view,
            head_slot,
            max_staleness_slots,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::UnixTimestampNs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    struct MockSimulator {
        units: u64,
        fail: bool,
        calls: Arc<AtomicUsize>,
    }

    impl Simulator for MockSimulator {
        fn simulate(&self, _sealed: &SealedV1) -> ArbResult<SimulationReport> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err(ArbError::Simulation(SimulationError::Failed(
                    "insufficient funds".into(),
                )));
            }
            Ok(SimulationReport {
                units_consumed: self.units,
                logs: vec!["Program LBUZ... success".into()],
            })
        }
    }

    struct MockSubmitter {
        calls: Arc<AtomicUsize>,
    }

    impl Submitter for MockSubmitter {
        fn signed_wire(
            &self,
            _admitted: &AdmittedExecution,
            sealed: &SealedV1,
        ) -> ArbResult<String> {
            let mut wire = sealed.unsigned_wire();
            let count = usize::from(sealed.num_signatures);
            let start = wire.len().saturating_sub(count * 64);
            for chunk in wire[start..].chunks_exact_mut(64) {
                chunk.copy_from_slice(&[7u8; 64]);
            }
            Ok(BASE64.encode(wire))
        }
        fn submit(
            &self,
            _admitted: &AdmittedExecution,
            _sealed: &SealedV1,
        ) -> ArbResult<Signature> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Signature::from([7u8; 64]))
        }
    }

    fn policy(app_mode: AppMode, live: bool) -> ExecutionPolicy {
        ExecutionPolicy {
            app_mode,
            enable_live_submit: live,
        }
    }

    fn sealed() -> SealedV1 {
        sealed_with_instruction_data(0)
    }

    fn sealed_with_instruction_data(data_len: usize) -> SealedV1 {
        use arb_tx::{seal_message_v1, TxConstraints, V1Budget, TX_V1_MAX_SIZE};
        use solana_instruction::Instruction;

        let payer = solana_pubkey::Pubkey::new_unique();
        let instructions = vec![Instruction {
            program_id: solana_sdk::sysvar::clock::ID,
            accounts: vec![solana_instruction::AccountMeta::new_readonly(payer, false)],
            data: vec![7; data_len],
        }];
        let budget = V1Budget {
            compute_unit_limit: 100_000,
            loaded_accounts_data_size_limit: 64 * 1024 * 1024,
            priority_fee_lamports: 0,
            heap_size: None,
        };
        let constraints = TxConstraints {
            max_priority_fee_lamports: 1_000_000,
            max_tip_lamports: 1_000_000,
            max_message_size: TX_V1_MAX_SIZE,
        };
        seal_message_v1(
            &payer,
            &instructions,
            &budget,
            solana_sdk::hash::Hash::new_unique(),
            &constraints,
        )
        .expect("sealed v1 fixture")
    }

    /// A coherent live fixture: one SystemProgram tip transfer, a matching
    /// composed instruction list, and a signer policy that accepts exactly
    /// this tip. Used by every test that exercises the live-submit path.
    fn live_fixture() -> (ComposedFlashArb, SealedV1, arb_tx::SignerPolicy) {
        use arb_tx::{seal_message_v1, TxConstraints, V1Budget, TX_V1_MAX_SIZE};

        let payer = solana_pubkey::Pubkey::new_unique();
        let tip = solana_pubkey::Pubkey::new_unique();
        let instructions = vec![solana_sdk::system_instruction::transfer(
            &payer, &tip, 1_000,
        )];
        let budget = V1Budget {
            compute_unit_limit: 100_000,
            loaded_accounts_data_size_limit: 64 * 1024 * 1024,
            priority_fee_lamports: 10_000,
            heap_size: None,
        };
        let constraints = TxConstraints {
            max_priority_fee_lamports: 1_000_000,
            max_tip_lamports: 1_000_000,
            max_message_size: TX_V1_MAX_SIZE,
        };
        let sealed_tx = seal_message_v1(
            &payer,
            &instructions,
            &budget,
            solana_sdk::hash::Hash::new_unique(),
            &constraints,
        )
        .expect("live fixture seals");
        let composed = ComposedFlashArb {
            instructions: instructions.clone(),
            borrow_index: 1,
            priority_fee_lamports: 10_000,
            tip_lamports: 1_000,
            network_fee_lamports: 5_000,
        };
        let signer_policy = arb_tx::SignerPolicy {
            allowed_programs: vec![],
            allowed_tip_accounts: vec![tip],
            max_tx_value_lamports: 1_000_000,
            max_priority_fee_lamports: 1_000_000,
            max_tip_lamports: 1_000_000,
        };
        (composed, sealed_tx, signer_policy)
    }

    /// Large-v1 variant of [`live_fixture`]: the tip transfer plus one large
    /// padded instruction from a single allowlisted program, so the sealed
    /// envelope crosses the 1232-byte DBI threshold.
    fn live_fixture_large() -> (ComposedFlashArb, SealedV1, arb_tx::SignerPolicy) {
        use arb_tx::{seal_message_v1, TxConstraints, V1Budget, TX_V1_MAX_SIZE};
        use solana_instruction::Instruction;

        let payer = solana_pubkey::Pubkey::new_unique();
        let tip = solana_pubkey::Pubkey::new_unique();
        let large_prog = solana_pubkey::Pubkey::new_unique();
        let instructions = vec![
            solana_sdk::system_instruction::transfer(&payer, &tip, 1_000),
            Instruction::new_with_bytes(large_prog, &vec![7u8; 1_360], vec![]),
        ];
        let budget = V1Budget {
            compute_unit_limit: 100_000,
            loaded_accounts_data_size_limit: 64 * 1024 * 1024,
            priority_fee_lamports: 10_000,
            heap_size: None,
        };
        let constraints = TxConstraints {
            max_priority_fee_lamports: 1_000_000,
            max_tip_lamports: 1_000_000,
            max_message_size: TX_V1_MAX_SIZE,
        };
        let sealed_tx = seal_message_v1(
            &payer,
            &instructions,
            &budget,
            solana_sdk::hash::Hash::new_unique(),
            &constraints,
        )
        .expect("large live fixture seals");
        let composed = ComposedFlashArb {
            instructions: instructions.clone(),
            borrow_index: 1,
            priority_fee_lamports: 10_000,
            tip_lamports: 1_000,
            network_fee_lamports: 10_000,
        };
        let signer_policy = arb_tx::SignerPolicy {
            allowed_programs: vec![large_prog],
            allowed_tip_accounts: vec![tip],
            max_tx_value_lamports: 1_000_000,
            max_priority_fee_lamports: 1_000_000,
            max_tip_lamports: 1_000_000,
        };
        (composed, sealed_tx, signer_policy)
    }

    fn blockhash_ctx() -> BlockhashContext {
        BlockhashContext {
            hash: solana_sdk::hash::Hash::new_unique(),
            last_valid_block_height: 1_000,
        }
    }

    fn risk() -> arb_config::RiskConfig {
        arb_config::RiskConfig::default()
    }

    #[test]
    fn mode_ladder_gates_live_submission() {
        for mode in [AppMode::ReadOnly, AppMode::Shadow] {
            for live in [false, true] {
                assert!(
                    matches!(
                        policy(mode, live).decide(),
                        LandingDecision::SimulateOnly { .. }
                    ),
                    "{mode:?} with live={live} must never decide live submit"
                );
            }
        }
        for mode in [AppMode::Canary, AppMode::Production] {
            assert!(matches!(
                policy(mode, false).decide(),
                LandingDecision::SimulateOnly { .. }
            ));
            assert_eq!(policy(mode, true).decide(), LandingDecision::LiveSubmit);
        }
    }

    #[test]
    fn unsafe_landing_window_blocks_before_simulation() {
        let calls = Arc::new(AtomicUsize::new(0));
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::clone(&calls),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&calls),
            })),
            KillSwitch::new(),
        );
        let result = exec.execute(
            &test_plan(),
            &empty_view(),
            1,
            &test_composed(),
            &sealed(),
            &blockhash_ctx(),
            999,
            &risk(),
        );
        let err =
            result.expect_err("blockhash within the safety margin must block before simulation");
        assert!(
            err.to_string().contains("blockhash margin unsafe"),
            "unexpected error: {err}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no simulator call");
    }

    #[test]
    fn kill_switch_blocks_before_any_transport_call() {
        let calls = Arc::new(AtomicUsize::new(0));
        let ks = KillSwitch::new();
        ks.engage("test");
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::clone(&calls),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&calls),
            })),
            ks,
        );
        let result = exec.execute(
            &test_plan(),
            &empty_view(),
            1,
            &test_composed(),
            &sealed(),
            &blockhash_ctx(),
            1,
            &risk(),
        );
        let err = result.expect_err("kill switch must block before simulator/submitter");
        assert!(
            err.to_string().contains("kill switch"),
            "unexpected error: {err}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn simulation_failure_is_typed_and_blocks_submission() {
        let calls = Arc::new(AtomicUsize::new(0));
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: true,
                calls: Arc::clone(&calls),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&calls),
            })),
            KillSwitch::new(),
        );
        let err = exec
            .execute(
                &test_plan(),
                &empty_view(),
                1,
                &test_composed(),
                &sealed(),
                &blockhash_ctx(),
                1,
                &risk(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("simulation failed"), "{err}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "simulated once");
    }

    #[test]
    fn compute_unit_overrun_is_rejected_fail_closed() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (composed, sealed_tx, signer_policy) = live_fixture();
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 2_000_000,
                fail: false,
                calls: Arc::clone(&calls),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&calls),
            })),
            KillSwitch::new(),
        )
        .with_signer_policy(signer_policy);
        let error = exec
            .execute(
                &test_plan(),
                &empty_view(),
                1,
                &composed,
                &sealed_tx,
                &blockhash_ctx(),
                1,
                &risk(),
            )
            .expect_err(
                "measured compute units above the execution limit must reject before submission",
            );
        assert!(matches!(error, ArbError::Simulation(_)), "got {error:?}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "simulation ran exactly once and no submission followed"
        );
    }

    #[test]
    fn shadow_mode_stays_simulation_only() {
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let sim_calls = Arc::new(AtomicUsize::new(0));
        let exec = Executor::new(
            policy(AppMode::Shadow, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::clone(&sim_calls),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&submit_calls),
            })),
            KillSwitch::new(),
        );
        let outcome = exec
            .execute(
                &test_plan(),
                &empty_view(),
                1,
                &test_composed(),
                &sealed(),
                &blockhash_ctx(),
                1,
                &risk(),
            )
            .expect("simulation completes");
        match outcome {
            ExecutionOutcome::SimulatedOnly {
                units_consumed,
                reason,
            } => {
                assert_eq!(units_consumed, 100);
                assert_eq!(reason, "app mode does not allow live submission");
            }
            ExecutionOutcome::Submitted { .. } => panic!("shadow mode must never submit"),
            ExecutionOutcome::BundleSubmitted { .. } => panic!("shadow mode must never dispatch"),
        }
        assert_eq!(
            submit_calls.load(Ordering::SeqCst),
            0,
            "no submit in shadow"
        );
        assert_eq!(sim_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn live_submit_without_signer_policy_fails_closed() {
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let (composed, sealed_tx, _policy) = live_fixture();
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&submit_calls),
            })),
            KillSwitch::new(),
        );
        let err = exec
            .execute(
                &test_plan(),
                &empty_view(),
                1,
                &composed,
                &sealed_tx,
                &blockhash_ctx(),
                1,
                &risk(),
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("no signer policy"),
            "unexpected error: {err}"
        );
        assert_eq!(submit_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn canary_mode_submits_after_simulation() {
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let (composed, sealed_tx, signer_policy) = live_fixture();
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&submit_calls),
            })),
            KillSwitch::new(),
        )
        .with_signer_policy(signer_policy);
        let outcome = exec
            .execute(
                &test_plan(),
                &empty_view(),
                1,
                &composed,
                &sealed_tx,
                &blockhash_ctx(),
                1,
                &risk(),
            )
            .expect("submitted");
        match outcome {
            ExecutionOutcome::Submitted { signature, .. } => {
                assert_eq!(signature, Signature::from([7u8; 64]).to_string());
            }
            ExecutionOutcome::BundleSubmitted { .. } => panic!("canary must submit via RPC"),
            ExecutionOutcome::SimulatedOnly { .. } => panic!("canary must submit"),
        }
        assert_eq!(submit_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn live_submit_without_submitter_is_a_typed_error() {
        let exec = Executor::new(
            policy(AppMode::Production, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            None,
            KillSwitch::new(),
        );
        let err = exec
            .execute(
                &test_plan(),
                &empty_view(),
                1,
                &test_composed(),
                &sealed(),
                &blockhash_ctx(),
                1,
                &risk(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("no submitter"), "{err}");
    }

    struct MockDispatcher {
        calls: Arc<AtomicUsize>,
    }

    impl BundleDispatcher for MockDispatcher {
        fn dispatch(&self, tx_b64: &str) -> ArbResult<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let wire = BASE64
                .decode(tx_b64)
                .expect("dispatcher receives valid base64 signed wire");
            assert!(
                wire.starts_with(&[0x81]),
                "dispatcher receives a v1 wire payload"
            );
            assert!(
                wire.ends_with(&[7u8; 64]),
                "dispatcher receives the signed signature tail"
            );
            Ok("bundle-abc".to_string())
        }
    }

    #[test]
    fn jito_transport_errors_redact_path_query_and_userinfo() {
        let url = "https://user:password@dbi.example/api/secret?auth=query-secret";
        let error = format!("connection failed for {url}");
        let redacted = redacted_transport_error(url, error);
        assert!(redacted.contains("https://dbi.example"));
        assert!(!redacted.contains("password"));
        assert!(!redacted.contains("/api/secret"));
        assert!(!redacted.contains("query-secret"));
    }

    #[test]
    fn jito_transaction_size_limits_follow_wire_version() {
        assert_eq!(
            classify_bundle_wire(&vec![0x81; 1_232]).unwrap(),
            JitoBundleRoute::BlockEngine
        );
        assert_eq!(
            classify_bundle_wire(&vec![0x81; 1_233]).unwrap(),
            JitoBundleRoute::BamDbi
        );
        assert_eq!(
            classify_bundle_wire(&vec![0x81; 4_096]).unwrap(),
            JitoBundleRoute::BamDbi
        );
        assert_eq!(
            classify_bundle_wire(&vec![1; 1_232]).unwrap(),
            JitoBundleRoute::BlockEngine
        );
        assert!(classify_bundle_wire(&vec![1; 1_233]).is_err());
        assert!(classify_bundle_wire(&vec![0x81; 4_097]).is_err());
        assert!(classify_bundle_wire(&[]).is_err());
    }

    #[test]
    fn large_v1_uses_authenticated_dbi_json_rpc() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let wire = vec![0x81; 1_400];
        let expected_wire = wire.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1_024];
            let header_end = loop {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
                if let Some(index) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break index;
                }
            };
            let headers = String::from_utf8(request[..header_end].to_vec()).unwrap();
            assert!(
                headers.lines().any(|line| {
                    line.split_once(':').is_some_and(|(name, value)| {
                        name.trim().eq_ignore_ascii_case("x-jito-auth")
                            && value.trim() == "dbi-test-secret"
                    })
                }),
                "DBI auth header missing from request: {headers:?}"
            );
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            let body_start = header_end + 4;
            while request.len() < body_start + content_length {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
            }
            let body: serde_json::Value =
                serde_json::from_slice(&request[body_start..body_start + content_length]).unwrap();
            assert_eq!(body["method"], "sendBundle");
            assert_eq!(body["params"][1]["encoding"], "base64");
            assert_eq!(
                BASE64
                    .decode(body["params"][0][0].as_str().unwrap())
                    .unwrap(),
                expected_wire
            );
            let response = r#"{"jsonrpc":"2.0","id":1,"result":"dbi-bundle-id"}"#;
            write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}", response.len()).unwrap();
        });
        let dispatcher = JitoBundleDispatcher::new("http://127.0.0.1:1/api/v1/bundles".into())
            .with_dbi(
                format!("http://{address}/api/v1/bundles"),
                "dbi-test-secret".into(),
            );
        let result = dispatcher.dispatch(&BASE64.encode(wire)).unwrap();
        assert_eq!(result, "dbi-bundle-id");
        server.join().unwrap();
    }

    #[test]
    fn small_v1_stays_on_block_engine_without_dbi_credential() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let wire = vec![0x81; 1_000];
        let expected_wire = wire.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1_024];
            let header_end = loop {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
                if let Some(index) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break index;
                }
            };
            let headers = String::from_utf8(request[..header_end].to_vec()).unwrap();
            assert!(!headers.to_ascii_lowercase().contains("x-jito-auth:"));
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            let body_start = header_end + 4;
            while request.len() < body_start + content_length {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
            }
            let body: serde_json::Value =
                serde_json::from_slice(&request[body_start..body_start + content_length]).unwrap();
            assert_eq!(body["method"], "sendBundle");
            assert_eq!(
                BASE64
                    .decode(body["params"][0][0].as_str().unwrap())
                    .unwrap(),
                expected_wire
            );
            let response = r#"{"jsonrpc":"2.0","id":1,"result":"block-engine-id"}"#;
            write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}", response.len()).unwrap();
        });
        let dispatcher = JitoBundleDispatcher::new(format!("http://{address}/api/v1/bundles"));
        assert_eq!(
            dispatcher.dispatch(&BASE64.encode(wire)).unwrap(),
            "block-engine-id"
        );
        server.join().unwrap();
    }

    #[test]
    fn jito_bundle_dispatcher_routes_supported_signed_wire_and_reports_bundle() {
        let dispatch_calls = Arc::new(AtomicUsize::new(0));
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let simulation_calls = Arc::new(AtomicUsize::new(0));
        let (composed, sealed_tx, signer_policy) = live_fixture();
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::clone(&simulation_calls),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&submit_calls),
            })),
            KillSwitch::new(),
        )
        .with_signer_policy(signer_policy)
        .with_bundle_dispatcher(Box::new(MockDispatcher {
            calls: Arc::clone(&dispatch_calls),
        }));

        assert!(sealed_tx.size_bytes <= 1_232);
        let outcome = exec
            .execute(
                &test_plan(),
                &empty_view(),
                1,
                &composed,
                &sealed_tx,
                &blockhash_ctx(),
                1,
                &risk(),
            )
            .expect("supported bundle");
        match outcome {
            ExecutionOutcome::BundleSubmitted {
                bundle_id,
                signature,
                units_consumed,
            } => {
                assert_eq!(bundle_id, "bundle-abc");
                assert_eq!(signature, Signature::from([7u8; 64]).to_string());
                assert_eq!(units_consumed, 100);
            }
            _ => panic!("supported transaction must route through Jito bundle dispatcher"),
        }
        assert_eq!(simulation_calls.load(Ordering::SeqCst), 1);
        assert_eq!(dispatch_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            submit_calls.load(Ordering::SeqCst),
            0,
            "no direct RPC fallback"
        );
    }

    #[test]
    fn executor_delegates_large_v1_to_size_aware_dispatcher() {
        let dispatch_calls = Arc::new(AtomicUsize::new(0));
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let simulation_calls = Arc::new(AtomicUsize::new(0));
        let (composed, large_v1, signer_policy) = live_fixture_large();
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::clone(&simulation_calls),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&submit_calls),
            })),
            KillSwitch::new(),
        )
        .with_signer_policy(signer_policy)
        .with_bundle_dispatcher(Box::new(MockDispatcher {
            calls: Arc::clone(&dispatch_calls),
        }));

        assert!(large_v1.size_bytes > 1_232);
        assert!(large_v1.size_bytes <= arb_tx::TX_V1_MAX_SIZE);
        let outcome = exec
            .execute(
                &test_plan(),
                &empty_view(),
                1,
                &composed,
                &large_v1,
                &blockhash_ctx(),
                1,
                &risk(),
            )
            .expect("transport dispatcher decides whether DBI supports the full v1 wire");
        assert!(matches!(outcome, ExecutionOutcome::BundleSubmitted { .. }));
        assert_eq!(simulation_calls.load(Ordering::SeqCst), 1);
        assert_eq!(dispatch_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            submit_calls.load(Ordering::SeqCst),
            0,
            "no silent RPC fallback"
        );
    }

    fn test_plan() -> ArbPlan {
        use arb_protocol_interface::{FlashLoanTerms, ProtocolQuote};
        use arb_types::{FeeLedger, QuoteProvenance, SwapForY};
        use solana_pubkey::Pubkey;

        let provenance = QuoteProvenance {
            slot: arb_types::Slot(1),
            provider: arb_types::ProviderId::new("test"),
            account_digests: vec![],
            computed_at_ns: UnixTimestampNs(0),
        };
        let quote = ProtocolQuote {
            amount_out: 1,
            consumed_input: 1,
            fee: 0,
            fee_mint: Pubkey::default(),
            protocol_fee: 0,
            creator_fee: 0,
            creator_fee_mint: Pubkey::default(),
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            execution_price_x64: None,
            price_impact_bps: None,
            next_initialized_tick: None,
            swap_for_y: SwapForY::X_TO_Y,
            end_bin: None,
            traversed_aux_accounts: vec![],
            required_accounts: vec![],
            provenance: provenance.clone(),
        };
        let terms = FlashLoanTerms {
            principal: 1,
            repay_amount: 1,
            origination_fee: 0,
            mint: Pubkey::new_unique(),
            required_accounts: vec![],
            provenance,
        };
        ArbPlan {
            loop_def: arb_strategy::ArbLoop {
                flash_reserve: Pubkey::new_unique(),
                loan_mint: Pubkey::new_unique(),
                pool_a: Pubkey::new_unique(),
                pool_b: Pubkey::new_unique(),
            },
            loan_amount: 1,
            flash_terms: terms,
            leg_a: quote.clone(),
            leg_b: quote,
            leg_a_direction: arb_strategy::LegDirection {
                swap_for_y: SwapForY::X_TO_Y,
                input_mint: Pubkey::new_unique(),
                output_mint: Pubkey::new_unique(),
            },
            leg_b_direction: arb_strategy::LegDirection {
                swap_for_y: SwapForY::Y_TO_X,
                input_mint: Pubkey::new_unique(),
                output_mint: Pubkey::new_unique(),
            },
            total_repayment: 1,
            cost_lamports: 5_000,
            gross_profit_raw: 10,
            net_profit_raw: 9,
            fee_ledger: FeeLedger::new(),
            provenance: QuoteProvenance {
                slot: arb_types::Slot(1),
                provider: arb_types::ProviderId::new("test"),
                account_digests: vec![],
                computed_at_ns: UnixTimestampNs(0),
            },
        }
    }

    fn test_composed() -> ComposedFlashArb {
        ComposedFlashArb {
            instructions: vec![],
            borrow_index: 0,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            network_fee_lamports: 5_000,
        }
    }

    fn empty_view() -> SnapshotView {
        let key = solana_pubkey::Pubkey::new_unique();
        SnapshotView::new(
            arb_types::ClockContext {
                slot: arb_types::Slot(1),
                epoch: 0,
                unix_timestamp: 0,
            },
            std::collections::HashMap::from([(
                key,
                arb_types::AccountSnapshot {
                    pubkey: key,
                    owner: solana_pubkey::Pubkey::new_unique(),
                    data: Arc::from(&[0u8; 8][..]),
                    slot: arb_types::Slot(1),
                    write_version: arb_types::WriteVersion(1),
                    provider: arb_types::ProviderId::new("test"),
                    received_at_ns: UnixTimestampNs(0),
                },
            )]),
        )
    }

    #[test]
    fn jito_bundle_rejects_empty_and_over_five_txs_and_parses_tip_and_statuses() {
        let dispatcher = JitoBundleDispatcher::new("http://127.0.0.1:9".into());
        assert!(dispatcher.dispatch_bundle(&[]).is_err());
        let tx_b64 = BASE64.encode(vec![0x81u8; 200]);
        let six = vec![tx_b64.as_str(); 6];
        let err = dispatcher.dispatch_bundle(&six).unwrap_err();
        assert!(err.to_string().contains("exceeding max 5"), "{err}");

        let tip_key = solana_pubkey::Pubkey::new_unique();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for idx in 0..3 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                let header_end = loop {
                    let read = stream.read(&mut buffer).unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                    if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                };
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                let body_start = header_end + 4;
                while request.len() < body_start + content_length {
                    let read = stream.read(&mut buffer).unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                }
                let body = match idx {
                    0 => json!({"jsonrpc":"2.0","id":1,"result":[tip_key.to_string()]}).to_string(),
                    1 => json!({"jsonrpc":"2.0","id":1,"result":"bundle-5-ok"}).to_string(),
                    _ => json!({"jsonrpc":"2.0","id":1,"result":{"value":[{"bundle_id":"bundle-5-ok","confirmation_status":"finalized","slot":42,"err":null,"transactions":["sig1"]}]}}).to_string(),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let live = JitoBundleDispatcher::new(format!("http://{addr}"));
        let tips = live.get_tip_accounts().expect("tip accounts");
        assert_eq!(tips, vec![tip_key]);

        let two = vec![tx_b64.as_str(); 2];
        let id = live.dispatch_bundle(&two).expect("2-tx bundle");
        assert_eq!(id, "bundle-5-ok");

        let statuses = live
            .get_bundle_statuses(&["bundle-5-ok"])
            .expect("statuses");
        assert_eq!(statuses.len(), 1);
        assert_eq!(
            statuses[0].confirmation_status.as_deref(),
            Some("finalized")
        );
        assert_eq!(statuses[0].slot, Some(42));
        handle.join().unwrap();
    }
}
