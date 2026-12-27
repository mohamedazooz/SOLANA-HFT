//! Validated transaction budget for Legacy/V0 and Transaction V1 (SIMD-0385).
//!
//! This module sits alongside (and does not replace) [`crate::v1_priority`]:
//! the landed-observation estimator decides *how much* absolute priority fee
//! a V1 transaction should pay, while this builder validates and carries the
//! resource budget a transaction is actually sealed with.
//!
//! Semantics (fail-closed; invalid input is rejected, never silently
//! clamped or dropped — the single documented exception is the CU limit
//! itself, which is clamped into `[1, 1_400_000]` after headroom is applied):
//!
//! - CU limit is derived from simulated units consumed:
//!   `ceil(simulated * headroom_bps / 10_000) + fixed_overhead_cu`, clamped
//!   to `[1, [`MAX_CU_LIMIT`]]`. `headroom_bps` is a *total* multiplier in
//!   basis points: `10_000` = 1.00x, `11_000` = 1.10x. A `1_100`-style value
//!   (0.11x) is therefore rejected, as is any value `< 10_000`. Zero
//!   simulated units are rejected: a simulation that consumed nothing
//!   carries no sizing evidence (and on V1 an unset/zero limit budgets zero).
//! - `loaded_accounts_data_size_limit` must lie in `(32 KiB, 64 MiB]`. Zero
//!   is rejected with [`TxBudgetError::InvalidLoadedAccountsDataSizeLimit`]
//!   (on V1 an unset limit budgets zero bytes and fails account loading).
//!   Values above 64 MiB are likewise rejected rather than clamped, so a
//!   misconfigured budget cannot silently shrink to the cap. This is
//!   stricter than `arb_tx::V1Budget::validate` (which accepts `1..=64 MiB`);
//!   budgets built here satisfy both.
//! - Optional heap size must be a multiple of 1024 within `[32 KiB, 256 KiB]`.
//!   An invalid heap is rejected, never silently dropped to `None`.
//! - V0/Legacy fees are a per-CU micro-lamport price; the actual total fee
//!   is recomputed here as `ceil(limit * price / 1_000_000)` (checked `u128`).
//! - V1 fees are an absolute lamport total in the message
//!   `TransactionConfig`. They are never derived by multiplying a per-CU
//!   price by a CU limit, and `ComputeBudgetProgram` instructions must not
//!   appear in a V1 transaction (see
//!   [`ValidatedTxBudget::validate_v1_instructions`], which the engine's
//!   `seal_for_execution` path calls).
//!
//! Dead-API decision (production surface): the sealed-budget constructors
//! and conversions (`for_v0_legacy`, `for_v1_simd0385`, `to_v1_budget`,
//! `to_compute_budget_instructions`, `strip_compute_budget_instructions`,
//! plus `v0_actual_total_fee` / `actual_priority_fee_lamports`) have no
//! production caller: the engine seals an `arb_tx::V1Budget` directly after
//! calling the production validators in this module ([`ValidatedTxBudget::derive_cu_limit`],
//! [`ValidatedTxBudget::validate_loaded_accounts_data_size_limit`],
//! [`ValidatedTxBudget::validate_heap_size`],
//! [`ValidatedTxBudget::validate_v1_instructions`]). Wiring the sealed
//! constructors into the scanner/engine seal path would be a scanner
//! refactor (in particular, fixed-CU mode has no simulated-units input for
//! the constructors to derive from), so those helpers are gated to
//! `#[cfg(test)]` as an executable specification instead of shipping as
//! dead production API. Reintroduce them in production only together with
//! a production caller. [`ValidatedTxBudget`] fields are private: outside
//! this module (and its tests) the type cannot be built by struct literal,
//! and the gated conversions re-validate every field before sealing.

#[cfg(test)]
use arb_tx::V1Budget;
use arb_tx::MAX_COMPUTE_UNIT_LIMIT;
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;
use std::fmt;

