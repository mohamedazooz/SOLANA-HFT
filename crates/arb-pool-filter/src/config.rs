//! `FilterConfig`: every threshold of the two-stage gate, in one place.
//!
//! Defaults follow the task spec. `validate()` fails closed on any
//! out-of-domain combination; callers must not run the gates with a
//! config that does not validate.

use crate::types::BPS_ONE;
use solana_pubkey::Pubkey;

/// Well-known mint addresses for the default borrow/quote allowlist.
pub const USDC_MINT: Pubkey =
    Pubkey::from_str_const("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
/// USDT mint (mainnet).
pub const USDT_MINT: Pubkey =
    Pubkey::from_str_const("Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB");
/// Wrapped SOL mint.
pub const WSOL_MINT: Pubkey = Pubkey::from_str_const("So11111111111111111111111111111111111111112");
/// Solana `Instructions` sysvar (required for Kamino flash introspection).
pub const INSTRUCTIONS_SYSVAR: Pubkey =
    Pubkey::from_str_const("Sysvar1nstructions1111111111111111111111111");

/// One Kamino reserve allowlist entry: the only reserve accepted per mint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KaminoReserveAllowlistEntry {
    /// Borrow mint.
    pub mint: Pubkey,
    /// Allowlisted reserve account for that mint.
    pub reserve: Pubkey,
}

/// Full filter configuration.
#[derive(Debug, Clone)]
pub struct FilterConfig {
    /// Quote/borrow mint allowlist (default USDC, USDT, WSOL).
    pub borrow_mints: Vec<Pubkey>,
    /// Kamino reserve allowlist, keyed by borrow mint. Empty = fail closed
    /// (`NoKaminoReserve`) for every static/route evaluation.
    pub kamino_reserves: Vec<KaminoReserveAllowlistEntry>,
    /// Mints with a TransferHook that are explicitly allowlisted.
    pub transfer_hook_allowlist: Vec<Pubkey>,
    /// Reject mints with an active freeze authority.
    pub reject_freeze_authority: bool,
    /// Reject mints with unknown Token-2022 TLV extensions.
    pub reject_unknown_extensions: bool,
    /// Reject TransferHook mints (unless allowlisted).
    pub reject_transfer_hook: bool,

    /// Serialized Transaction v1 limit (default 4096).
    pub max_tx_bytes: u32,
    /// Maximum inline static addresses in a v1 message (default 64, arb-tx).
    pub max_static_accounts: usize,
    /// Number of signatures in the envelope estimate (default 1).
    pub num_signatures: u32,
    /// Allowance (bytes) for v1 header + TransactionConfig fields in the
    /// size estimator. The estimator is a conservative pre-seal bound;
    /// exact sizing remains arb-tx's job at seal time.
    pub v1_config_allowance_bytes: u32,
    /// Kamino borrow instruction data length (bytes) for the estimator.
    pub kamino_borrow_ix_data_len: u16,
    /// Kamino repay instruction data length (bytes) for the estimator.
    pub kamino_repay_ix_data_len: u16,
    /// Worst-case CU for Kamino borrow+repay incl. sysvar introspection.
    pub kamino_cu_overhead: u32,
    /// Compute-unit ceiling for the whole transaction.
    pub max_cu: u32,

    /// Maximum leg age in slots vs. the snapshot head slot (default 1).
    pub max_slot_lag: u64,
    /// Maximum cross-leg slot spread (default 1).
    pub max_leg_slot_skew: u64,
    /// WebSocket silence circuit breaker (default 1000 ms).
    pub max_ws_silence_ms: u64,

    /// Minimum trade size in borrow-mint raw units (depth/quote baseline).
    pub min_trade_size: u64,
    /// Candidate loan size if set (>0); otherwise `min_trade_size` is quoted.
    pub candidate_loan_amount: u64,
    /// Required effective depth as a multiple of the quoted amount (default 15).
    pub min_depth_multiplier: u64,
    /// Maximum hops (default 3).
    pub max_hops: usize,
    /// Adjacent ticks/bins summed into CLMM/DLMM effective depth. This is
    /// descriptive for callers building `LegView::effective_depth_in`; the
    /// hot gate consumes the already-summed value.
    pub adjacent_depth_n: u32,
    /// StableSwap max vault imbalance in bps (default 500 = 5%).
    pub max_imbalance_bps: u32,
    /// Fraction of Kamino `available_amount` that must remain unborrowed,
    /// in bps (0 = may use 100%).
    pub reserve_utilization_buffer_bps: u32,

