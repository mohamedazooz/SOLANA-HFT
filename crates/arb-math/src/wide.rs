//! Stack-only 512/1024-bit integers for the marginal-route square root.
//!
//! `sqrt_ratio_q256` is `isqrt(floor(numer * 2^512 / denom))`, the same
//! truncation as the analytical solver's Q256 square root. The value is the
//! integer `floor(sqrt(numer/denom) * 2^256)`. It does not allocate.

use core::cmp::Ordering;

/// 512-bit unsigned integer, little-endian limbs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct U512 {
    limbs: [u128; 4],
}

/// 1024-bit unsigned integer, little-endian limbs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct U1024 {
    limbs: [u128; 8],
}

impl U512 {
    /// 512-bit zero.
    pub const ZERO: Self = Self { limbs: [0; 4] };
    /// 512-bit one.
    pub const ONE: Self = Self {
        limbs: [1, 0, 0, 0],
    };

    /// `2^256`, the Q256 unit used by [`sqrt_ratio_q256`].
    pub const Q256_ONE: Self = Self {
        limbs: [0, 0, 1, 0],
    };

    /// Embeds `value` as limb 0, zero-extending to a 512-bit integer.
    pub const fn from_u128(value: u128) -> Self {
        Self {
            limbs: [value, 0, 0, 0],
        }
    }

    /// Returns `true` iff all four limbs are zero.
    pub const fn is_zero(self) -> bool {
        self.limbs[0] == 0 && self.limbs[1] == 0 && self.limbs[2] == 0 && self.limbs[3] == 0
    }

    /// Returns the limbs in little-endian order: index 0 is the least significant 128 bits.
    pub const fn limbs(self) -> [u128; 4] {
        self.limbs
    }

    /// Checked 512-bit addition; `None` on carry out past `2^512 - 1` (never wraps).
    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        let mut limbs = [0u128; 4];
        let mut carry = 0u128;
        for i in 0..4 {
            let (sum, carry_limb) = self.limbs[i].overflowing_add(rhs.limbs[i]);
            let (sum, carry_extra) = sum.overflowing_add(carry);
            limbs[i] = sum;
            carry = u128::from(carry_limb) + u128::from(carry_extra);
        }
        (carry == 0).then_some(Self { limbs })
    }

    /// Checked 512-bit subtraction; `None` when `rhs > self`.
    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        let mut limbs = [0u128; 4];
        let mut borrow = 0u128;
        for i in 0..4 {
            let (diff, borrow_limb) = self.limbs[i].overflowing_sub(rhs.limbs[i]);
            let (diff, borrow_extra) = diff.overflowing_sub(borrow);
            limbs[i] = diff;
            borrow = u128::from(borrow_limb) + u128::from(borrow_extra);
        }
        (borrow == 0).then_some(Self { limbs })
    }

    /// Checked multiplication by a `u128` factor; `None` when the product needs more than 512 bits. A zero factor or zero `self` yields zero.
    pub fn checked_mul_u128(self, factor: u128) -> Option<Self> {
        if factor == 0 || self.is_zero() {
            return Some(Self::ZERO);
        }
        let mut limbs = [0u128; 4];
        let mut carry = 0u128;
        for i in 0..4 {
            let (hi, lo) = super::mul_u128_to_256(self.limbs[i], factor);
            let (lo, carry_lo) = lo.overflowing_add(carry);
            let hi = hi.checked_add(u128::from(carry_lo))?;
            limbs[i] = lo;
            carry = hi;
        }
        (carry == 0).then_some(Self { limbs })
    }

    /// Shift left. `None` when a set bit would leave the 512-bit width.
    pub fn checked_shl(self, bits: u32) -> Option<Self> {
        if bits == 0 {
            return Some(self);
        }
        if bits >= 512 {
            return self.is_zero().then_some(Self::ZERO);
        }
        let limb_shift = (bits / 128) as usize;
        let bit_shift = bits % 128;
        if limb_shift > 0 {
            for limb in &self.limbs[4 - limb_shift..] {
                if *limb != 0 {
                    return None;
                }
            }
        }
        let mut limbs = [0u128; 4];
        limbs[limb_shift..].copy_from_slice(&self.limbs[..(4 - limb_shift)]);
        if bit_shift == 0 {
            return Some(Self { limbs });
        }
        let mut carry = 0u128;
        for limb in &mut limbs {
            let current = *limb;
            *limb = (current << bit_shift) | carry;
            carry = current >> (128 - bit_shift);
        }
        (carry == 0).then_some(Self { limbs })
    }

    fn shr1(self) -> Self {
        let mut limbs = [0u128; 4];
        for i in 0..4 {
            let low_of_next = if i + 1 < 4 {
                self.limbs[i + 1] << 127
            } else {
                0
            };
            limbs[i] = (self.limbs[i] >> 1) | low_of_next;
        }
        Self { limbs }
    }

    /// `ceil(self / 2)`.
    fn div_ceil_2(self) -> Option<Self> {
        let quotient = self.shr1();
        if self.limbs[0] & 1 == 1 {
            quotient.checked_add(Self::ONE)
        } else {
            Some(quotient)
        }
    }
}