/// Total headroom multiplier for 1.00x, in basis points.
pub const HEADROOM_BPS_UNITY: u64 = 10_000;
/// Minimum accepted loaded-accounts data limit is *exclusive*: the limit
/// must be greater than 32 KiB.
pub const MIN_LOADED_ACCOUNTS_DATA_SIZE_LIMIT_EXCLUSIVE_BYTES: u32 = 32 * 1024;
/// Maximum loaded-accounts data limit (64 MiB), inclusive.
pub const MAX_LOADED_ACCOUNTS_DATA_SIZE_LIMIT_BYTES: u32 = 64 * 1024 * 1024;
/// Minimum optional heap size (32 KiB), inclusive.
pub const MIN_HEAP_SIZE_BYTES: u32 = 32 * 1024;
/// Maximum optional heap size (256 KiB), inclusive.
pub const MAX_HEAP_SIZE_BYTES: u32 = 256 * 1024;
/// Heap sizes must be a multiple of this step (1024 bytes).
pub const HEAP_SIZE_STEP_BYTES: u32 = 1024;

/// `ComputeBudgetProgram` id. Instructions to this program are the V0/Legacy
/// budget carriers; on V1 they are no-ops and must be stripped.
pub const COMPUTE_BUDGET_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("ComputeBudget111111111111111111111111111111");

/// Why a validated budget could not be built. Every variant is a hard
/// rejection: callers must not fall back to a default budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxBudgetError {
    /// Simulation reported zero units consumed; there is no sizing evidence.
    ZeroSimulatedUnits,
    /// Headroom below 1.00x (`10_000` bps). E.g. `1_100` bps is 0.11x, not +10%.
    HeadroomBelowUnity {
        /// The rejected total headroom in basis points.
        headroom_bps: u64,
    },
    /// Loaded-accounts limit outside `(32 KiB, 64 MiB]` (zero included).
    InvalidLoadedAccountsDataSizeLimit {
        /// The rejected limit in bytes.
        limit: u32,
    },
    /// Heap size not a multiple of 1024 in `[32 KiB, 256 KiB]`.
    InvalidHeapSize {
        /// The rejected heap size in bytes.
        heap_size: u32,
    },
    /// Recomputed V0 total fee does not fit in `u64`.
    PriorityFeeOverflow,
    /// A `ComputeBudgetProgram` instruction is present in a V1 instruction list.
    ComputeBudgetInstructionInV1,
    /// A V1 budget was requested from a V0/Legacy budget (or vice versa).
    WrongTxVersion,
    /// A heap size was requested for a V0 instruction list, but the pinned
    /// SDK's `ComputeBudgetInstruction` has no heap constructor. Rejected
    /// rather than silently dropping the heap request (heap is carried by
    /// the V1 message config instead).
    HeapNotSupportedForV0 {
        /// The requested heap size in bytes.
        heap_size: u32,
    },
    /// Stored CU limit outside `[1, 1_400_000]` (re-validation of a
    /// constructed budget; construction via `derive_cu_limit` clamps into
    /// this range, so this only fires on internally inconsistent state).
    InvalidComputeUnitLimit {
        /// The rejected CU limit.
        limit: u32,
    },
    /// Stored V0 actual total fee disagrees with the value recomputed
    /// from the stored CU limit and per-CU price.
    StoredFeeMismatch {
        /// The stored actual total fee in lamports.
        stored: u64,
        /// The recomputed actual total fee in lamports.
        recomputed: u64,
    },
}

impl fmt::Display for TxBudgetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroSimulatedUnits => write!(f, "simulated units consumed is zero"),
            Self::HeadroomBelowUnity { headroom_bps } => write!(
                f,
                "headroom {headroom_bps} bps is below unity (10_000 bps = 1.00x)"
            ),
            Self::InvalidLoadedAccountsDataSizeLimit { limit } => write!(
                f,
                "InvalidLoadedAccountsDataSizeLimit: {limit} not in (32KiB, 64MiB]"
            ),
            Self::InvalidHeapSize { heap_size } => write!(
                f,
                "heap size {heap_size} must be a multiple of 1024 in [32KiB, 256KiB]"
            ),
            Self::PriorityFeeOverflow => {
                write!(f, "recomputed priority fee exceeds u64 range")
            }
            Self::ComputeBudgetInstructionInV1 => write!(
                f,
                "ComputeBudgetProgram instruction present in V1 transaction; \
                 budget limits belong in the V1 message transactionConfig"
            ),
            Self::WrongTxVersion => {
                write!(f, "budget kind does not match the requested tx version")
            }
            Self::HeapNotSupportedForV0 { heap_size } => write!(
                f,
                "heap size {heap_size} has no ComputeBudget instruction constructor \
                 in the pinned SDK; use the V1 message config instead"
            ),
            Self::InvalidComputeUnitLimit { limit } => write!(
                f,
                "compute unit limit {limit} not in [1, {MAX_COMPUTE_UNIT_LIMIT}]"
            ),
            Self::StoredFeeMismatch { stored, recomputed } => write!(
                f,
                "stored V0 actual fee {stored} lamports disagrees with \
                 recomputed fee {recomputed} lamports"
            ),
        }
    }
}

