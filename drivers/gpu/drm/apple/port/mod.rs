// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer 2: Physical display output ports (`EdpPanel`, `FixedHdmi`, `TypecDp`,
//! `Usb4DpIn`), completely decoupled from `DcpEngine` instances.
//!
//! Each physical port owns its own PHY, GPIOs, Type-C mux, or internal panel
//! controller (including the [`PanelController`] hook designed for M5 Pro
//! `K114s` PROLED XDR OLED brightness / AOP `dcp-control` compensation).

pub mod edp;
pub mod hdmi;
pub mod typec_dp;

use kernel::prelude::*;
use kernel::sync::Arc;

use crate::iface::ConnectorType;
use crate::transport::dptx::DptxPhyOps;

/// Unique identifier for a registered physical output port in [`DisplayFabric`].
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug)]
pub struct PortId(pub u32);

/// Physical port kind.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum PortKind {
    /// Internal eDP / mini-LED / PROLED XDR OLED panel.
    EdpPanel,
    /// Fixed HDMI port (`dptxphy` / `lpdptx-phy` + HPD/power/dp2hdmi GPIOs).
    FixedHdmi,
    /// USB-C DP Alt-Mode port (`atcphy` + `typec_mux` + HPD/IRQ).
    TypecDp,
    /// USB4 / Thunderbolt DP-IN tunnel adapter (`dpin0`/`dpin1`).
    Usb4DpIn,
}

/// Optional internal panel controller hook (smooth backlight, mini-LED, and
/// M5 Pro `K114s` PROLED XDR OLED compensation / AOP `dcp-control` bridge).
pub trait PanelController: Send + Sync {
    /// Returns panel physical dimensions `(width_mm, height_mm)` if known.
    fn size_mm(&self) -> Option<(u32, u32)>;
    /// Returns notch height in pixels (`0` for non-notched panels).
    fn notch_height(&self) -> u32 {
        0
    }
    /// Maximum supported brightness in nits.
    fn max_nits(&self) -> u32;
    /// Stages a new requested brightness in nits (non-blocking — never sleeps
    /// synchronously inside sysfs `update_status`).
    fn set_target_nits(&self, nits: u32) -> Result<()>;
    /// Reads current brightness (requested or firmware telemetry).
    fn current_nits(&self) -> u32;
    /// Hook invoked on panel wake before unblanking (e.g. OLED compensation /
    /// AOP `dcp-control` handshake on `K114s`).
    fn on_panel_prepare(&self) -> Result<()> {
        Ok(())
    }
    /// Hook invoked on panel blank / sleep (e.g. OLED safe blanking).
    fn on_panel_unprepare(&self) -> Result<()> {
        Ok(())
    }
}

/// Live connection state reported by a physical output port.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct PortLinkState {
    /// Hotplug detect asserted.
    pub hpd: bool,
    /// Pending short HPD IRQ pulse.
    pub irq: bool,
    /// Active Type-C DP pin assignment (`0` for non-Type-C ports).
    pub dp_mode: u32,
}

/// Core trait implemented by every Layer-2 physical output port.
pub trait OutputPort: Send + Sync {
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
    /// Crossbar mux index required when routing engine `engine_ufp` to this port.
    fn xbar_mux_index(&self, engine_ufp: u32) -> Option<u32>;
    /// Powers up the port's PHY / HDMI power rails before link training.
    fn wake_phy(&self) -> Result<()>;
    /// Powers down the port's PHY / HDMI power rails after disconnect.
    fn sleep_phy(&self) -> Result<()>;
    /// Programs the port's crossbar mux to `ufp_index` (no-op if port has no mux).
    fn select_xbar_mux(&self, ufp_index: u32) -> Result<()> {
        let _ = ufp_index;
        Ok(())
    }
    /// Returns any pending non-blocking backlight target in nits (for panel ports).
    fn take_pending_nits(&self) -> Option<u32> {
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
    /// Maximum brightness in nits if this port has an internal panel.
    fn panel_max_nits(&self) -> u32 {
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
    /// Returns DPTX PHY callbacks if this port uses `dcpdptx-port-epic`.
    fn dptx_phy(&self) -> Option<Arc<dyn DptxPhyOps>> {
        None
    }
    /// Returns internal panel controller if this port drives a built-in panel.
    fn panel(&self) -> Option<Arc<dyn PanelController>> {
        None
    }
}