impl PartialOrd for U512 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for U512 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.limbs.iter().rev().cmp(other.limbs.iter().rev())
    }
}

impl U1024 {
    /// 1024-bit zero.
    pub const ZERO: Self = Self { limbs: [0; 8] };

    /// Embeds `value` as limb 0, zero-extending to a 1024-bit integer.
    pub const fn from_u128(value: u128) -> Self {
        Self {
            limbs: [value, 0, 0, 0, 0, 0, 0, 0],
        }
    }

    /// Zero-extends a `U512` into the low 512 bits of a `U1024`.
    pub const fn from_u512(value: U512) -> Self {
        Self {
            limbs: [
                value.limbs[0],
                value.limbs[1],
                value.limbs[2],
                value.limbs[3],
                0,
                0,
                0,
                0,
            ],
        }
    }

    /// `value * 2^512`. The product always fits in 1024 bits.
    pub const fn from_u512_shl512(value: U512) -> Self {
        Self {
            limbs: [
                0,
                0,
                0,
                0,
                value.limbs[0],
                value.limbs[1],
                value.limbs[2],
                value.limbs[3],
            ],
        }
    }

    /// Returns `true` iff all eight limbs are zero.
    pub const fn is_zero(self) -> bool {
        let mut i = 0;
        while i < 8 {
            if self.limbs[i] != 0 {
                return false;
            }
            i += 1;
        }
        true
    }

    /// Narrows to `u128` (limb 0) iff limbs 1..8 are all zero; otherwise `None`.
    pub fn try_to_u128(self) -> Option<u128> {
        if self.limbs[1..].iter().any(|limb| *limb != 0) {
            None
        } else {
            Some(self.limbs[0])
        }
    }

    /// Narrows to the low 512 bits iff limbs 4..8 are all zero; otherwise `None`.
    pub fn try_to_u512(self) -> Option<U512> {
        if self.limbs[4..].iter().any(|limb| *limb != 0) {
            None
        } else {
            Some(U512 {
                limbs: [self.limbs[0], self.limbs[1], self.limbs[2], self.limbs[3]],
            })
        }
    }