impl std::error::Error for TxBudgetError {}

/// Priority-fee representation, version-specific by construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxFeeKind {
    /// Legacy/V0: micro-lamports per CU price plus the recomputed actual
    /// total fee `ceil(limit * price / 1_000_000)` lamports.
    V0Legacy {
        /// Micro-lamports charged per compute unit.
        micro_lamports_per_cu: u64,
        /// Recomputed actual total fee: `ceil(limit * price / 1_000_000)`.
        actual_total_fee_lamports: u64,
    },
    /// V1 (SIMD-0385): absolute total priority fee in lamports, carried in
    /// the message config. Never multiplied by a CU limit or price.
    V1Simd0385 {
        /// Absolute total priority fee in lamports.
        absolute_priority_fee_lamports: u64,
    },
}

/// A transaction budget that has passed every validation above. Fields
/// are private: outside this module the type cannot be assembled by
/// struct literal, so the validated invariant is not bypassable. The
/// sealed constructors (`for_v0_legacy` / `for_v1_simd0385`) are
/// `#[cfg(test)]`-only (see module docs); production code uses the
/// associated validators on this type, notably [`Self::derive_cu_limit`]
/// on the engine's measured-CU path, where the engine mutates its
/// `arb_tx::V1Budget` (a different type) after derivation — no setter on
/// this type is needed for that path. The gated conversions re-validate
/// all fields via `validate_fields` before sealing (defense in depth
/// against internally inconsistent state).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidatedTxBudget {
    /// Derived CU limit, clamped into `[1, 1_400_000]`.
    compute_unit_limit: u32,
    /// Loaded-accounts data limit in `(32 KiB, 64 MiB]`.
    loaded_accounts_data_size_limit: u32,
    /// Optional heap size (multiple of 1024 in `[32 KiB, 256 KiB]`).
    heap_size: Option<u32>,
    /// Version-specific priority-fee representation.
    fee: TxFeeKind,
}

impl ValidatedTxBudget {
    /// Derived CU limit, clamped into `[1, 1_400_000]`.
    pub fn compute_unit_limit(&self) -> u32 {
        self.compute_unit_limit
    }

    /// Loaded-accounts data limit in `(32 KiB, 64 MiB]`.
    pub fn loaded_accounts_data_size_limit(&self) -> u32 {
        self.loaded_accounts_data_size_limit
    }

    /// Optional heap size (multiple of 1024 in `[32 KiB, 256 KiB]`).
    pub fn heap_size(&self) -> Option<u32> {
        self.heap_size
    }

    /// Version-specific priority-fee representation.
    pub fn fee(&self) -> TxFeeKind {
        self.fee
    }

    /// Re-validate every stored field (defense in depth for the gated
    /// sealing conversions): CU limit in `[1, 1_400_000]`, loaded limit in
    /// `(32 KiB, 64 MiB]`, heap valid, and for V0 the stored actual fee
    /// equal to the recomputed `ceil(limit * price / 1_000_000)`.
    #[cfg(test)]
    fn validate_fields(&self) -> Result<(), TxBudgetError> {
        if self.compute_unit_limit == 0 || self.compute_unit_limit > MAX_COMPUTE_UNIT_LIMIT {
            return Err(TxBudgetError::InvalidComputeUnitLimit {
                limit: self.compute_unit_limit,
            });
        }
        Self::validate_loaded_accounts_data_size_limit(self.loaded_accounts_data_size_limit)?;
        Self::validate_heap_size(self.heap_size)?;
        if let TxFeeKind::V0Legacy {
            micro_lamports_per_cu,
            actual_total_fee_lamports,
        } = self.fee
        {
            let recomputed =
                Self::v0_actual_total_fee(self.compute_unit_limit, micro_lamports_per_cu)?;
            if recomputed != actual_total_fee_lamports {
                return Err(TxBudgetError::StoredFeeMismatch {
                    stored: actual_total_fee_lamports,
                    recomputed,
                });
            }
        }
        Ok(())
    }
}

