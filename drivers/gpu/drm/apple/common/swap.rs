// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Shared swap-ID, completion-timestamp, and swap-ack sequence tracking.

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
