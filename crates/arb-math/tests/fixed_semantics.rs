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
fn fee_halfway_rounds_away_from_zero_like_fixed() {
    // amount * fee_sf == 2^59 exactly -> fee/2^60 == 0.5 -> ties away -> 1.
    // (ties-to-even would produce 0 and diverge from the on-chain `fixed` type.)
    let amount = 1u64 << 59;
    let sf = 1u64;
    assert_eq!(reference_fee(amount, sf), Some(1));
    assert_eq!(kamino_flash_loan_fee(amount, sf), Ok(1));
    // 2.5 units -> 3 (ties away), not 2 (ties even).
    let amount = 5u64; // 5 * 2^59 / 2^60 = 2.5
    let sf = 1u64 << 59; // 0.5
    assert_eq!(reference_fee(amount, sf), Some(3));
    assert_eq!(kamino_flash_loan_fee(amount, sf), Ok(3));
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