impl ValidatedTxBudget {
    /// Derive a CU limit from simulated units with headroom, clamped to
    /// `[1, 1_400_000]`. Rejects zero simulated units and headroom `< 10_000`.
    pub fn derive_cu_limit(
        simulated_units: u64,
        headroom_bps: u64,
        fixed_overhead_cu: u32,
    ) -> Result<u32, TxBudgetError> {
        if simulated_units == 0 {
            return Err(TxBudgetError::ZeroSimulatedUnits);
        }
        if headroom_bps < HEADROOM_BPS_UNITY {
            return Err(TxBudgetError::HeadroomBelowUnity { headroom_bps });
        }
        // ceil(simulated * headroom / 10_000), checked in u128. Simulated
        // units are bounded by the runtime CU cap in every real caller, but
        // stay checked regardless; saturation clamps to the cap below.
        let scaled = u128::from(simulated_units)
            .checked_mul(u128::from(headroom_bps))
            .map(|product| product.div_ceil(u128::from(HEADROOM_BPS_UNITY)))
            .unwrap_or(u128::MAX);
        let with_overhead = scaled.saturating_add(u128::from(fixed_overhead_cu));
        let clamped = with_overhead.clamp(1, u128::from(MAX_COMPUTE_UNIT_LIMIT));
        Ok(u32::try_from(clamped).unwrap_or(MAX_COMPUTE_UNIT_LIMIT))
    }

    /// Validate a loaded-accounts data-size limit: `(32 KiB, 64 MiB]`,
    /// zero rejected. Above-cap values are rejected, not clamped.
    pub fn validate_loaded_accounts_data_size_limit(limit: u32) -> Result<(), TxBudgetError> {
        if limit <= MIN_LOADED_ACCOUNTS_DATA_SIZE_LIMIT_EXCLUSIVE_BYTES
            || limit > MAX_LOADED_ACCOUNTS_DATA_SIZE_LIMIT_BYTES
        {
            return Err(TxBudgetError::InvalidLoadedAccountsDataSizeLimit { limit });
        }
        Ok(())
    }

    /// Validate an optional heap size: multiple of 1024 in
    /// `[32 KiB, 256 KiB]`. Invalid values are rejected, never dropped.
    pub fn validate_heap_size(heap_size: Option<u32>) -> Result<(), TxBudgetError> {
        if let Some(heap) = heap_size {
            let valid = heap % HEAP_SIZE_STEP_BYTES == 0
                && (MIN_HEAP_SIZE_BYTES..=MAX_HEAP_SIZE_BYTES).contains(&heap);
            if !valid {
                return Err(TxBudgetError::InvalidHeapSize { heap_size: heap });
            }
        }
        Ok(())
    }

    /// Build a Legacy/V0 budget: CU limit derived from simulation, fee
    /// stored as a micro-lamports/CU price with the actual total recomputed
    /// as `ceil(limit * price / 1_000_000)`.
    ///
    /// Test-only executable specification: no production caller (see
    /// module docs).
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn for_v0_legacy(
        simulated_units: u64,
        headroom_bps: u64,
        fixed_overhead_cu: u32,
        loaded_accounts_data_size_limit: u32,
        heap_size: Option<u32>,
        micro_lamports_per_cu: u64,
    ) -> Result<Self, TxBudgetError> {
        let compute_unit_limit =
            Self::derive_cu_limit(simulated_units, headroom_bps, fixed_overhead_cu)?;
        Self::validate_loaded_accounts_data_size_limit(loaded_accounts_data_size_limit)?;
        Self::validate_heap_size(heap_size)?;
        let actual_total_fee_lamports =
            Self::v0_actual_total_fee(compute_unit_limit, micro_lamports_per_cu)?;
        Ok(Self {
            compute_unit_limit,
            loaded_accounts_data_size_limit,
            heap_size,
            fee: TxFeeKind::V0Legacy {
                micro_lamports_per_cu,
                actual_total_fee_lamports,
            },
        })
    }

    /// Build a V1 (SIMD-0385) budget: CU limit derived from simulation, fee
    /// stored as the absolute lamport total for the message config. The fee
    /// is taken verbatim — it is never multiplied by CU or by a per-CU price.
    ///
    /// Test-only executable specification: no production caller (see
    /// module docs).
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn for_v1_simd0385(
        simulated_units: u64,
        headroom_bps: u64,
        fixed_overhead_cu: u32,
        loaded_accounts_data_size_limit: u32,
        heap_size: Option<u32>,
        absolute_priority_fee_lamports: u64,
    ) -> Result<Self, TxBudgetError> {
        let compute_unit_limit =
            Self::derive_cu_limit(simulated_units, headroom_bps, fixed_overhead_cu)?;
        Self::validate_loaded_accounts_data_size_limit(loaded_accounts_data_size_limit)?;
        Self::validate_heap_size(heap_size)?;
        Ok(Self {
            compute_unit_limit,
            loaded_accounts_data_size_limit,
            heap_size,
            fee: TxFeeKind::V1Simd0385 {
                absolute_priority_fee_lamports,
            },
        })
    }

