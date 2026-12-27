//! Unified cost model, freshness-bounded PriceOracle, Token-2022 transfer fee
//! accounting, and zero-sum double-entry ledger primitives.
//!
//! No floating-point math and no network I/O live here.

use arb_errors::{ArbError, ArbResult, MathError, RiskRejection};
use arb_math::{checked_add, mul_div_ceil};
use solana_pubkey::Pubkey;

/// Wrapped SOL mint address; conversion to lamports is the exact identity 1:1.
pub const WSOL_MINT: Pubkey = Pubkey::from_str_const("So11111111111111111111111111111111111111112");

/// Provenance-stamped exchange rate from 1 lamport to loan-mint raw units (`num / den`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OracleQuote {
    /// Numerator of the ratio of raw loan-mint units per lamport (`price_num / price_den`).
    pub price_num: u64,
    /// Denominator of the ratio of raw loan-mint units per lamport.
    pub price_den: u64,
    /// Confidence width of this quote, in basis points.
    pub confidence_bps: u64,
    /// Snapshot slot at which this quote was observed.
    pub slot: u64,
    /// Observation time of this quote, Unix milliseconds.
    pub timestamp_ms: u64,
    /// Name of the provider or source that produced this quote.
    pub source: String,
    /// Stable identifier of this oracle quote (source, mint, and ratio), frozen onto ledger lines.
    pub oracle_id: String,
}

impl OracleQuote {
    /// Identity quote when the loan asset itself is WSOL.
    pub fn wsol_identity(slot: u64, timestamp_ms: u64) -> Self {
        Self {
            price_num: 1,
            price_den: 1,
            confidence_bps: 0,
            slot,
            timestamp_ms,
            source: "wsol-identity".to_string(),
            oracle_id: "wsol:identity:1/1".to_string(),
        }
    }

    /// Validated `(price_num, price_den)` ratio; rejects a zero numerator or denominator as an unknown fee input.
    pub fn ratio(&self) -> ArbResult<(u64, u64)> {
        if self.price_num == 0 || self.price_den == 0 {
            return Err(ArbError::Risk(RiskRejection::UnknownFeeInput(
                "oracle returned zero numerator or denominator".into(),
            )));
        }
        Ok((self.price_num, self.price_den))
    }
}

/// Validates oracle freshness and confidence width before any execution decision.
pub fn validate_oracle_quote(
    quote: &OracleQuote,
    now_ms: u64,
    max_age_ms: u64,
    max_confidence_bps: u64,
) -> ArbResult<()> {
    let _ = quote.ratio()?;
    if max_age_ms > 0 {
        let age_ms = now_ms.saturating_sub(quote.timestamp_ms);
        if age_ms > max_age_ms {
            return Err(ArbError::Risk(RiskRejection::OracleStale {
                age_ms,
                max_age_ms,
            }));
        }
    }
    if max_confidence_bps > 0 && quote.confidence_bps > max_confidence_bps {
        return Err(ArbError::Risk(RiskRejection::OracleConfidence {
            confidence_bps: quote.confidence_bps,
            max_confidence_bps,
        }));
    }
    Ok(())
}

/// Abstract oracle for lamports -> loan-mint conversion.
pub trait PriceOracle: Send + Sync {
    /// Value lamports in `loan_mint` raw units for `loan_reserve` at `slot`/`now_ms`, using `cluster_unix_timestamp` as the cluster clock.
    fn quote_lamports_to_loan(
        &self,
        loan_mint: &Pubkey,
        loan_reserve: &Pubkey,
        slot: u64,
        now_ms: u64,
        cluster_unix_timestamp: i64,
    ) -> ArbResult<OracleQuote>;
}

/// Deterministic oracle backed by explicit operator configuration and WSOL identity.
#[derive(Debug, Clone)]
pub struct StaticConfigOracle {
    /// Configured raw loan-mint units per lamport as `(num, den)`; `None` rejects every non-WSOL loan mint.
    pub configured_raw_per_lamport: Option<(u64, u64)>,
    /// Timestamp (Unix ms) the configured ratio was observed; `0` falls back to the caller's `now_ms`.
    pub observed_at_ms: u64,
    /// Slot the configured ratio was observed at; `0` falls back to the caller's slot.
    pub observed_slot: u64,
    /// Confidence width (bps) stamped onto every quote produced by this oracle.
    pub confidence_bps: u64,
}

