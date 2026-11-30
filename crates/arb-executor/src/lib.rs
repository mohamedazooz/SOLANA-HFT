//! Simulation-first executor (docs/05, docs/07, docs/09).
//!
//! Every plan passes, in order: landing-window safety, the deterministic risk
//! gate, off-chain simulation (CU accounting), and only then — when the
//! execution policy explicitly allows it — live submission. Everything else
//! ends in a typed, observable outcome; nothing is silently dropped or
//! re-sent.

use arb_config::AppMode;
use arb_errors::{ArbError, ArbResult, SimulationError};
use arb_strategy::risk::{KillSwitch, RiskGate};
use arb_strategy::ArbPlan;
use arb_tx::{ComposedFlashArb, SealedV1};
use arb_types::SnapshotView;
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
    /// wire form used by both RPC submission and bundle dispatch.
    fn signed_wire(&self, sealed: &SealedV1) -> ArbResult<String>;
    /// Submits the sealed v1 transaction and returns its signature.
    fn submit(&self, sealed: &SealedV1) -> ArbResult<Signature>;
}

/// Transport-level Jito bundle dispatch. Receives the already-signed base64
/// v1 envelope and submits it as a single-transaction bundle; the returned
/// string is the bundle id (`received` does not imply `landed`; status must
/// be polled via `getBundleStatuses`).
pub trait BundleDispatcher: Send + Sync {
    fn dispatch(&self, tx_b64: &str) -> ArbResult<String>;
}

/// Jito block-engine bundle dispatcher (JSON-RPC `sendBundle`, base64 v1
/// envelopes only).
pub struct JitoBundleDispatcher {
    block_engine_url: String,
}

impl JitoBundleDispatcher {
    pub fn new(block_engine_url: String) -> Self {
        Self { block_engine_url }
    }
}

impl BundleDispatcher for JitoBundleDispatcher {
    fn dispatch(&self, tx_b64: &str) -> ArbResult<String> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "sendBundle",
            "params": [[tx_b64]],
        });
        let response = ureq::post(&self.block_engine_url)
            .header("content-type", "application/json")
            .send_json(&body)
            .map_err(|e| ArbError::Executor(format!("sendBundle transport error: {e}")))?;
        if !response.status().is_success() {
            return Err(ArbError::Executor(format!(
                "sendBundle http status {}",
                response.status()
            )));
        }
        let response: serde_json::Value = response
            .into_body()
            .read_json()
            .map_err(|e| ArbError::Executor(format!("sendBundle response decode error: {e}")))?;
        if let Some(err) = response.get("error") {
            return Err(ArbError::Executor(format!("sendBundle rpc error: {err}")));
        }
        let bundle_id = response
            .get("result")
            .and_then(|r| r.as_str())
            .ok_or_else(|| {
                ArbError::Executor("sendBundle response missing result bundle id".to_string())
            })?
            .to_string();
        Ok(bundle_id)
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