    /// Recomputed V0 actual total fee: `ceil(limit * price / 1_000_000)`.
    ///
    /// Test-only (see module docs); also used by `validate_fields`.
    #[cfg(test)]
    pub fn v0_actual_total_fee(
        compute_unit_limit: u32,
        micro_lamports_per_cu: u64,
    ) -> Result<u64, TxBudgetError> {
        let product = u128::from(compute_unit_limit) * u128::from(micro_lamports_per_cu);
        let total = product.div_ceil(1_000_000);
        u64::try_from(total).map_err(|_| TxBudgetError::PriorityFeeOverflow)
    }

    /// Total priority fee this budget will pay, in lamports: the recomputed
    /// total for V0, the stored absolute total for V1.
    ///
    /// Test-only (see module docs).
    #[cfg(test)]
    pub fn actual_priority_fee_lamports(&self) -> u64 {
        match self.fee {
            TxFeeKind::V0Legacy {
                actual_total_fee_lamports,
                ..
            } => actual_total_fee_lamports,
            TxFeeKind::V1Simd0385 {
                absolute_priority_fee_lamports,
            } => absolute_priority_fee_lamports,
        }
    }

    /// The `arb_tx::V1Budget` for sealing a V1 message. V1-only: a V0 budget
    /// has no V1 representation (its fee is a price, not a total).
    /// Re-validates all stored fields first; an inconsistent budget is
    /// rejected, never sealed.
    ///
    /// Test-only executable specification: no production caller (see
    /// module docs).
    #[cfg(test)]
    pub fn to_v1_budget(&self) -> Result<V1Budget, TxBudgetError> {
        self.validate_fields()?;
        match self.fee {
            TxFeeKind::V1Simd0385 {
                absolute_priority_fee_lamports,
            } => Ok(V1Budget {
                compute_unit_limit: self.compute_unit_limit,
                loaded_accounts_data_size_limit: self.loaded_accounts_data_size_limit,
                priority_fee_lamports: absolute_priority_fee_lamports,
                heap_size: self.heap_size,
            }),
            TxFeeKind::V0Legacy { .. } => Err(TxBudgetError::WrongTxVersion),
        }
    }

    /// ComputeBudget instructions carrying this budget for a Legacy/V0
    /// transaction. V1 transactions must use the message config instead —
    /// see [`ValidatedTxBudget::validate_v1_instructions`]. A heap size on
    /// a V0 budget is rejected ([`TxBudgetError::HeapNotSupportedForV0`]):
    /// the pinned SDK exposes no heap `ComputeBudgetInstruction`
    /// constructor, and silently dropping the request would be worse.
    /// Re-validates all stored fields first.
    ///
    /// Test-only executable specification: no production caller (see
    /// module docs).
    #[cfg(test)]
    pub fn to_compute_budget_instructions(&self) -> Result<Vec<Instruction>, TxBudgetError> {
        self.validate_fields()?;
        match self.fee {
            TxFeeKind::V0Legacy {
                micro_lamports_per_cu,
                ..
            } => {
                if let Some(heap_size) = self.heap_size {
                    return Err(TxBudgetError::HeapNotSupportedForV0 { heap_size });
                }
                Ok(vec![
                    solana_sdk::compute_budget::ComputeBudgetInstruction::set_compute_unit_limit(
                        self.compute_unit_limit,
                    ),
                    solana_sdk::compute_budget::ComputeBudgetInstruction::set_compute_unit_price(
                        micro_lamports_per_cu,
                    ),
                    solana_sdk::compute_budget::ComputeBudgetInstruction::set_loaded_accounts_data_size_limit(
                        self.loaded_accounts_data_size_limit,
                    ),
                ])
            }
            TxFeeKind::V1Simd0385 { .. } => Err(TxBudgetError::WrongTxVersion),
        }
    }

