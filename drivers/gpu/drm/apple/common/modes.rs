// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Shared display binary64 brightness helpers.

/// Fixed-point brightness scale: `1 nit = 1000 milli-nits`.
pub(crate) const MILLI_NITS_PER_NIT: u32 = 1000;

/// Encodes a fixed-point `milli_nits` value (`milli_nits / 1000.0` nits) into
/// IEEE-754 binary64 bits without using kernel floating-point registers.
#[inline]
pub(crate) const fn milli_nits_to_binary64(milli_nits: u32) -> u64 {
    if milli_nits == 0 {
        return 0;
    }
    // Scale by 2^70 before dividing by 1000 so even 1 mNit (0.001 nit) retains
    // 60+ bits of significand for exact round-to-nearest IEEE-754 binary64.
    let q = ((milli_nits as u128) << 70) / (MILLI_NITS_PER_NIT as u128);
    let msb = 127 - (q.leading_zeros() as i32);
    let mut exp = msb - 70;
    let sig_shift = (msb - 52) as u32;
    let half = 1u128 << (sig_shift - 1);
    let mut mant = (q + half) >> sig_shift;
    if mant == (1u128 << 53) {
        mant >>= 1;
        exp += 1;
    }
    let exp_bits = ((exp + 1023) as u64) << 52;
    let frac = (mant as u64) & ((1u64 << 52) - 1);
    exp_bits | frac
}

/// Binary64 bit representation of `1.0` used for `bl_scale` / `bl_scale_inverse`.
pub(crate) const BINARY64_ONE: u64 = 0x3ff0_0000_0000_0000;
