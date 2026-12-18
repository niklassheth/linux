// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Shared display timing, VRR deadline, and binary64 brightness helpers.

use crate::iface::RefreshIntervals;

/// Encodes an integer `nits` value into IEEE-754 binary64 bits without using
/// kernel floating-point registers.
#[inline]
pub const fn nits_to_binary64(nits: u32) -> u64 {
    if nits == 0 {
        return 0;
    }
    let exponent = 31 - nits.leading_zeros();
    let exp_bits = ((exponent as u64) + 1023) << 52;
    let mantissa = ((nits as u64) << (52 - exponent)) & ((1u64 << 52) - 1);
    exp_bits | mantissa
}

/// Binary64 bit representation of `1.0` used for `bl_scale` / `bl_scale_inverse`.
pub const BINARY64_ONE: u64 = 0x3ff0_0000_0000_0000;

/// Computes the fixed-rate presentation deadline when VRR mode is active on the
/// panel but userspace did not request VRR for this commit.
pub fn fixed_presentation_deadline(
    intervals: RefreshIntervals,
    last_ts: u64,
    ready: u64,
) -> u64 {
    let period = intervals.minimum;
    let lead = intervals.step;
    if last_ts == 0 || period == 0 || last_ts > ready || ready - last_ts > intervals.maximum {
        return ready;
    }

    let delta = ready.saturating_add(lead).saturating_sub(last_ts);
    let count = delta.div_ceil(period).max(1);
    let margin = (period / 1000).max(1);
    last_ts
        .saturating_add(count.saturating_mul(period))
        .saturating_sub(margin)
}

/// Computes `IOMFBDisplayRefresh` `(min_interval, max_interval)` for
/// `set_display_refresh_properties`.
#[inline]
pub const fn refresh_max_interval(
    intervals: RefreshIntervals,
    mode_vrr: bool,
) -> Option<(u64, u64)> {
    if !intervals.is_valid_vrr() {
        return None;
    }
    let max_interval = if mode_vrr {
        intervals.maximum
    } else {
        intervals.minimum
    };
    Some((intervals.minimum, max_interval))
}
