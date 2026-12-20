// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Shared display binary64 brightness helpers.

/// Encodes an integer `nits` value into IEEE-754 binary64 bits without using
/// kernel floating-point registers.
#[inline]
pub(crate) const fn nits_to_binary64(nits: u32) -> u64 {
    if nits == 0 {
        return 0;
    }
    let exponent = 31 - nits.leading_zeros();
    let exp_bits = ((exponent as u64) + 1023) << 52;
    let mantissa = ((nits as u64) << (52 - exponent)) & ((1u64 << 52) - 1);
    exp_bits | mantissa
}

/// Binary64 bit representation of `1.0` used for `bl_scale` / `bl_scale_inverse`.
pub(crate) const BINARY64_ONE: u64 = 0x3ff0_0000_0000_0000;