    /// Minimum net profit in borrow-mint raw units after all costs.
    pub min_profit_buffer_raw: u64,
    /// Minimum net profit in bps of `amount_in` (both must be met; the
    /// larger raw requirement wins).
    pub min_profit_buffer_bps: u32,
    /// Base network fee in lamports.
    pub network_fee_lamports: u64,
    /// Priority fee (absolute total, v1 style) in lamports.
    pub priority_fee_lamports: u64,
    /// Optional Jito tip in lamports.
    pub jito_tip_lamports: u64,
    /// Conversion: borrow-mint raw units per lamport as `(num, den)`.
    /// Required (non-zero) whenever any lamport cost above is non-zero.
    pub raw_per_lamport: Option<(u64, u64)>,
}

impl Default for FilterConfig {
    fn default() -> Self {
        Self {
            borrow_mints: crate::majors::major_mint_pubkeys(),
            kamino_reserves: Vec::new(),
            transfer_hook_allowlist: Vec::new(),
            reject_freeze_authority: true,
            reject_unknown_extensions: true,
            reject_transfer_hook: true,
            max_tx_bytes: 4096,
            max_static_accounts: 64,
            num_signatures: 1,
            v1_config_allowance_bytes: 64,
            kamino_borrow_ix_data_len: 17,
            kamino_repay_ix_data_len: 18,
            kamino_cu_overhead: 60_000,
            max_cu: 1_400_000,
            max_slot_lag: 1,
            max_leg_slot_skew: 1,
            max_ws_silence_ms: 1000,
            min_trade_size: 1_000_000,
            candidate_loan_amount: 0,
            min_depth_multiplier: 15,
            max_hops: 3,
            adjacent_depth_n: 2,
            max_imbalance_bps: 500,
            reserve_utilization_buffer_bps: 0,
            min_profit_buffer_raw: 0,
            min_profit_buffer_bps: 0,
            network_fee_lamports: 5_000,
            priority_fee_lamports: 0,
            jito_tip_lamports: 0,
            raw_per_lamport: None,
        }
    }
}

