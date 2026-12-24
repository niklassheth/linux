// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Shared swap-ID, completion-timestamp, and swap-ack sequence tracking, and
//! presentation-time scheduling.

use crate::iface::RefreshIntervals;

/// Tracks swap progress and completion timestamps across all DCP backends.
#[derive(Copy, Clone, Default, Debug)]
pub(crate) struct SwapTracker {
    /// Most recently completed swap ID reported by firmware.
    pub(crate) last_swap_id: u32,
    /// Monotonic counter incremented on every firmware `swap_complete`.
    pub(crate) completed_seq: u64,
    /// Most recent firmware presentation timestamp (`timestamps[2]` in 26.6+).
    pub(crate) last_timestamp: u64,
}

impl SwapTracker {
    /// Creates a fresh swap tracker.
    pub(crate) const fn new() -> Self {
        Self {
            last_swap_id: 0,
            completed_seq: 0,
            last_timestamp: 0,
        }
    }

    /// Records a swap completion reported by firmware.
    #[inline]
    pub(crate) fn record_complete(&mut self, swap_id: u32, timestamp: Option<u64>) {
        self.last_swap_id = swap_id;
        self.completed_seq = self.completed_seq.wrapping_add(1);
        if let Some(ts) = timestamp {
            if ts != 0 {
                self.last_timestamp = ts;
            }
        }
    }

    /// Returns whether `swap_id` completed after `seq_before` was snapshotted
    /// under [`IomfbCore::txn`] (so no newer swap can have completed past it).
    #[inline]
    pub(crate) fn has_completed(&self, seq_before: u64, swap_id: u32) -> bool {
        self.completed_seq != seq_before && self.last_swap_id == swap_id
    }
}

/// Swap lead time assumed until firmware publishes `M3TimingParameters` (2.4 ms).
const FALLBACK_LEAD_NCLKS: u64 = 57_600;

/// Allowance for the `swap_submit` message to reach firmware (200 us; about
/// 110 us at worst was measured on T6050).
const SUBMIT_MARGIN_NCLKS: u64 = 4_800;

/// Presentation timestamps of one swap.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum SwapTiming {
    /// No timestamps: firmware presents at its own cadence.
    None,
    /// Constant timestamps, enough for firmware to run a mode it flags as
    /// variable refresh at its full rate.
    Constant,
    /// Real 24 MHz timestamps.
    Scheduled {
        /// Earliest time at which the frame should be presented.
        target: u64,
        /// Time at which the frame became ready.
        ready: u64,
    },
}

/// Returns the presentation time that keeps a frame, ready at `ready`, on the
/// fixed grid of the fastest refresh rate in `range`.
///
/// `last` is the previous hardware presentation time and `lead` the time that
/// firmware needs a swap ahead of its presentation (`0` if unknown).
pub(crate) fn fixed_presentation_deadline(
    last: u64,
    ready: u64,
    lead: u64,
    range: &RefreshIntervals,
) -> u64 {
    let period = range.minimum;
    // Start a new phase on the first frame and after an idle gap, during which
    // firmware may have changed its own repeat cadence.
    if last == 0 || period == 0 || last > ready || ready - last > range.maximum {
        return ready;
    }
    let lead = if lead != 0 { lead } else { FALLBACK_LEAD_NCLKS };
    let earliest = (ready - last)
        .saturating_add(lead)
        .saturating_add(SUBMIT_MARGIN_NCLKS);
    let count = earliest.div_ceil(period).max(1);
    // Aim slightly before the slot: a target that rounds to just after it
    // would be presented one slot later.
    last.saturating_add(count.saturating_mul(period)) - (period / 1000).max(1)
}
