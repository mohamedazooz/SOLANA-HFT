//! Cross-verification of arb-math fixed-point helpers against the real
//! `fixed` crate type used by KLend on chain (U68F60 == `Fraction`).
//!
//! Uses the proptest `TestRunner` API directly so the property cases run in
//! integration-test context without relying on macro re-exports.

use arb_math::{kamino_flash_loan_fee, SF60_ONE};
use fixed::types::U68F60;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};

fn reference_fee(amount: u64, fee_sf: u64) -> Option<u64> {
    let rate = U68F60::from_bits(u128::from(fee_sf));
    let amount_f = U68F60::from_num(amount);
    if rate == U68F60::ZERO || amount == 0 {
        return Some(0);
    }
    let fee_f = amount_f * rate;
    let fee_f = fee_f.max(U68F60::from_num(1u64));
    if fee_f >= amount_f {
        return None;
    }
    Some(fee_f.round().to_num::<u64>())
}

#[test]
fn sf60_one_is_two_pow_sixty() {
    assert_eq!(SF60_ONE, U68F60::ONE.to_bits());
}

#[test]
fn fixed_mul_is_exact_for_integer_amount() {
    let mut runner = TestRunner::new(Config::default());
    let strategy = (any::<u64>(), (0u64..(1u64 << 40)));
    let result = runner.run(&strategy, |(amount, sf)| {
        let rate = U68F60::from_bits(u128::from(sf));
        let amount_f = U68F60::from_num(amount);
        let product = amount_f * rate;
        prop_assert_eq!(product.to_bits(), u128::from(amount) * u128::from(sf));
        Ok(())
    });
    assert!(result.is_ok());
}

#[test]
fn fee_matches_reference_implementation() {
    let mut runner = TestRunner::new(Config::default());
    let strategy = (any::<u64>(), (0u64..(1u64 << 40)));
    let result = runner.run(&strategy, |(amount, sf)| {
        let ours = kamino_flash_loan_fee(amount, sf);
        let expected = reference_fee(amount, sf);
        match (ours, expected) {
            (Ok(a), Some(b)) => prop_assert_eq!(a, b),
            (Err(_), None) => {}
            (ours, expected) => {
                return Err(proptest::test_runner::TestCaseError::fail(format!(
                    "ours={ours:?} expected={expected:?} amount={amount} sf={sf}"
                )));
            }
        }
        Ok(())
    });
    assert!(result.is_ok());
}