impl StaticConfigOracle {
    /// Build a static oracle from an explicit `(num, den)` ratio (or `None`), its observation slot, and observation time; confidence starts at 0 bps.
    pub fn new(
        configured_raw_per_lamport: Option<(u64, u64)>,
        observed_slot: u64,
        observed_at_ms: u64,
    ) -> Self {
        Self {
            configured_raw_per_lamport,
            observed_at_ms,
            observed_slot,
            confidence_bps: 0,
        }
    }
}

impl PriceOracle for StaticConfigOracle {
    fn quote_lamports_to_loan(
        &self,
        loan_mint: &Pubkey,
        _loan_reserve: &Pubkey,
        slot: u64,
        now_ms: u64,
        _cluster_unix_timestamp: i64,
    ) -> ArbResult<OracleQuote> {
        if *loan_mint == WSOL_MINT {
            return Ok(OracleQuote::wsol_identity(slot, now_ms));
        }
        let (num, den) = self.configured_raw_per_lamport.ok_or_else(|| {
            ArbError::Risk(RiskRejection::UnknownFeeInput(format!(
                "missing oracle valuation for non-WSOL loan mint {loan_mint}"
            )))
        })?;
        if num == 0 || den == 0 {
            return Err(ArbError::Risk(RiskRejection::UnknownFeeInput(
                "configured static oracle valuation has zero term".into(),
            )));
        }
        Ok(OracleQuote {
            price_num: num,
            price_den: den,
            confidence_bps: self.confidence_bps,
            slot: if self.observed_slot > 0 {
                self.observed_slot
            } else {
                slot
            },
            timestamp_ms: if self.observed_at_ms > 0 {
                self.observed_at_ms
            } else {
                now_ms
            },
            source: "static-config".to_string(),
            oracle_id: format!("static-config:{loan_mint}:{num}/{den}"),
        })
    }
}

/// Unified Token-2022 TransferFee exact ceiling computation (matches SPL Token-2022
/// `calculate_epoch_fee` ceiling division and `maximum_fee` cap).
pub fn token2022_transfer_fee_ceil(
    amount: u64,
    transfer_fee_basis_points: u16,
    maximum_fee: u64,
) -> ArbResult<u64> {
    if amount == 0 || transfer_fee_basis_points == 0 {
        return Ok(0);
    }
    let fee = mul_div_ceil(
        u128::from(amount),
        u128::from(transfer_fee_basis_points),
        10_000,
    )?;
    let fee_u64 = u64::try_from(fee).map_err(|_| ArbError::Math(MathError::NotU64))?;
    Ok(fee_u64.min(maximum_fee))
}

/// Accounts in the institutional double-entry ledger (Plan §6.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LedgerAccount {
    /// Loan-token asset account holding the loan-token delta of a settlement.
    AssetLoanToken,
    /// Flash-loan origination-fee expense, in loan-token raw units.
    ExpenseFlashFee,
    /// Base network (signature) fee expense, in lamports.
    ExpenseNetworkFee,
    /// Compute-unit priority-fee expense, in lamports.
    ExpensePriorityFee,
    /// Validator/Jito tip expense, in lamports.
    ExpenseJitoTip,
    /// Associated-token-account rent asset (delta), in lamports.
    AssetAtaRent,
    /// Realized-PnL income account (credited when realized PnL is positive), in lamports.
    IncomeRealizedPnl,
    /// Counterparty clearing account that balances the journal to zero in each unit.
    ClearingCounterparty,
}

impl LedgerAccount {
    /// Stable ledger string for this account (for example `expense:flash_fee`), persisted with journal lines.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AssetLoanToken => "asset:loan_token",
            Self::ExpenseFlashFee => "expense:flash_fee",
            Self::ExpenseNetworkFee => "expense:network_fee",
            Self::ExpensePriorityFee => "expense:priority_fee",
            Self::ExpenseJitoTip => "expense:jito_tip",
            Self::AssetAtaRent => "asset:ata_rent",
            Self::IncomeRealizedPnl => "income:realized_pnl",
            Self::ClearingCounterparty => "clearing:onchain_settlement",
        }
    }
}

