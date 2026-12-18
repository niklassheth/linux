// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Shared semantic display types and subsystem traits for the Rust DCP driver.

pub use crate::config::{AudioLinkModel, BacklightModel};

/// Physical connector type exposed to DRM.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u32)]
pub enum ConnectorType {
    /// External DisplayPort / USB-C DP alt-mode (`DRM_MODE_CONNECTOR_DisplayPort`).
    DisplayPort = 10,
    /// External HDMI (`DRM_MODE_CONNECTOR_HDMIA`).
    HdmiA = 11,
    /// Internal eDP / PROLED panel (`DRM_MODE_CONNECTOR_eDP`).
    Edp = 14,
}

/// Display power transition kind passed to firmware `set_power_state`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum PowerTransition {
    /// Normal active/idle transition.
    None,
    /// Display-off transition while engine stays alive.
    DisplayOff,
    /// Restartable sleep transition.
    RestartableSleep,
    /// Full shutdown transition.
    Shutdown,
}

/// Firmware `IOMFBDisplayRefresh` timing limits in 24 MHz native ticks.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub struct RefreshIntervals {
    /// Minimum refresh interval (highest refresh rate).
    pub minimum: u64,
    /// Maximum refresh interval (lowest refresh rate).
    pub maximum: u64,
    /// Refresh cadence step / lead time.
    pub step: u64,
}

impl RefreshIntervals {
    /// Returns `true` if the intervals describe a valid VRR range.
    #[inline]
    pub const fn is_valid_vrr(&self) -> bool {
        self.minimum != 0 && self.maximum > self.minimum && self.step != 0
    }
}

/// 2D display rectangle in pixels.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub struct Rect {
    /// Left X coordinate.
    pub x: u32,
    /// Top Y coordinate.
    pub y: u32,
    /// Width in pixels.
    pub w: u32,
    /// Height in pixels.
    pub h: u32,
}

/// Canonical mode selection passed to the IOMFB modeset sequence.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub struct ModeSelection {
    /// Firmware timing mode ID.
    pub timing_mode_id: u32,
    /// Firmware color mode ID.
    pub color_mode_id: u32,
    /// Optional bootstrap color mode ID (for 26.6 two-step modeset).
    pub bootstrap_color_mode_id: Option<u32>,
    /// Whether this timing mode is VRR-capable.
    pub mode_vrr: bool,
    /// Whether userspace requested VRR on this commit.
    pub vrr_requested: bool,
    /// Minimum VRR interval / rate metadata.
    pub min_vrr: u32,
    /// Maximum VRR interval / rate metadata.
    pub max_vrr: u32,
}