    /// Reject a V1 instruction list containing any `ComputeBudgetProgram`
    /// instruction. On V1 those instructions are no-ops and the budget
    /// lives in the message `transactionConfig`; presence here means a
    /// caller tried to budget through the V0 mechanism.
    pub fn validate_v1_instructions(instructions: &[Instruction]) -> Result<(), TxBudgetError> {
        if instructions
            .iter()
            .any(|ix| ix.program_id == COMPUTE_BUDGET_PROGRAM_ID)
        {
            return Err(TxBudgetError::ComputeBudgetInstructionInV1);
        }
        Ok(())
    }
}

/// Return a copy of `instructions` with every `ComputeBudgetProgram`
/// instruction removed, for callers migrating a V0-shaped list to V1 (the
/// budget must then be supplied via the V1 message config).
/// Prefer [`ValidatedTxBudget::validate_v1_instructions`] on paths that
/// should never have contained budget instructions at all.
///
/// Test-only executable specification: no production caller (see module
/// docs), so this is not shipped in production builds.
#[cfg(test)]
pub fn strip_compute_budget_instructions(instructions: &[Instruction]) -> Vec<Instruction> {
    instructions
        .iter()
        .filter(|ix| ix.program_id != COMPUTE_BUDGET_PROGRAM_ID)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use solana_instruction::AccountMeta;
    use solana_sdk::compute_budget::ComputeBudgetInstruction;

    const LOADED_OK: u32 = 64 * 1024 * 1024;

    #[test]
    fn v1_zero_simulated_units_rejected() {
        assert_eq!(
            ValidatedTxBudget::derive_cu_limit(0, 11_000, 10_000),
            Err(TxBudgetError::ZeroSimulatedUnits)
        );
        assert_eq!(
            ValidatedTxBudget::for_v1_simd0385(0, 11_000, 0, LOADED_OK, None, 25_000),
            Err(TxBudgetError::ZeroSimulatedUnits)
        );
    }

    #[test]
    fn headroom_below_unity_rejected_including_1100_style() {
        // 1_100 bps is 0.11x, NOT +10%; +10% is 11_000 bps.
        for headroom in [0u64, 1, 1_100, 9_999] {
            assert_eq!(
                ValidatedTxBudget::derive_cu_limit(100_000, headroom, 0),
                Err(TxBudgetError::HeadroomBelowUnity {
                    headroom_bps: headroom
                })
            );
        }
        // Unity (1.00x) and +10% are accepted with exact derivation.
        assert_eq!(
            ValidatedTxBudget::derive_cu_limit(100_000, 10_000, 0).unwrap(),
            100_000
        );
        assert_eq!(
            ValidatedTxBudget::derive_cu_limit(100_000, 11_000, 10_000).unwrap(),
            120_000
        );
        // Ceil (not floor) on the scaled units: ceil(101 * 11000 / 10000) = 112.
        assert_eq!(
            ValidatedTxBudget::derive_cu_limit(101, 11_000, 0).unwrap(),
            112
        );
    }

    #[test]
    fn cu_limit_clamped_to_protocol_max() {
        assert_eq!(
            ValidatedTxBudget::derive_cu_limit(1_400_000, 20_000, 10_000).unwrap(),
            MAX_COMPUTE_UNIT_LIMIT
        );
        assert_eq!(
            ValidatedTxBudget::derive_cu_limit(u64::MAX, 10_000, 0).unwrap(),
            MAX_COMPUTE_UNIT_LIMIT
        );
    }

    #[test]
    fn loaded_limit_zero_and_out_of_range_rejected() {
        // Zero is InvalidLoadedAccountsDataSizeLimit, never "unset".
        assert_eq!(
            ValidatedTxBudget::for_v1_simd0385(100_000, 11_000, 0, 0, None, 1_000),
            Err(TxBudgetError::InvalidLoadedAccountsDataSizeLimit { limit: 0 })
        );
        // At/below the exclusive 32 KiB floor.
        for limit in [1u32, 1024, 32 * 1024] {
            assert_eq!(
                ValidatedTxBudget::validate_loaded_accounts_data_size_limit(limit),
                Err(TxBudgetError::InvalidLoadedAccountsDataSizeLimit { limit })
            );
        }
        // Above 64 MiB: rejected (documented semantics), not clamped.
        assert_eq!(
            ValidatedTxBudget::validate_loaded_accounts_data_size_limit(LOADED_OK + 1),
            Err(TxBudgetError::InvalidLoadedAccountsDataSizeLimit {
                limit: LOADED_OK + 1
            })
        );
        // Just above the floor and exactly at the cap pass.
        assert!(ValidatedTxBudget::validate_loaded_accounts_data_size_limit(32 * 1024 + 1).is_ok());
        assert!(ValidatedTxBudget::validate_loaded_accounts_data_size_limit(LOADED_OK).is_ok());
    }

    #[test]
    fn heap_non_multiple_or_out_of_range_rejected_not_dropped() {
        for heap in [0u32, 1_000, 32 * 1024 - 1024, 33_000, 256 * 1024 + 1024] {
            assert_eq!(
                ValidatedTxBudget::for_v1_simd0385(
                    100_000,
                    11_000,
                    0,
                    LOADED_OK,
                    Some(heap),
                    1_000
                ),
                Err(TxBudgetError::InvalidHeapSize { heap_size: heap })
            );
        }
        for heap in [32 * 1024, 64 * 1024, 256 * 1024] {
            let budget = ValidatedTxBudget::for_v1_simd0385(
                100_000,
                11_000,
                0,
                LOADED_OK,
                Some(heap),
                1_000,
            )
            .unwrap();
            assert_eq!(budget.heap_size(), Some(heap));
        }
        assert!(ValidatedTxBudget::validate_heap_size(None).is_ok());
    }

    #[test]
    fn v0_price_round_trip_actual_fee_is_ceil() {
        // limit = ceil(200_000 * 1.10) + 10_000 = 230_000; price 1_000_001 micro/CU
        // -> actual = ceil(230_000 * 1_000_001 / 1_000_000) = 230_000.23 -> 230_001.
        let budget =
            ValidatedTxBudget::for_v0_legacy(200_000, 11_000, 10_000, LOADED_OK, None, 1_000_001)
                .unwrap();
        assert_eq!(budget.compute_unit_limit(), 230_000);
        let expected = (230_000u128 * 1_000_001u128).div_ceil(1_000_000);
        assert_eq!(
            budget.actual_priority_fee_lamports(),
            u64::try_from(expected).unwrap()
        );
        assert_eq!(budget.actual_priority_fee_lamports(), 230_001);
        match budget.fee() {
            TxFeeKind::V0Legacy {
                micro_lamports_per_cu,
                actual_total_fee_lamports,
            } => {
                assert_eq!(micro_lamports_per_cu, 1_000_001);
                assert_eq!(actual_total_fee_lamports, 230_001);
            }
            other => panic!("expected V0Legacy fee, got {other:?}"),
        }
        // Exact-division case stays exact.
        assert_eq!(
            ValidatedTxBudget::v0_actual_total_fee(100_000, 25_000).unwrap(),
            2_500
        );
        // Zero price -> zero fee (valid: no priority bid).
        assert_eq!(
            ValidatedTxBudget::v0_actual_total_fee(100_000, 0).unwrap(),
            0
        );
    }

    #[test]
    fn v1_fee_is_absolute_never_multiplied_by_cu() {
        // Same simulated units / headroom, wildly different absolute fees:
        // the stored total is verbatim regardless of the derived CU limit.
        let low =
            ValidatedTxBudget::for_v1_simd0385(100_000, 11_000, 10_000, LOADED_OK, None, 25_000)
                .unwrap();
        let high =
            ValidatedTxBudget::for_v1_simd0385(1_000_000, 11_000, 10_000, LOADED_OK, None, 25_000)
                .unwrap();
        assert_ne!(low.compute_unit_limit(), high.compute_unit_limit());
        assert_eq!(low.actual_priority_fee_lamports(), 25_000);
        assert_eq!(high.actual_priority_fee_lamports(), 25_000);
        let v1 = low.to_v1_budget().unwrap();
        assert_eq!(v1.priority_fee_lamports, 25_000);
        assert_eq!(v1.compute_unit_limit, low.compute_unit_limit());
        // A V0 budget has no V1 representation.
        let v0 =
            ValidatedTxBudget::for_v0_legacy(100_000, 11_000, 0, LOADED_OK, None, 1_000).unwrap();
        assert_eq!(v0.to_v1_budget(), Err(TxBudgetError::WrongTxVersion));
        assert_eq!(
            low.to_compute_budget_instructions(),
            Err(TxBudgetError::WrongTxVersion)
        );
    }

    #[test]
    fn v1_compute_budget_instructions_rejected_and_stripped() {
        // Heap on a V0 budget: validated at construction, but the pinned
        // SDK has no heap ComputeBudget constructor — emission must reject
        // rather than silently drop it.
        let heap_budget =
            ValidatedTxBudget::for_v0_legacy(100_000, 11_000, 0, LOADED_OK, Some(64 * 1024), 1_000)
                .unwrap();
        assert_eq!(
            heap_budget.to_compute_budget_instructions(),
            Err(TxBudgetError::HeapNotSupportedForV0 {
                heap_size: 64 * 1024
            })
        );
        let budget =
            ValidatedTxBudget::for_v0_legacy(100_000, 11_000, 0, LOADED_OK, None, 1_000).unwrap();
        let ixs = budget.to_compute_budget_instructions().unwrap();
        // limit + price + loaded-limit
        assert_eq!(ixs.len(), 3);
        assert!(ixs
            .iter()
            .all(|ix| ix.program_id == COMPUTE_BUDGET_PROGRAM_ID));

        let program = Pubkey::new_unique();
        let swap = Instruction {
            program_id: program,
            accounts: vec![AccountMeta::new_readonly(program, false)],
            data: vec![1, 2, 3],
        };
        let mut mixed = ixs.clone();
        mixed.push(swap.clone());
        assert_eq!(
            ValidatedTxBudget::validate_v1_instructions(&mixed),
            Err(TxBudgetError::ComputeBudgetInstructionInV1)
        );
        let stripped = strip_compute_budget_instructions(&mixed);
        assert_eq!(stripped, vec![swap]);
        assert!(ValidatedTxBudget::validate_v1_instructions(&stripped).is_ok());
        // A bare ComputeBudgetInstruction::set_compute_unit_limit(0)-style ix
        // from the SDK is also caught by program id.
        let zero_limit = ComputeBudgetInstruction::set_compute_unit_limit(0);
        assert_eq!(
            ValidatedTxBudget::validate_v1_instructions(&[zero_limit]),
            Err(TxBudgetError::ComputeBudgetInstructionInV1)
        );
    }

    #[test]
    fn invalid_struct_state_cannot_reach_sealing_conversions() {
        // Regression: fields are private, so code outside this module
        // cannot assemble an invalid budget by struct literal at all
        // (compile-level bypass closed). Inside the module the literal
        // below is still expressible, so the sealing conversions must
        // also fail closed at runtime via `validate_fields`.
        let zero_cu_and_loaded = ValidatedTxBudget {
            compute_unit_limit: 0,
            loaded_accounts_data_size_limit: 0,
            heap_size: Some(33_000),
            fee: TxFeeKind::V1Simd0385 {
                absolute_priority_fee_lamports: 25_000,
            },
        };
        assert_eq!(
            zero_cu_and_loaded.to_v1_budget(),
            Err(TxBudgetError::InvalidComputeUnitLimit { limit: 0 })
        );
        assert_eq!(
            zero_cu_and_loaded.to_compute_budget_instructions(),
            Err(TxBudgetError::InvalidComputeUnitLimit { limit: 0 })
        );

        let zero_loaded = ValidatedTxBudget {
            compute_unit_limit: 100_000,
            loaded_accounts_data_size_limit: 0,
            heap_size: None,
            fee: TxFeeKind::V1Simd0385 {
                absolute_priority_fee_lamports: 25_000,
            },
        };
        assert_eq!(
            zero_loaded.to_v1_budget(),
            Err(TxBudgetError::InvalidLoadedAccountsDataSizeLimit { limit: 0 })
        );

        // V0 stored fee that disagrees with ceil(limit * price / 1e6):
        // 100_000 CU at 25_000 micro-lamports/CU recomputes to 2_500.
        let fee_mismatch = ValidatedTxBudget {
            compute_unit_limit: 100_000,
            loaded_accounts_data_size_limit: LOADED_OK,
            heap_size: None,
            fee: TxFeeKind::V0Legacy {
                micro_lamports_per_cu: 25_000,
                actual_total_fee_lamports: 999,
            },
        };
        assert_eq!(
            fee_mismatch.to_compute_budget_instructions(),
            Err(TxBudgetError::StoredFeeMismatch {
                stored: 999,
                recomputed: 2_500,
            })
        );
        assert_eq!(
            fee_mismatch.to_v1_budget(),
            Err(TxBudgetError::StoredFeeMismatch {
                stored: 999,
                recomputed: 2_500,
            })
        );
    }
}
