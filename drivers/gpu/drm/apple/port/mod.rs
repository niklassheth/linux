// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer 2: Physical display output ports (`EdpPanel`, `FixedHdmi`, `TypecDp`,
//! `Usb4DpIn`), completely decoupled from `DcpEngine` instances.
//!
//! Each physical port owns its own PHY, GPIOs, Type-C mux, or internal panel
//! controller (including the [`PanelController`] hook designed for M5 Pro
//! `K114s` PROLED XDR OLED brightness / AOP `dcp-control` compensation).

pub(crate) mod edp;
pub(crate) mod hdmi;
pub(crate) mod typec_dp;

use kernel::prelude::*;

use crate::iface::ConnectorType;

/// Unique identifier for a registered physical output port in [`DisplayFabric`].
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug)]
pub(crate) struct PortId(pub(crate) u32);

/// Physical port kind.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum PortKind {
    /// Internal eDP / mini-LED / PROLED XDR OLED panel.
    EdpPanel,
    /// Fixed HDMI port (`dptxphy` / `lpdptx-phy` + HPD/power/dp2hdmi GPIOs).
    FixedHdmi,
    /// USB-C DP Alt-Mode port (`atcphy` + `typec_mux` + HPD/IRQ).
    TypecDp,
}

/// Live connection state reported by a physical output port.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct PortLinkState {
    /// Hotplug detect asserted.
    pub(crate) hpd: bool,
    /// Active Type-C DP max lane count (`0` for non-Type-C ports).
    pub(crate) dp_max_lanes: u32,
}

/// Core trait implemented by every Layer-2 physical output port.
pub(crate) trait OutputPort: Send + Sync {
    /// Stable ID assigned at registration.
    fn id(&self) -> PortId;
    /// Human-readable port label (e.g. `"HDMI-A"`, `"USB-C-0"`, `"eDP-OLED"`).
    fn name(&self) -> &str;
    /// Physical port kind.
    fn kind(&self) -> PortKind;
    /// DRM connector type exposed to userspace.
    fn connector_type(&self) -> ConnectorType;
    /// Current live HPD / link state.
    fn link_state(&self) -> PortLinkState;
    /// Powers up the port's PHY / HDMI power rails before link training.
    fn wake_phy(&self) -> Result<()>;
    /// Powers down the port's PHY / HDMI power rails after disconnect.
    fn sleep_phy(&self) -> Result<()>;
    /// Programs the port's crossbar mux to `ufp_index` (no-op if port has no mux).
    fn select_xbar_mux(&self, ufp_index: u32) -> Result<()> {
        let _ = ufp_index;
        Ok(())
    }
    /// Returns any pending non-blocking backlight target in milli-nits (for panel ports).
    fn take_pending_milli_nits(&self) -> Option<u32> {
        None
    }
    /// Stages the current backlight target again, so that the next swap
    /// carries it (after the output was powered up, or when a swap carrying
    /// it failed).
    fn restage_nits(&self) {}
    /// Whether the sink is permanently attached (built-in panel). Such a
    /// port is always connected, and its engine has nothing to listen for
    /// while the output is blanked, so blanking parks it.
    fn has_fixed_sink(&self) -> bool {
        false
    }
    /// Maximum brightness in milli-nits if this port has an internal panel.
    fn panel_max_milli_nits(&self) -> u32 {
        0
    }
    /// Physical panel dimensions `(width_mm, height_mm)` if known from DT.
    fn panel_size_mm(&self) -> Option<(u32, u32)> {
        None
    }
    /// Built-in panel camera notch height in pixels (`0` for non-notched displays).
    fn panel_notch_height(&self) -> u32 {
        0
    }
    /// Revokes all devm-owned hardware handles on driver unbind so any late
    /// `Arc<dyn OutputPort>` clone observes "gone" instead of dangling pointers.
    fn revoke(&self) {}
    /// Handles a Type-C mux HPD/lane notification routed by `PortId`.
    fn on_typec_mux_event(&self, _hpd: bool, _irq: bool, _dp_max_lanes: u32) {}
    /// Handles a backlight sysfs brightness write routed by `PortId`.
    fn on_backlight_set(&self, _level: u32) -> core::ffi::c_int {
        -22
    }
    /// Handles a backlight sysfs brightness read routed by `PortId`.
    fn on_backlight_get(&self) -> u32 {
        0
    }
    /// Returns `true` if a staged brightness update has not yet been consumed by a swap.
    fn has_pending_brightness(&self) -> bool {
        false
    }
}