/// Currency unit for a double-entry posting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LedgerUnit {
    /// Amounts denominated in lamports.
    Lamports,
    /// Amounts denominated in raw loan-mint units.
    LoanTokenRaw,
}

/// One signed posting line (`positive` = debit, `negative` = credit).
/// All entries for a single transaction sum to zero within each `LedgerUnit`
/// (and after conversion using the frozen `oracle_id`/`price_num`/`price_den`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoubleEntryLine {
    /// Transaction signature this line belongs to.
    pub signature: String,
    /// Ledger account debited or credited by this line.
    pub account: LedgerAccount,
    /// Currency unit of `signed_amount`.
    pub unit: LedgerUnit,
    /// Signed amount: positive is a debit, negative a credit, in `unit`.
    pub signed_amount: i128,
    /// Oracle quote identifier frozen at posting time.
    pub oracle_id: String,
    /// Numerator of the frozen lamport valuation ratio used for this line.
    pub oracle_price_num: u64,
    /// Denominator of the frozen lamport valuation ratio used for this line.
    pub oracle_price_den: u64,
    /// Slot the transaction landed in.
    pub slot: u64,
}

/// Builds a balanced zero-sum set of double-entry lines for a finalized transaction.
#[allow(clippy::too_many_arguments)]
pub fn build_double_entry_journal(
    signature: &str,
    slot: u64,
    oracle: &OracleQuote,
    loan_token_delta_raw: i128,
    flash_fee_raw: u64,
    base_fee_lamports: u64,
    priority_fee_lamports: u64,
    tip_lamports: u64,
    ata_rent_delta_lamports: i128,
    realized_pnl_lamports: i64,
) -> ArbResult<Vec<DoubleEntryLine>> {
    let (price_num, price_den) = oracle.ratio()?;
    let mut lines = Vec::new();
    let push = |lines: &mut Vec<DoubleEntryLine>,
                account: LedgerAccount,
                unit: LedgerUnit,
                signed_amount: i128| {
        if signed_amount != 0 {
            lines.push(DoubleEntryLine {
                signature: signature.to_string(),
                account,
                unit,
                signed_amount,
                oracle_id: oracle.oracle_id.clone(),
                oracle_price_num: price_num,
                oracle_price_den: price_den,
                slot,
            });
        }
    };

    // Loan-token postings balance to zero in LoanTokenRaw.
    push(
        &mut lines,
        LedgerAccount::AssetLoanToken,
        LedgerUnit::LoanTokenRaw,
        loan_token_delta_raw,
    );
    push(
        &mut lines,
        LedgerAccount::ExpenseFlashFee,
        LedgerUnit::LoanTokenRaw,
        i128::from(flash_fee_raw),
    );
    let flash_fee = i128::from(flash_fee_raw);
    let token_sum = loan_token_delta_raw
        .checked_add(flash_fee)
        .ok_or(MathError::AddOverflow)?;
    let token_counterparty = token_sum.checked_neg().ok_or(MathError::NegOverflow)?;
    push(
        &mut lines,
        LedgerAccount::ClearingCounterparty,
        LedgerUnit::LoanTokenRaw,
        token_counterparty,
    );

    // Lamport postings balance to zero in Lamports.
    push(
        &mut lines,
        LedgerAccount::ExpenseNetworkFee,
        LedgerUnit::Lamports,
        i128::from(base_fee_lamports),
    );
    push(
        &mut lines,
        LedgerAccount::ExpensePriorityFee,
        LedgerUnit::Lamports,
        i128::from(priority_fee_lamports),
    );
    push(
        &mut lines,
        LedgerAccount::ExpenseJitoTip,
        LedgerUnit::Lamports,
        i128::from(tip_lamports),
    );
    push(
        &mut lines,
        LedgerAccount::AssetAtaRent,
        LedgerUnit::Lamports,
        ata_rent_delta_lamports,
    );
    // Income is a credit when positive (`-realized_pnl_lamports`).
    let income = i128::from(realized_pnl_lamports)
        .checked_neg()
        .ok_or(MathError::NegOverflow)?;
    push(
        &mut lines,
        LedgerAccount::IncomeRealizedPnl,
        LedgerUnit::Lamports,
        income,
    );
    let lamport_sum = i128::from(base_fee_lamports)
        .checked_add(i128::from(priority_fee_lamports))
        .and_then(|s| s.checked_add(i128::from(tip_lamports)))
        .and_then(|s| s.checked_add(ata_rent_delta_lamports))
        .ok_or(MathError::AddOverflow)?;
    let lamport_sum = lamport_sum
        .checked_sub(i128::from(realized_pnl_lamports))
        .ok_or(MathError::SubUnderflow)?;
    let clearing_counterparty = lamport_sum.checked_neg().ok_or(MathError::NegOverflow)?;
    push(
        &mut lines,
        LedgerAccount::ClearingCounterparty,
        LedgerUnit::Lamports,
        clearing_counterparty,
    );

    verify_double_entry_zero_sum(&lines)?;
    Ok(lines)
}