/// Terminal result of one execution attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionOutcome {
    Submitted {
        signature: String,
        units_consumed: u64,
    },
    BundleSubmitted {
        bundle_id: String,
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

/// Jito-Solana issue #1452 documents legacy 1,232-byte packet truncation in
/// the block-engine/BAM bundle-ingest path. Keep larger txv1 bundles fail-closed
/// until the deployed Jito path is verified to accept the full 4,096-byte wire.
pub const JITO_BUNDLE_VERIFIED_TX_SIZE_LIMIT: usize = 1_232;

/// Simulation-first executor.
pub struct Executor {
    pub policy: ExecutionPolicy,
    pub simulator: Box<dyn Simulator>,
    pub submitter: Option<Box<dyn Submitter>>,
    pub bundle_dispatcher: Option<Box<dyn BundleDispatcher>>,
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
            kill_switch,
        }
    }

    /// Attaches a Jito bundle dispatcher; when set, live submissions are
    /// routed as bundles instead of plain RPC sends.
    pub fn with_bundle_dispatcher(mut self, dispatcher: Box<dyn BundleDispatcher>) -> Self {
        self.bundle_dispatcher = Some(dispatcher);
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
        if self.kill_switch.is_engaged() {
            return Err(ArbError::Risk(arb_errors::RiskRejection::KillSwitch(
                "kill switch engaged before execution".into(),
            )));
        }

        if matches!(self.policy.decide(), LandingDecision::LiveSubmit)
            && self.bundle_dispatcher.is_some()
            && sealed.size_bytes > JITO_BUNDLE_VERIFIED_TX_SIZE_LIMIT
        {
            return Err(ArbError::Executor(format!(
                "Jito Block Engine bundle submission blocked: txv1 envelope is {} bytes, above the verified {}-byte ingest boundary; upstream jito-solana txv1 bundle/BAM support (issue #1452) must be verified before enabling larger bundles",
                sealed.size_bytes, JITO_BUNDLE_VERIFIED_TX_SIZE_LIMIT
            )));
        }

        let margin = blockhash
            .last_valid_block_height
            .saturating_sub(block_height);
        if margin < MIN_BLOCKHASH_MARGIN {
            return Err(ArbError::Risk(arb_errors::RiskRejection::LandingWindow(
                format!("blockhash expires in {margin} blocks (need >= {MIN_BLOCKHASH_MARGIN})"),
            )));
        }

        RiskGate::new(risk, &self.kill_switch).admit(plan, view, head_slot)?;

        let report = self
            .simulator
            .simulate(sealed)
            .map_err(|e| ArbError::Simulation(SimulationError::Failed(e.to_string())))?;
        if report.units_consumed > u64::from(risk.compute_unit_limit) {
            return Err(ArbError::Simulation(SimulationError::ComputeUnits {
                units: report.units_consumed,
                max: u64::from(risk.compute_unit_limit),
            }));
        }

        match self.policy.decide() {
            LandingDecision::LiveSubmit => {
                let submitter = self.submitter.as_ref().ok_or_else(|| {
                    ArbError::Executor(
                        "live submission enabled but no submitter is configured".into(),
                    )
                })?;
                if let Some(dispatcher) = &self.bundle_dispatcher {
                    let tx_b64 = submitter.signed_wire(sealed)?;
                    let bundle_id = dispatcher.dispatch(&tx_b64)?;
                    return Ok(ExecutionOutcome::BundleSubmitted {
                        bundle_id,
                        units_consumed: report.units_consumed,
                    });
                }
                let signature = submitter.submit(sealed)?;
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
    ) -> ArbResult<()> {
        if self.kill_switch.is_engaged() {
            return Err(ArbError::Risk(arb_errors::RiskRejection::KillSwitch(
                "kill switch engaged before admission".into(),
            )));
        }
        RiskGate::new(risk, &self.kill_switch).admit(plan, view, head_slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::UnixTimestampNs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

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
        fn signed_wire(&self, _sealed: &SealedV1) -> ArbResult<String> {
            Ok("signed-wire".to_string())
        }
        fn submit(&self, _sealed: &SealedV1) -> ArbResult<Signature> {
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
    fn policy_ladder_matches_mode_ladder() {
        assert_eq!(
            policy(AppMode::ReadOnly, false).decide(),
            LandingDecision::SimulateOnly {
                reason: "live submission disabled by configuration"
            }
        );
        assert_eq!(
            policy(AppMode::Shadow, true).decide(),
            LandingDecision::SimulateOnly {
                reason: "app mode does not allow live submission"
            }
        );
        assert_eq!(
            policy(AppMode::Canary, true).decide(),
            LandingDecision::LiveSubmit
        );
        assert_eq!(
            policy(AppMode::Production, true).decide(),
            LandingDecision::LiveSubmit
        );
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
        let err = exec
            .execute(
                &test_plan(),
                &empty_view(),
                1,
                &test_composed(),
                &sealed(),
                &blockhash_ctx(),
                999,
                &risk(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("expires in 1 blocks"), "{err}");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no transport calls");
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
        assert!(err.to_string().contains("kill switch"), "{err}");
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
    fn compute_unit_overrun_blocks_submission() {
        let calls = Arc::new(AtomicUsize::new(0));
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
        assert!(err.to_string().contains("compute units"), "{err}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn shadow_mode_never_touches_the_submitter() {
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
            .expect("simulated only");
        match outcome {
            ExecutionOutcome::SimulatedOnly { units_consumed, .. } => {
                assert_eq!(units_consumed, 100);
            }
            ExecutionOutcome::Submitted { .. } => panic!("must not submit in shadow mode"),
            ExecutionOutcome::BundleSubmitted { .. } => panic!("must not bundle in shadow mode"),
        }
        assert_eq!(submit_calls.load(Ordering::SeqCst), 0);
        assert_eq!(sim_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn canary_mode_submits_after_simulation() {
        let submit_calls = Arc::new(AtomicUsize::new(0));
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
            assert_eq!(tx_b64, "signed-wire", "dispatcher receives the signed wire");
            Ok("bundle-abc".to_string())
        }
    }

    #[test]
    fn jito_bundle_dispatcher_routes_supported_signed_wire_and_reports_bundle() {
        let dispatch_calls = Arc::new(AtomicUsize::new(0));
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let simulation_calls = Arc::new(AtomicUsize::new(0));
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
        .with_bundle_dispatcher(Box::new(MockDispatcher {
            calls: Arc::clone(&dispatch_calls),
        }));

        let transaction = sealed();
        assert!(transaction.size_bytes <= JITO_BUNDLE_VERIFIED_TX_SIZE_LIMIT);
        let outcome = exec
            .execute(
                &test_plan(),
                &empty_view(),
                1,
                &test_composed(),
                &transaction,
                &blockhash_ctx(),
                1,
                &risk(),
            )
            .expect("supported bundle");
        match outcome {
            ExecutionOutcome::BundleSubmitted {
                bundle_id,
                units_consumed,
            } => {
                assert_eq!(bundle_id, "bundle-abc");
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
    fn jito_bundle_dispatcher_blocks_v1_above_legacy_ingest_limit() {
        let dispatch_calls = Arc::new(AtomicUsize::new(0));
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let simulation_calls = Arc::new(AtomicUsize::new(0));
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
        .with_bundle_dispatcher(Box::new(MockDispatcher {
            calls: Arc::clone(&dispatch_calls),
        }));

        let oversized = sealed_with_instruction_data(1_400);
        assert!(oversized.size_bytes > JITO_BUNDLE_VERIFIED_TX_SIZE_LIMIT);
        assert!(oversized.size_bytes <= arb_tx::TX_V1_MAX_SIZE);
        let err = exec
            .execute(
                &test_plan(),
                &empty_view(),
                1,
                &test_composed(),
                &oversized,
                &blockhash_ctx(),
                1,
                &risk(),
            )
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("Jito Block Engine bundle submission blocked"),
            "{err}"
        );
        assert!(err.to_string().contains("issue #1452"), "{err}");
        assert_eq!(
            simulation_calls.load(Ordering::SeqCst),
            0,
            "reject before simulation"
        );
        assert_eq!(
            dispatch_calls.load(Ordering::SeqCst),
            0,
            "never send truncated wire bytes"
        );
        assert_eq!(
            submit_calls.load(Ordering::SeqCst),
            0,
            "never silently fall back to RPC"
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
            protocol_fee: 0,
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
}
