//! Deterministic risk gate (docs/07): every rejection is typed and explicit.
//! The gate never mutates state and never estimates; it only validates.

use crate::ArbPlan;
use arb_config::RiskConfig;
use arb_errors::{ArbError, ArbResult, RiskRejection};
use arb_types::SnapshotView;
use solana_pubkey::Pubkey;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Global kill switch, shared across the engine.
#[derive(Debug, Default)]
pub struct KillSwitch(Arc<AtomicBool>);

impl KillSwitch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn engage(&self, _reason: &str) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_engaged(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    pub fn clone_handle(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

pub struct RiskGate<'a> {
    pub config: &'a RiskConfig,
    pub kill_switch: &'a KillSwitch,
}

impl<'a> RiskGate<'a> {
    pub fn new(config: &'a RiskConfig, kill_switch: &'a KillSwitch) -> Self {
        Self {
            config,
            kill_switch,
        }
    }

    /// Validate a plan and the view it was computed from.
    pub fn admit(&self, plan: &ArbPlan, view: &SnapshotView, head_slot: u64) -> ArbResult<()> {
        if self.kill_switch.is_engaged() {
            return Err(ArbError::Risk(RiskRejection::KillSwitch(
                "kill switch engaged before plan admission".into(),
            )));
        }

        let cfg = self.config;

        // Snapshot coherence and staleness.
        view.coherent(cfg.max_slot_skew).map_err(ArbError::from)?;
        for key in view.keys() {
            let snap = view.require(key).map_err(ArbError::from)?;
            let age = head_slot.saturating_sub(snap.slot.0);
            if age > cfg.max_staleness_slots {
                return Err(ArbError::Risk(RiskRejection::StaleState {
                    age_slots: age,
                    max_slots: cfg.max_staleness_slots,
                }));
            }
        }

        // Allowlists (loan asset, intermediate asset, both pools).
        self.admit_mint(&plan.loop_def.loan_mint)?;
        self.admit_mint(&plan.leg_a_direction.output_mint)?;
        self.admit_pool(&plan.loop_def.pool_a)?;
        self.admit_pool(&plan.loop_def.pool_b)?;

        // Notional cap.
        if plan.loan_amount > cfg.max_notional_raw {
            return Err(ArbError::Risk(RiskRejection::NotionalCap {
                input: plan.loan_amount,
                cap: cfg.max_notional_raw,
            }));
        }

        // Bin-array bound (per swap leg).
        if cfg.reject_on_bin_array_bound {
            for leg in [&plan.leg_a, &plan.leg_b] {
                let need = leg.traversed_aux_accounts.len();
                if need > cfg.max_bin_arrays_per_swap {
                    return Err(ArbError::Risk(RiskRejection::BinArrayBound {
                        need,
                        max: cfg.max_bin_arrays_per_swap,
                    }));
                }
            }
        }

        // Priority-fee / tip caps.
        let priority_fee = plan
            .fee_ledger
            .entries()
            .iter()
            .find(|e| e.component == arb_types::FeeComponent::PriorityFeeLamports)
            .map(|e| e.raw)
            .unwrap_or(0);
        let tip = plan
            .fee_ledger
            .entries()
            .iter()
            .find(|e| e.component == arb_types::FeeComponent::JitoTipLamports)
            .map(|e| e.raw)
            .unwrap_or(0);
        if priority_fee > u128::from(cfg.max_priority_fee_lamports) {
            return Err(ArbError::Risk(RiskRejection::PriorityFeeCap {
                requested: u64::try_from(priority_fee).unwrap_or(u64::MAX),
                cap: cfg.max_priority_fee_lamports,
            }));
        }
        if tip > u128::from(cfg.max_tip_lamports) {
            return Err(ArbError::Risk(RiskRejection::UnknownFeeInput(format!(
                "tip {tip} exceeds cap {}",
                cfg.max_tip_lamports
            ))));
        }

        // Net profit threshold.
        if plan.net_profit_raw < cfg.min_net_profit_raw {
            return Err(ArbError::Risk(RiskRejection::NetProfitBelowThreshold {
                net: plan.net_profit_raw,
                threshold: cfg.min_net_profit_raw,
            }));
        }

        // Flash-loan repayment must not exceed the final output.
        if plan.gross_profit_raw < 0 {
            return Err(ArbError::Risk(RiskRejection::NetProfitBelowThreshold {
                net: plan.gross_profit_raw,
                threshold: 0,
            }));
        }

        Ok(())
    }

    pub fn admit_mint(&self, mint: &Pubkey) -> ArbResult<()> {
        if !self.config.mint_allowlist.is_empty() && !self.config.mint_allowlist.contains(mint) {
            return Err(ArbError::Risk(RiskRejection::MintNotAllowed(
                mint.to_string(),
            )));
        }
        Ok(())
    }

    pub fn admit_pool(&self, pool: &Pubkey) -> ArbResult<()> {
        if !self.config.pool_allowlist.is_empty() && !self.config.pool_allowlist.contains(pool) {
            return Err(ArbError::Risk(RiskRejection::PoolNotAllowed(
                pool.to_string(),
            )));
        }
        Ok(())
    }
}