    /// Checked 1024-bit addition; `None` on carry out past `2^1024 - 1` (never wraps).
    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        let mut limbs = [0u128; 8];
        let mut carry = 0u128;
        for i in 0..8 {
            let (sum, carry_limb) = self.limbs[i].overflowing_add(rhs.limbs[i]);
            let (sum, carry_extra) = sum.overflowing_add(carry);
            limbs[i] = sum;
            carry = u128::from(carry_limb) + u128::from(carry_extra);
        }
        (carry == 0).then_some(Self { limbs })
    }

    /// Checked 1024-bit subtraction; `None` when `rhs > self`.
    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        let mut limbs = [0u128; 8];
        let mut borrow = 0u128;
        for i in 0..8 {
            let (diff, borrow_limb) = self.limbs[i].overflowing_sub(rhs.limbs[i]);
            let (diff, borrow_extra) = diff.overflowing_sub(borrow);
            limbs[i] = diff;
            borrow = u128::from(borrow_limb) + u128::from(borrow_extra);
        }
        (borrow == 0).then_some(Self { limbs })
    }

    /// Checked multiplication by a `u128` factor; `None` when the product needs more than 1024 bits. A zero factor or zero `self` yields zero.
    pub fn checked_mul_u128(self, factor: u128) -> Option<Self> {
        if factor == 0 || self.is_zero() {
            return Some(Self::ZERO);
        }
        let mut limbs = [0u128; 8];
        let mut carry = 0u128;
        for i in 0..8 {
            let (hi, lo) = super::mul_u128_to_256(self.limbs[i], factor);
            let (lo, carry_lo) = lo.overflowing_add(carry);
            let hi = hi.checked_add(u128::from(carry_lo))?;
            limbs[i] = lo;
            carry = hi;
        }
        (carry == 0).then_some(Self { limbs })
    }

    /// Multiply by `2^256`. `None` when the high 256 bits are nonzero.
    pub fn checked_shl256(self) -> Option<Self> {
        if self.limbs[6] != 0 || self.limbs[7] != 0 {
            return None;
        }
        Some(Self {
            limbs: [
                0,
                0,
                self.limbs[0],
                self.limbs[1],
                self.limbs[2],
                self.limbs[3],
                self.limbs[4],
                self.limbs[5],
            ],
        })
    }

    /// Compares `self` against `rhs` widened to 1024 bits: any nonzero limb in 4..8 makes `self` greater (such a value is at least `2^512`, above every `U512`); otherwise the low limbs compare most-significant first.
    pub fn cmp_u512(self, rhs: &U512) -> Ordering {
        if self.limbs[4..].iter().any(|limb| *limb != 0) {
            return Ordering::Greater;
        }
        self.limbs[..4].iter().rev().cmp(rhs.limbs.iter().rev())
    }

    fn bit(self, index: u32) -> u128 {
        let limb = (index / 128) as usize;
        let offset = index % 128;
        (self.limbs[limb] >> offset) & 1
    }

    fn set_bit(&mut self, index: u32) {
        let limb = (index / 128) as usize;
        let offset = index % 128;
        self.limbs[limb] |= 1u128 << offset;
    }

    fn shl1_with_bit(self, bit: u128) -> Option<Self> {
        if self.limbs[7] >> 127 != 0 {
            return None;
        }
        let mut limbs = [0u128; 8];
        let mut carry = bit;
        for i in 0..8 {
            let top = self.limbs[i] >> 127;
            limbs[i] = (self.limbs[i] << 1) | carry;
            carry = top;
        }
        Some(Self { limbs })
    }

    fn checked_sub_u512(self, rhs: &U512) -> Option<Self> {
        let mut limbs = self.limbs;
        let mut borrow = 0u128;
        for i in 0..4 {
            let (diff, borrow_limb) = limbs[i].overflowing_sub(rhs.limbs[i]);
            let (diff, borrow_extra) = diff.overflowing_sub(borrow);
            limbs[i] = diff;
            borrow = u128::from(borrow_limb) + u128::from(borrow_extra);
        }
        if borrow != 0 {
            for limb in limbs.iter_mut().skip(4) {
                let (diff, borrow_limb) = limb.overflowing_sub(borrow);
                *limb = diff;
                borrow = u128::from(borrow_limb);
                if borrow == 0 {
                    break;
                }
            }
        }
        (borrow == 0).then_some(Self { limbs })
    }

    /// Floor quotient of `self / denom`.
    pub fn div_floor_u512(self, denom: U512) -> Option<Self> {
        if denom.is_zero() {
            return None;
        }
        let mut quotient = Self::ZERO;
        let mut remainder = Self::ZERO;
        for index in (0..1024u32).rev() {
            remainder = remainder.shl1_with_bit(self.bit(index))?;
            if remainder.cmp_u512(&denom) != Ordering::Less {
                remainder = remainder.checked_sub_u512(&denom)?;
                quotient.set_bit(index);
            }
        }
        Some(quotient)
    }
}

impl PartialOrd for U1024 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for U1024 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.limbs.iter().rev().cmp(other.limbs.iter().rev())
    }
}

fn add_u256_at(limbs: &mut [u128; 8], index: usize, hi: u128, lo: u128) -> bool {
    if index >= 8 {
        return hi == 0 && lo == 0;
    }
    let (sum, carry_lo) = limbs[index].overflowing_add(lo);
    limbs[index] = sum;
    let mut carry = u128::from(carry_lo);
    if index + 1 >= 8 {
        return carry == 0 && hi == 0;
    }
    let (sum, carry_hi) = limbs[index + 1].overflowing_add(hi);
    let (sum, carry_extra) = sum.overflowing_add(carry);
    limbs[index + 1] = sum;
    carry = u128::from(carry_hi) + u128::from(carry_extra);
    let mut cursor = index + 2;
    while carry != 0 {
        if cursor >= 8 {
            return false;
        }
        let (sum, next) = limbs[cursor].overflowing_add(carry);
        limbs[cursor] = sum;
        carry = u128::from(next);
        cursor += 1;
    }
    true
}