/// Verifies that debits + credits == 0 in every unit across `lines`.
pub fn verify_double_entry_zero_sum(lines: &[DoubleEntryLine]) -> ArbResult<()> {
    let mut lamports_sum: i128 = 0;
    let mut token_sum: i128 = 0;
    for line in lines {
        match line.unit {
            LedgerUnit::Lamports => {
                lamports_sum = lamports_sum
                    .checked_add(line.signed_amount)
                    .ok_or(ArbError::Math(MathError::AddOverflow))?;
            }
            LedgerUnit::LoanTokenRaw => {
                token_sum = token_sum
                    .checked_add(line.signed_amount)
                    .ok_or(ArbError::Math(MathError::AddOverflow))?;
            }
        }
    }
    if lamports_sum != 0 || token_sum != 0 {
        return Err(ArbError::Risk(RiskRejection::Reconciliation(format!(
            "double-entry imbalance: lamports={lamports_sum}, loan_token_raw={token_sum}"
        ))));
    }
    Ok(())
}

/// Conservative cost conversion in raw units using `OracleQuote`.
pub fn convert_lamports_with_oracle(
    lamports: u64,
    loan_mint: &Pubkey,
    oracle: &OracleQuote,
) -> ArbResult<u64> {
    if lamports == 0 {
        return Ok(0);
    }
    if *loan_mint == WSOL_MINT {
        return Ok(lamports);
    }
    let (num, den) = oracle.ratio()?;
    let raw = mul_div_ceil(u128::from(lamports), u128::from(num), u128::from(den))?;
    u64::try_from(raw).map_err(|_| ArbError::Math(MathError::NotU64))
}

/// Canonical profit denomination: convert a signed loan-mint raw amount
/// into lamports (the single accounting currency for cross-route
/// ranking, thresholds, and realized-PnL comparison).
///
/// `raw_per_lamport = (num, den)` means one lamport buys `num/den` raw
/// loan units, so `lamports = raw * den / num` with floor division
/// toward negative infinity (gains round down, losses round away from
/// zero — always against the bot). Returns `None` when the ratio is
/// missing/invalid or the checked multiplication overflows: unknown
/// valuation is never silently treated as zero.
pub fn convert_loan_raw_to_lamports(
    net_raw: i128,
    raw_per_lamport: Option<(u64, u64)>,
) -> Option<i128> {
    let (num, den) = raw_per_lamport?;
    if num == 0 {
        return None;
    }
    let numerator = net_raw.checked_mul(i128::from(den))?;
    Some(numerator.div_euclid(i128::from(num)))
}

/// Canonical net-profit waterfall (single subtraction, no double count).
///
/// `gross_edge_raw` is `final_amount_out - borrowed_amount`: already net
/// of DEX trading fees, price impact, dynamic fees, and Token-2022
/// transfer fees embedded in the quotes, so none of those are deducted
/// again here. This function deducts exactly the costs that are NOT in
/// the quote: the flash-loan origination fee (raw loan units) and the
/// external lamport costs already converted into loan units by the
/// caller (base fee + V1 priority fee + Jito tip + other, ceiling).
pub fn net_profit_waterfall(
    gross_edge_raw: i128,
    flash_fee_raw: u64,
    external_costs_loan_raw: i128,
) -> Option<i128> {
    gross_edge_raw
        .checked_sub(i128::from(flash_fee_raw))?
        .checked_sub(external_costs_loan_raw)
}