/// Config validation failure (fail-closed at startup).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// A numeric field is outside its valid domain.
    Invalid(&'static str),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(field) => write!(f, "invalid FilterConfig field: {field}"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl FilterConfig {
    /// Validate every field; `Err` fields are named for operator diagnostics.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let bad = ConfigError::Invalid;
        if self.max_tx_bytes == 0 || self.max_tx_bytes > 4096 {
            return Err(bad("max_tx_bytes"));
        }
        if self.max_static_accounts == 0 || self.max_static_accounts > 64 {
            return Err(bad("max_static_accounts"));
        }
        if self.num_signatures == 0 || self.num_signatures > self.max_static_accounts as u32 {
            return Err(bad("num_signatures"));
        }
        if self.max_cu == 0 || self.max_cu > 1_400_000 {
            return Err(bad("max_cu"));
        }
        if self.max_hops == 0 || self.max_hops > 8 {
            return Err(bad("max_hops"));
        }
        if self.min_trade_size == 0 {
            return Err(bad("min_trade_size"));
        }
        if self.min_depth_multiplier == 0 {
            return Err(bad("min_depth_multiplier"));
        }
        if self.max_imbalance_bps > BPS_ONE {
            return Err(bad("max_imbalance_bps"));
        }
        if self.reserve_utilization_buffer_bps >= BPS_ONE {
            return Err(bad("reserve_utilization_buffer_bps"));
        }
        if self.min_profit_buffer_bps > BPS_ONE {
            return Err(bad("min_profit_buffer_bps"));
        }
        if self.borrow_mints.is_empty() {
            return Err(bad("borrow_mints"));
        }
        let lamport_costs = self
            .network_fee_lamports
            .checked_add(self.priority_fee_lamports)
            .and_then(|v| v.checked_add(self.jito_tip_lamports));
        if lamport_costs.is_none() {
            return Err(bad("lamport_costs_overflow"));
        }
        if lamport_costs == Some(0) && matches!(self.raw_per_lamport, Some((0, _))) {
            return Err(bad("raw_per_lamport"));
        }
        if let Some((num, den)) = self.raw_per_lamport {
            if den == 0 {
                return Err(bad("raw_per_lamport.den"));
            }
            let _ = num;
        }
        Ok(())
    }

    /// `true` if `mint` is on the borrow/quote allowlist.
    pub fn allows_mint(&self, mint: &Pubkey) -> bool {
        self.borrow_mints.iter().any(|m| m == mint)
    }

    /// Allowlisted Kamino reserve for `mint`, if any.
    pub fn kamino_reserve_for(&self, mint: &Pubkey) -> Option<Pubkey> {
        self.kamino_reserves
            .iter()
            .find(|e| e.mint == *mint)
            .map(|e| e.reserve)
    }

    /// `true` if `mint` is on the TransferHook allowlist.
    pub fn allows_transfer_hook(&self, mint: &Pubkey) -> bool {
        self.transfer_hook_allowlist.iter().any(|m| m == mint)
    }

    /// Total lamport-denominated costs (base + priority + tip); `None` on overflow.
    pub fn total_lamport_costs(&self) -> Option<u64> {
        self.network_fee_lamports
            .checked_add(self.priority_fee_lamports)
            .and_then(|v| v.checked_add(self.jito_tip_lamports))
    }

    /// Lamport costs converted to borrow-mint raw units (ceil, conservative).
    /// `Some(0)` when no lamport costs; `None` when costs exist but no
    /// conversion rate was supplied (caller must reject, never assume 0).
    pub fn lamport_costs_raw(&self) -> Option<u64> {
        let total = self.total_lamport_costs()?;
        if total == 0 {
            return Some(0);
        }
        let (num, den) = self.raw_per_lamport?;
        if den == 0 {
            return None;
        }
        let raw =
            arb_math::mul_div_ceil(u128::from(total), u128::from(num), u128::from(den)).ok()?;
        u64::try_from(raw).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_spec() {
        let cfg = FilterConfig::default();
        assert_eq!(cfg.max_tx_bytes, 4096);
        assert_eq!(cfg.max_slot_lag, 1);
        assert_eq!(cfg.max_leg_slot_skew, 1);
        assert_eq!(cfg.min_depth_multiplier, 15);
        assert_eq!(cfg.max_hops, 3);
        assert!(cfg.allows_mint(&USDC_MINT));
        assert!(cfg.allows_mint(&USDT_MINT));
        assert!(cfg.allows_mint(&WSOL_MINT));
        // Default allowlist covers the full major catalog.
        for entry in crate::majors::MAJOR_MINTS {
            assert!(
                cfg.allows_mint(&entry.mint),
                "default allowlist must include {}",
                entry.symbol
            );
        }
        assert!(
            cfg.validate().is_ok(),
            "defaults must validate: {:?}",
            cfg.validate()
        );
    }

    #[test]
    fn validate_rejects_out_of_domain() {
        let cfg = FilterConfig {
            max_tx_bytes: 4097,
            ..FilterConfig::default()
        };
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::Invalid("max_tx_bytes"))
        ));
        let cfg = FilterConfig {
            max_hops: 0,
            ..FilterConfig::default()
        };
        assert!(cfg.validate().is_err());
        let cfg = FilterConfig {
            raw_per_lamport: Some((1, 0)),
            ..FilterConfig::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn lamport_conversion_ceil_and_missing_rate() {
        let mut cfg = FilterConfig {
            network_fee_lamports: 0,
            priority_fee_lamports: 0,
            jito_tip_lamports: 0,
            // min sizes for struct update syntax are fine (no ..Default)
            ..FilterConfig::default()
        };
        assert_eq!(cfg.lamport_costs_raw(), Some(0));
        cfg.priority_fee_lamports = 10;
        assert_eq!(
            cfg.lamport_costs_raw(),
            None,
            "costs without rate must be None"
        );
        cfg.raw_per_lamport = Some((1, 3)); // 10 lamports -> ceil(10/3)=4 raw
        assert_eq!(cfg.lamport_costs_raw(), Some(4));
        let _ = &mut cfg;
    }
}
