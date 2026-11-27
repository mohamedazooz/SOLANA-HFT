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
use arb_types::SnapshotView;
use arb_tx::ComposedFlashArb;
use solana_sdk::message::VersionedMessage;
use solana_sdk::signature::Signature;
use solana_sdk::transaction::VersionedTransaction;

/// One simulation result as reported by the transport layer.
#[derive(Debug, Clone)]
pub struct SimulationReport {
    pub units_consumed: u64,
    pub logs: Vec<String>,
}

/// Transport-level simulation (RPC `simulateTransaction`, or a replay harness).
pub trait Simulator: Send + Sync {
    fn simulate(&self, message: &VersionedMessage) -> ArbResult<SimulationReport>;
}

/// Transport-level signed submission. Implementations own the signing
/// material; this trait receives only the sealed message.
pub trait Submitter: Send + Sync {
    fn submit(&self, message: &VersionedMessage) -> ArbResult<Signature>;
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
    Submitted { signature: String, units_consumed: u64 },
    SimulatedOnly { units_consumed: u64, reason: String },
}

/// Minimum block height margin required between the current height and the
/// blockhash expiry before a submission is considered safe.
pub const MIN_BLOCKHASH_MARGIN: u64 = 2;

/// Simulation-first executor.
pub struct Executor {
    pub policy: ExecutionPolicy,
    pub simulator: Box<dyn Simulator>,
    pub submitter: Option<Box<dyn Submitter>>,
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
            kill_switch,
        }
    }

    /// Run the full pre-submission pipeline for one composed transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        &self,
        plan: &ArbPlan,
        view: &SnapshotView,
        head_slot: u64,
        _composed: &ComposedFlashArb,
        message: &VersionedMessage,
        blockhash: &BlockhashContext,
        block_height: u64,
        risk: &arb_config::RiskConfig,
    ) -> ArbResult<ExecutionOutcome> {
        if self.kill_switch.is_engaged() {
            return Err(ArbError::Risk(arb_errors::RiskRejection::KillSwitch(
                "kill switch engaged before execution".into(),
            )));
        }

        let margin = blockhash
            .last_valid_block_height
            .saturating_sub(block_height);
        if margin < MIN_BLOCKHASH_MARGIN {
            return Err(ArbError::Risk(arb_errors::RiskRejection::LandingWindow(
                format!(
                    "blockhash expires in {margin} blocks (need >= {MIN_BLOCKHASH_MARGIN})"
                ),
            )));
        }

        RiskGate::new(risk, &self.kill_switch).admit(plan, view, head_slot)?;

        let report = self
            .simulator
            .simulate(message)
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
                let signature = submitter.submit(message)?;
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
        fn simulate(&self, _message: &VersionedMessage) -> ArbResult<SimulationReport> {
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
        fn submit(&self, _message: &VersionedMessage) -> ArbResult<Signature> {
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

    fn message() -> VersionedMessage {
        VersionedMessage::V0(solana_sdk::message::v0::Message {
            header: solana_sdk::message::MessageHeader {
                num_required_signatures: 1,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 0,
            },
            account_keys: vec![solana_pubkey::Pubkey::new_unique()],
            recent_blockhash: solana_sdk::hash::Hash::new_unique(),
            instructions: vec![],
            address_table_lookups: vec![],
        })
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
        assert_eq!(policy(AppMode::Canary, true).decide(), LandingDecision::LiveSubmit);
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
                &message(),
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
                &message(),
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
                &message(),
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
                &message(),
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
                &message(),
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
                &message(),
                &blockhash_ctx(),
                1,
                &risk(),
            )
            .expect("submitted");
        match outcome {
            ExecutionOutcome::Submitted { signature, .. } => {
                assert_eq!(signature, Signature::from([7u8; 64]).to_string());
            }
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
                &message(),
                &blockhash_ctx(),
                1,
                &risk(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("no submitter"), "{err}");
    }

    fn test_plan() -> ArbPlan {
        use arb_protocol_interface::{FlashLoanTerms, ProtocolQuote};
        use arb_types::{FeeLedger, QuoteProvenance, SwapForY};
        use solana_pubkey::Pubkey;
        use std::sync::Arc;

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
            borrow_index: 2,
            compute_unit_limit: 100_000,
            compute_unit_price_micro_lamports: 0,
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