/// Helper to sum external lamport components checked.
pub fn sum_external_lamports(network: u64, priority: u64, tip: u64) -> ArbResult<u64> {
    checked_add(checked_add(network, priority)?, tip).map_err(ArbError::Math)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn net_profit_waterfall_matches_scan3_regression() {
        // Scan3 WSOL example: gross edge -20, flash fee 1, base fee 5,000.
        assert_eq!(net_profit_waterfall(-20, 1, 5_000), Some(-5_021));
        assert_eq!(net_profit_waterfall(-20, 1, 5_007), Some(-5_028));
        assert_eq!(net_profit_waterfall(-20, 1, 8_500), Some(-8_521));
        // Positive edge: deduct flash + external exactly once.
        assert_eq!(net_profit_waterfall(100_000, 7, 5_000), Some(94_993));
        assert_eq!(net_profit_waterfall(0, 0, 0), Some(0));
    }

    #[test]
    fn loan_raw_to_lamports_uses_canonical_floor_semantics() {
        // WSOL identity: 1 raw unit = 1 lamport.
        assert_eq!(
            convert_loan_raw_to_lamports(1_996_517, Some((1, 1))),
            Some(1_996_517)
        );
        // USDC-like ratio (150 raw per 1e6 lamports... fixture ratio):
        // 150_000 raw * 1_000_000 / 150 = 1_000_000_000 lamports.
        assert_eq!(
            convert_loan_raw_to_lamports(150_000, Some((150, 1_000_000))),
            Some(1_000_000_000)
        );
        // Gains floor down; losses floor away from zero (against the bot).
        assert_eq!(convert_loan_raw_to_lamports(5, Some((3, 2))), Some(3));
        assert_eq!(convert_loan_raw_to_lamports(-5, Some((3, 2))), Some(-4));
        // Unknown valuation is None, never zero.
        assert_eq!(convert_loan_raw_to_lamports(100, None), None);
        assert_eq!(convert_loan_raw_to_lamports(100, Some((0, 1))), None);
    }

    #[test]
    fn oracle_rejects_stale_and_wide_confidence() {
        let q = OracleQuote {
            price_num: 150,
            price_den: 1_000_000,
            confidence_bps: 250,
            slot: 10,
            timestamp_ms: 1_000,
            source: "test".into(),
            oracle_id: "test:1".into(),
        };
        assert!(matches!(
            validate_oracle_quote(&q, 7_000, 5_000, 500),
            Err(ArbError::Risk(RiskRejection::OracleStale { .. }))
        ));
        assert!(matches!(
            validate_oracle_quote(&q, 2_000, 5_000, 200),
            Err(ArbError::Risk(RiskRejection::OracleConfidence { .. }))
        ));
        assert!(validate_oracle_quote(&q, 2_000, 5_000, 300).is_ok());
    }

    #[test]
    fn wsol_identity_oracle_does_not_require_static_config() {
        let oracle = StaticConfigOracle::new(None, 42, 10_000);
        let q = oracle
            .quote_lamports_to_loan(&WSOL_MINT, &WSOL_MINT, 42, 10_000, 1_700_000_000)
            .unwrap();
        assert_eq!(q.price_num, 1);
        assert_eq!(q.price_den, 1);
        assert_eq!(q.source, "wsol-identity");
    }

    #[test]
    fn double_entry_journal_balances_to_zero_in_every_unit() {
        let q = OracleQuote::wsol_identity(55, 1_000);
        let lines = build_double_entry_journal(
            "sig-1", 55, &q, 20_000, 50, 5_000, 1_000, 2_000, 2_039_280, 12_000,
        )
        .unwrap();
        assert!(verify_double_entry_zero_sum(&lines).is_ok());
    }

    #[test]
    fn token2022_transfer_fee_rounds_up_and_caps_at_maximum() {
        assert_eq!(token2022_transfer_fee_ceil(101, 25, 1_000).unwrap(), 1);
        assert_eq!(
            token2022_transfer_fee_ceil(1_000_000, 500, 1_000).unwrap(),
            1_000
        );
    }

    #[test]
    fn failed_tx_settles_fees_only_with_zero_residual() {
        let q = OracleQuote::wsol_identity(77, 1_000);
        let network = 15_000u64;
        let priority = 1_000u64;
        let tip = 0u64;
        let loss = i64::try_from(network + priority + tip).unwrap();
        let lines = build_double_entry_journal(
            "sig-failed",
            77,
            &q,
            0,
            0,
            network,
            priority,
            tip,
            0,
            -loss,
        )
        .unwrap();
        assert!(verify_double_entry_zero_sum(&lines).is_ok());
        assert!(!lines
            .iter()
            .any(|l| matches!(l.account, LedgerAccount::AssetLoanToken)));
        assert!(!lines
            .iter()
            .any(|l| matches!(l.account, LedgerAccount::ExpenseFlashFee)));
        assert!(!lines
            .iter()
            .any(|l| matches!(l.account, LedgerAccount::AssetAtaRent)));
        let fees: i128 = lines
            .iter()
            .filter(|l| {
                matches!(
                    l.account,
                    LedgerAccount::ExpenseNetworkFee | LedgerAccount::ExpensePriorityFee
                )
            })
            .map(|l| l.signed_amount)
            .sum();
        assert_eq!(fees, i128::from(network + priority));
    }

    #[test]
    fn zero_tip_omits_jito_tip_line_and_still_balances() {
        let q = OracleQuote::wsol_identity(78, 1_000);
        let lines =
            build_double_entry_journal("sig-notip", 78, &q, 5_000, 10, 5_000, 500, 0, 0, 4_490)
                .unwrap();
        assert!(!lines
            .iter()
            .any(|l| matches!(l.account, LedgerAccount::ExpenseJitoTip)));
        assert!(verify_double_entry_zero_sum(&lines).is_ok());
    }

    #[test]
    fn new_ata_rent_opening_and_refund_both_balance() {
        let q = OracleQuote::wsol_identity(79, 1_000);
        let opened = build_double_entry_journal(
            "sig-open", 79, &q, 0, 0, 5_000, 0, 0, 2_039_280, -2_044_280,
        )
        .unwrap();
        assert!(opened
            .iter()
            .any(|l| l.account == LedgerAccount::AssetAtaRent && l.signed_amount == 2_039_280));
        assert!(verify_double_entry_zero_sum(&opened).is_ok());

        let refunded = build_double_entry_journal(
            "sig-refund",
            79,
            &q,
            0,
            0,
            5_000,
            0,
            0,
            -2_039_280,
            2_034_280,
        )
        .unwrap();
        assert!(refunded
            .iter()
            .any(|l| l.account == LedgerAccount::AssetAtaRent && l.signed_amount == -2_039_280));
        assert!(verify_double_entry_zero_sum(&refunded).is_ok());
    }

    #[test]
    fn token2022_fee_matches_onchain_ceiling_and_cap_semantics() {
        assert_eq!(token2022_transfer_fee_ceil(0, 500, 10_000).unwrap(), 0);
        assert_eq!(token2022_transfer_fee_ceil(9_999, 0, 10_000).unwrap(), 0);
        assert_eq!(token2022_transfer_fee_ceil(1, 1, 10_000).unwrap(), 1);
        assert_eq!(token2022_transfer_fee_ceil(7, 10_000, 10_000).unwrap(), 7);
        assert_eq!(
            token2022_transfer_fee_ceil(50_000, 10_000, 1_000).unwrap(),
            1_000
        );
        for amount in [
            1u64,
            2,
            3,
            9_999,
            10_000,
            10_001,
            123_456,
            u64::from(u16::MAX),
        ] {
            for bps in [1u16, 25, 30, 500, 1_000, 10_000] {
                let expected = (u128::from(amount) * u128::from(bps))
                    .div_ceil(10_000)
                    .min(u128::from(10_000u64));
                assert_eq!(
                    token2022_transfer_fee_ceil(amount, bps, 10_000).unwrap(),
                    u64::try_from(expected).unwrap(),
                    "amount={amount} bps={bps}"
                );
            }
        }
    }
}
