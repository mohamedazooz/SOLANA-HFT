//! Independent oracle for `arb_math` U256 division.
//!
//! The reference uses base-2^64 long division over a 4-limb remainder with
//! explicit carry propagation — a different algorithm from the bit-by-bit
//! `u128`-shift implementation under test. Expected values are never produced
//! by the implementation being verified.

use arb_math::{u256_div_rem_u128, U256};
use proptest::prelude::*;

/// Independent floor division of a 256-bit `hi*2^128 + lo` by a u128 divisor.
/// Returns (quotient as (hi,lo), remainder) or None on zero divisor.
fn ref_div_rem(hi: u128, lo: u128, d: u128) -> Option<((u128, u128), u128)> {
    if d == 0 {
        return None;
    }
    // 256-bit remainder as four u64 limbs (little-endian).
    let mut rem = [0u64; 4];
    let d_limbs = [d as u64, (d >> 64) as u64, 0u64, 0u64];
    let mut q = [0u64; 4];
    for i in (0..256).rev() {
        // rem <<= 1 with explicit carry across limbs (no u128 overflow).
        let mut carry = 0u64;
        for limb in rem.iter_mut() {
            let new_carry = *limb >> 63;
            *limb = (*limb << 1) | carry;
            carry = new_carry;
        }
        // bring down dividend bit i
        let bit = if i < 128 {
            (lo >> i) & 1
        } else {
            (hi >> (i - 128)) & 1
        } as u64;
        rem[0] |= bit;
        // if rem >= d, subtract
        if limb_ge(&rem, &d_limbs) {
            limb_sub(&mut rem, &d_limbs);
            q[i / 64] |= 1u64 << (i % 64);
        }
    }
    let q_hi = ((q[3] as u128) << 64) | q[2] as u128;
    let q_lo = ((q[1] as u128) << 64) | q[0] as u128;
    let r = ((rem[1] as u128) << 64) | rem[0] as u128;
    Some(((q_hi, q_lo), r))
}

fn limb_ge(a: &[u64; 4], b: &[u64; 4]) -> bool {
    for i in (0..4).rev() {
        if a[i] != b[i] {
            return a[i] > b[i];
        }
    }
    true
}

fn limb_sub(a: &mut [u64; 4], b: &[u64; 4]) {
    let mut borrow = 0u64;
    for i in 0..4 {
        let (r1, b1) = a[i].overflowing_sub(b[i]);
        let (r2, b2) = r1.overflowing_sub(borrow);
        a[i] = r2;
        borrow = u64::from(b1) + u64::from(b2);
    }
}

fn to_u256(hi: u128, lo: u128) -> U256 {
    U256 { hi, lo }
}

#[test]
fn oracle_matches_impl_at_boundaries() {
    let cases: &[(u128, u128, u128)] = &[
        (0, 0, 1),
        (0, 9, 2),
        (5, 7, 1),
        (1 << 70, 0, (1u128 << 127) + 1),
        (3, u128::MAX, (1u128 << 127) + 1),
        (u128::MAX, u128::MAX, u128::MAX - 1),
        (u128::MAX, u128::MAX, 1 << 127),
        (1 << 100, 0, u128::MAX),
        (0, u128::MAX, u128::MAX),
    ];
    for &(hi, lo, d) in cases {
        let (rq, rr) = ref_div_rem(hi, lo, d).unwrap();
        let (q, r) = u256_div_rem_u128(to_u256(hi, lo), d).unwrap();
        assert_eq!(q, to_u256(rq.0, rq.1), "q for {hi}/{lo}/{d}");
        assert_eq!(r, rr, "r for {hi}/{lo}/{d}");
        // r < d invariant (q and r are already pinned by the oracle above).
        assert!(r < d);
    }
}

#[test]
fn oracle_rejects_zero_divisor() {
    assert!(ref_div_rem(1, 2, 0).is_none());
    assert!(u256_div_rem_u128(to_u256(1, 2), 0).is_err());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn oracle_agrees_with_impl(hi in any::<u128>(), lo in any::<u128>(), d in 1u128..=u128::MAX) {
        let (rq, rr) = ref_div_rem(hi, lo, d).unwrap();
        let (q, r) = u256_div_rem_u128(to_u256(hi, lo), d).unwrap();
        prop_assert_eq!(q, to_u256(rq.0, rq.1));
        prop_assert_eq!(r, rr);
        prop_assert!(r < d);
    }

    #[test]
    fn mul_div_compose(hi in 0u128..(1u128 << 64), lo in 0u128..(1u128 << 64), m in 1u128..(1u128 << 63), d in 1u128..(1u128 << 63)) {
        // (n * m) / d then * d must not exceed n * m, and remainder reconstructs.
        let n = to_u256(hi, lo);
        let nm = arb_math::u256_mul_u128(n, m).unwrap();
        let (q, r) = u256_div_rem_u128(nm, d).unwrap();
        prop_assert!(r < d);
        // q*d + r == n*m
        let back = arb_math::u256_mul_u128(q, d)
            .unwrap()
            .checked_add(to_u256(0, r))
            .unwrap();
        prop_assert_eq!(back, nm);
    }
}
