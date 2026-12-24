// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Shared display binary64 brightness helpers.

/// Fixed-point brightness scale: `1 nit = 1000 milli-nits`.
pub(crate) const MILLI_NITS_PER_NIT: u32 = 1000;

/// Encodes a fixed-point `milli_nits` value (`milli_nits / 1000.0` nits) into
/// IEEE-754 binary64 bits without using kernel floating-point registers or
/// 128-bit division helpers.
#[inline]
pub(crate) const fn milli_nits_to_binary64(milli_nits: u32) -> u64 {
    if milli_nits == 0 {
        return 0;
    }
    let mut num: u64 = milli_nits as u64;
    let mut den: u64 = MILLI_NITS_PER_NIT as u64;
    let mut exp: i32 = 0;

    while num < den {
        num <<= 1;
        exp -= 1;
    }
    while num >= (den << 1) {
        den <<= 1;
        exp += 1;
    }

    // Extract 54 bits (1 implicit + 52 mantissa + 1 rounding bit) via binary long division.
    let mut rem = num;
    let mut bits: u64 = 0;
    let mut i = 0;
    while i < 54 {
        bits <<= 1;
        if rem >= den {
            rem -= den;
            bits |= 1;
        }
        rem <<= 1;
        i += 1;
    }

    let mut mant = (bits + 1) >> 1;
    if mant == (1u64 << 53) {
        mant >>= 1;
        exp += 1;
    }
    let exp_bits = ((exp + 1023) as u64) << 52;
    let frac = mant & ((1u64 << 52) - 1);
    exp_bits | frac
}

/// Binary64 bit representation of `1.0` used for `bl_scale` / `bl_scale_inverse`.
pub(crate) const BINARY64_ONE: u64 = 0x3ff0_0000_0000_0000;