fn square_u512(value: &U512) -> Option<U1024> {
    let mut limbs = [0u128; 8];
    for i in 0..4 {
        for j in 0..4 {
            let (hi, lo) = super::mul_u128_to_256(value.limbs[i], value.limbs[j]);
            if !add_u256_at(&mut limbs, i + j, hi, lo) {
                return None;
            }
        }
    }
    Some(U1024 { limbs })
}

fn isqrt_u1024(value: &U1024) -> Option<U512> {
    if value.is_zero() {
        return Some(U512::ZERO);
    }
    let mut lo = U512::ZERO;
    let mut hi = U512 {
        limbs: [u128::MAX; 4],
    };
    while lo != hi {
        let span = hi.checked_sub(lo)?;
        let mid = lo.checked_add(span.div_ceil_2()?)?;
        let square_fits = match square_u512(&mid) {
            Some(square) => square <= *value,
            None => false,
        };
        if square_fits {
            lo = mid;
        } else {
            hi = mid.checked_sub(U512::ONE)?;
        }
    }
    Some(lo)
}

/// Floor of `sqrt(numer / denom) * 2^256`.
///
/// This is `isqrt(floor(numer * 2^512 / denom))`. `None` when `denom` is zero
/// or a square in the search does not fit in 1024 bits.
pub fn sqrt_ratio_q256(numer: U512, denom: U512) -> Option<U512> {
    if denom.is_zero() {
        return None;
    }
    if numer.is_zero() {
        return Some(U512::ZERO);
    }
    let shifted = U1024::from_u512_shl512(numer);
    let quotient = shifted.div_floor_u512(denom)?;
    isqrt_u1024(&quotient)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqrt_ratio_q256_perfect_squares() {
        let four = sqrt_ratio_q256(U512::from_u128(4), U512::ONE).unwrap();
        let mut expected = U512::Q256_ONE;
        expected = expected.checked_shl(1).unwrap();
        assert_eq!(four, expected);

        let nine = sqrt_ratio_q256(U512::from_u128(9), U512::ONE).unwrap();
        let three = U512::Q256_ONE
            .checked_mul_u128(2)
            .unwrap()
            .checked_add(U512::Q256_ONE)
            .unwrap();
        assert_eq!(nine, three);

        let quarter = sqrt_ratio_q256(U512::ONE, U512::from_u128(4)).unwrap();
        let half = U512 {
            limbs: [0, 1u128 << 127, 0, 0],
        };
        assert_eq!(quarter, half);
    }

    #[test]
    fn sqrt_ratio_q256_rejects_zero_denominator() {
        assert!(sqrt_ratio_q256(U512::ONE, U512::ZERO).is_none());
        assert_eq!(
            sqrt_ratio_q256(U512::ZERO, U512::from_u128(5)).unwrap(),
            U512::ZERO
        );
    }

    #[test]
    fn sqrt_ratio_q256_is_floor_of_scaled_square() {
        let cases = [(2u128, 1u128), (3, 5), (10u128.pow(18), 10u128.pow(9) + 3)];
        for (numer, denom) in cases {
            let root = sqrt_ratio_q256(U512::from_u128(numer), U512::from_u128(denom)).unwrap();
            let shifted = U1024::from_u512_shl512(U512::from_u128(numer));
            let quotient = shifted.div_floor_u512(U512::from_u128(denom)).unwrap();
            let square = square_u512(&root).unwrap();
            assert!(square <= quotient, "numer={numer} denom={denom}");
            let next = root.checked_add(U512::ONE).unwrap();
            let next_square = square_u512(&next).unwrap();
            assert!(next_square > quotient, "numer={numer} denom={denom}");
        }
    }

    #[test]
    fn u512_mul_shift_overflows_instead_of_wrapping() {
        let shifted = U512::ONE.checked_shl(400).unwrap();
        assert!(shifted.checked_mul_u128(u128::MAX).is_none());
        assert!(U512::ONE.checked_shl(512).is_none());
        assert_eq!(U512::ZERO.checked_shl(512), Some(U512::ZERO));
        assert_eq!(
            U1024::from_u128(100)
                .div_floor_u512(U512::from_u128(7))
                .unwrap()
                .try_to_u128(),
            Some(14)
        );
    }

    #[test]
    fn u1024_add_sub_round_trip() {
        let left = U1024::from_u128(u128::MAX);
        let right = U1024::from_u128(2);
        let sum = left.checked_add(right).unwrap();
        assert_eq!(sum.checked_sub(right).unwrap(), left);
        assert!(U1024::from_u128(1)
            .checked_sub(U1024::from_u128(2))
            .is_none());
    }
}
