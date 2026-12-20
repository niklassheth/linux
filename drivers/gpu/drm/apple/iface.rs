// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Shared semantic display types and subsystem traits for the Rust DCP driver.

/// Physical connector type exposed to DRM.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u32)]
pub(crate) enum ConnectorType {
    /// External DisplayPort / USB-C DP alt-mode (`DRM_MODE_CONNECTOR_DisplayPort`).
    DisplayPort = 10,
    /// External HDMI (`DRM_MODE_CONNECTOR_HDMIA`).
    HdmiA = 11,
    /// Internal eDP / PROLED panel (`DRM_MODE_CONNECTOR_eDP`).
    Edp = 14,
}

/// Display power transition kind passed to firmware `set_power_state`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum PowerTransition {
    /// Normal active/idle transition.
    None,
    /// Display-off transition while engine stays alive.
    DisplayOff,
}

/// Firmware `IOMFBDisplayRefresh` timing limits in 24 MHz native ticks.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub(crate) struct RefreshIntervals {
    /// Minimum refresh interval (highest refresh rate).
    pub(crate) minimum: u64,
    /// Maximum refresh interval (lowest refresh rate).
    pub(crate) maximum: u64,
    /// Refresh cadence step / lead time.
    pub(crate) step: u64,
}

impl RefreshIntervals {
    /// Returns `true` if the intervals describe a valid VRR range.
    #[inline]
    pub(crate) const fn is_valid_vrr(&self) -> bool {
        self.minimum != 0 && self.maximum > self.minimum && self.step != 0
    }
}

/// Firmware `M3TimingParameters` (`D413`/`D561`) TSQ lead-time and subframe
/// duration in 24 MHz native ticks.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub(crate) struct M3TimingParams {
    /// Swap submission lead time before VBI (`display-lead-time-nclks`).
    pub(crate) lead_time_nclks: u64,
    /// Active frame or VRR subframe duration (`subframe-duration-nclks`).
    pub(crate) subframe_duration_nclks: u64,
}

/// 2D display rectangle in pixels.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub(crate) struct Rect {
    /// Left X coordinate.
    pub(crate) x: u32,
    /// Top Y coordinate.
    pub(crate) y: u32,
    /// Width in pixels.
    pub(crate) w: u32,
    /// Height in pixels.
    pub(crate) h: u32,
}

/// Canonical mode selection passed to the IOMFB modeset sequence.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub(crate) struct ModeSelection {
    /// Firmware timing mode ID.
    pub(crate) timing_mode_id: u32,
    /// Firmware color mode ID.
    pub(crate) color_mode_id: u32,
    /// Optional bootstrap color mode ID (for 26.6 two-step modeset).
    pub(crate) bootstrap_color_mode_id: Option<u32>,
    /// Whether this timing mode requires VRR-style presentation timestamps.
    pub(crate) mode_vrr: bool,
}
