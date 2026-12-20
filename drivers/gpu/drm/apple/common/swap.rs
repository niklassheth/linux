// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Shared swap-ID, completion-timestamp, and swap-ack sequence tracking.

/// Tracks swap progress and completion timestamps across all DCP backends.
#[derive(Copy, Clone, Default, Debug)]
pub(crate) struct SwapTracker {
    /// Most recently completed swap ID reported by firmware.
    pub(crate) last_swap_id: u32,
    /// Most recent firmware presentation timestamp (`timestamps[0]` in 26.6+).
    pub(crate) last_timestamp: u64,
}

impl SwapTracker {
    /// Creates a fresh swap tracker.
    pub(crate) const fn new() -> Self {
        Self {
            last_swap_id: 0,
            last_timestamp: 0,
        }
    }

    /// Records a swap completion reported by firmware.
    #[inline]
    pub(crate) fn record_complete(&mut self, swap_id: u32, timestamp: Option<u64>) {
        self.last_swap_id = swap_id;
        if let Some(ts) = timestamp {
            if ts != 0 {
                self.last_timestamp = ts;
            }
        }
    }
}
