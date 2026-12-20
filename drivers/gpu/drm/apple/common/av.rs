// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Shared AV / HDMI-DP audio command tables.

/// Firmware-specific EPIC command indices on `AV_ENDPOINT` (`0x29`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct AudioCmdTable {
    /// Open AV audio service.
    pub(crate) open: u32,
    /// Close AV audio service.
    pub(crate) close: u32,
    /// Prepare audio stream with cookie.
    pub(crate) prepare: u32,
    /// Unprepare audio stream.
    pub(crate) unprepare: u32,
    /// Start audio link.
    pub(crate) start_link: u32,
    /// Stop audio link.
    pub(crate) stop_link: u32,
    /// Fetch SAD/audio elements OSSerialize blob.
    pub(crate) get_elements: u32,
    /// Fetch product attributes OSSerialize blob.
    pub(crate) get_product_attrs: u32,
}

/// Command table for M4 (26.6.2) and M5 (27.3.0) firmware.
pub(crate) const AUDIO_CMDS_V13_5: AudioCmdTable = AudioCmdTable {
    open: 4,
    close: 5,
    prepare: 6,
    start_link: 7,
    stop_link: 10,
    unprepare: 11,
    get_elements: 16,
    get_product_attrs: 18,
};
