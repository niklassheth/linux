// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer-2 physical fixed HDMI output port (`dptxphy` / `lpdptx-phy` + HDMI
//! HPD / power / dp2hdmi GPIOs + optional `dpxbar` mux).

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, Ordering};

use kernel::prelude::*;
use kernel::sync::Arc;

use crate::common::dptx::LinkRate;
use crate::iface::ConnectorType;
use crate::port::{OutputPort, PortId, PortKind, PortLinkState};
use crate::shim;
use crate::transport::dptx::DptxPhyOps;

/// Physical HDMI output port completely decoupled from any `DcpEngine`.
pub struct FixedHdmiPort {
    id: PortId,
    dptx_target: (u8, u8),
    phy: *mut c_void,
    xbar_mux: *mut c_void,
    hpd_gpio: *mut c_void,
    pwren_gpio: *mut c_void,
    dp2hdmi_gpio: *mut c_void,
    phy_powered: AtomicBool,
}

// SAFETY: opaque kernel handles (`phy`, `mux_control`, `gpio_desc`) are
// devm-managed and thread-safe across subsystem consumer APIs.
unsafe impl Send for FixedHdmiPort {}
unsafe impl Sync for FixedHdmiPort {}

impl FixedHdmiPort {
    /// Constructs a fixed HDMI port from a probed platform `struct device *`.
    pub fn from_device(id: PortId, dev_raw: *mut c_void, dptx_target: (u8, u8)) -> Result<Arc<Self>> {
        // SAFETY: `dev_raw` is a valid platform `struct device *` during probe.
        let (phy, xbar_mux, hpd_gpio, pwren_gpio, dp2hdmi_gpio) = unsafe {
            (
                shim::appledrm_subsys_phy_get(dev_raw, c"dptx".as_char_ptr()),
                shim::appledrm_subsys_mux_get(dev_raw, c"dpxbar".as_char_ptr()),
                shim::appledrm_subsys_gpio_get(dev_raw, c"hpd".as_char_ptr(), false, false),
                shim::appledrm_subsys_gpio_get(dev_raw, c"pwren".as_char_ptr(), true, false),
                shim::appledrm_subsys_gpio_get(
                    dev_raw,
                    c"dp2hdmi-pwren".as_char_ptr(),
                    true,
                    false,
                ),
            )
        };

        Ok(Arc::new(
            Self {
                id,
                dptx_target,
                phy,
                xbar_mux,
                hpd_gpio,
                pwren_gpio,
                dp2hdmi_gpio,
                phy_powered: AtomicBool::new(false),
            },
            GFP_KERNEL,
        )?)
    }
}

impl DptxPhyOps for FixedHdmiPort {
    fn dptx_target(&self) -> (u8, u8) {
        self.dptx_target
    }

    fn max_link_rate(&self) -> Result<LinkRate> {
        let mut rate = 8100u32;
        let mut lanes = 4u32;
        if !self.phy.is_null() {
            // SAFETY: valid devm-managed `struct phy *`.
            let _ = unsafe { shim::appledrm_subsys_phy_dp_caps(self.phy, &mut rate, &mut lanes) };
        }
        Ok(match rate {
            0..=1620 => LinkRate::Rbr,
            1621..=2700 => LinkRate::Hbr,
            2701..=5400 => LinkRate::Hbr2,
            _ => LinkRate::Hbr3,
        })
    }

    fn max_lane_count(&self) -> Result<u32> {
        let mut rate = 8100u32;
        let mut lanes = 4u32;
        if !self.phy.is_null() {
            // SAFETY: valid devm-managed `struct phy *`.
            let _ = unsafe { shim::appledrm_subsys_phy_dp_caps(self.phy, &mut rate, &mut lanes) };
        }
        Ok(lanes.clamp(1, 4))
    }

    fn set_active_lane_count(&self, lanes: u32) -> Result<()> {
        if self.phy.is_null() {
            return Ok(());
        }
        // SAFETY: valid devm-managed `struct phy *`.
        let ret = unsafe { shim::appledrm_subsys_phy_dp_configure(self.phy, 0, lanes, false, true) };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(())
        }
    }

    fn set_link_rate(&self, rate: LinkRate) -> Result<()> {
        if self.phy.is_null() {
            return Ok(());
        }
        let mbps = match rate {
            LinkRate::Rbr => 1620,
            LinkRate::Hbr => 2700,
            LinkRate::Hbr2 => 5400,
            LinkRate::Hbr3 => 8100,
        };
        // SAFETY: valid devm-managed `struct phy *`.
        let ret = unsafe { shim::appledrm_subsys_phy_dp_configure(self.phy, mbps, 0, true, false) };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(())
        }
    }

    fn supports_hpd(&self) -> bool {
        !self.hpd_gpio.is_null()
    }
}

impl OutputPort for FixedHdmiPort {
    fn id(&self) -> PortId {
        self.id
    }

    fn name(&self) -> &str {
        "HDMI-A"
    }

    fn kind(&self) -> PortKind {
        PortKind::FixedHdmi
    }

    fn connector_type(&self) -> ConnectorType {
        ConnectorType::HdmiA
    }

    fn link_state(&self) -> PortLinkState {
        let hpd = if self.hpd_gpio.is_null() {
            true
        } else {
            // SAFETY: valid devm-managed `struct gpio_desc *`.
            unsafe { shim::appledrm_subsys_gpio_get_val(self.hpd_gpio) > 0 }
        };
        PortLinkState {
            hpd,
            irq: false,
            dp_mode: 0,
        }
    }

    fn xbar_mux_index(&self, engine_ufp: u32) -> Option<u32> {
        if self.xbar_mux.is_null() {
            None
        } else {
            Some(engine_ufp)
        }
    }

    fn wake_phy(&self) -> Result<()> {
        if !self.pwren_gpio.is_null() {
            // SAFETY: valid devm-managed GPIO descriptor.
            unsafe { shim::appledrm_subsys_gpio_set_val(self.pwren_gpio, true) };
        }
        if !self.dp2hdmi_gpio.is_null() {
            // SAFETY: valid devm-managed GPIO descriptor.
            unsafe { shim::appledrm_subsys_gpio_set_val(self.dp2hdmi_gpio, true) };
        }
        if !self.phy.is_null() && !self.phy_powered.swap(true, Ordering::AcqRel) {
            // SAFETY: valid devm-managed `struct phy *`.
            let ret = unsafe { shim::appledrm_subsys_phy_power(self.phy, true) };
            if ret < 0 {
                self.phy_powered.store(false, Ordering::Release);
                return Err(Error::from_errno(ret));
            }
        }
        Ok(())
    }

    fn sleep_phy(&self) -> Result<()> {
        if !self.phy.is_null() && self.phy_powered.swap(false, Ordering::AcqRel) {
            // SAFETY: valid devm-managed `struct phy *`.
            let _ = unsafe { shim::appledrm_subsys_phy_power(self.phy, false) };
        }
        if !self.xbar_mux.is_null() {
            // SAFETY: valid devm-managed `struct mux_control *`.
            unsafe { shim::appledrm_subsys_mux_deselect(self.xbar_mux) };
        }
        Ok(())
    }

    fn select_xbar_mux(&self, ufp_index: u32) -> Result<()> {
        if self.xbar_mux.is_null() {
            return Ok(());
        }
        // SAFETY: valid devm-managed `struct mux_control *`.
        let ret = unsafe { shim::appledrm_subsys_mux_select(self.xbar_mux, ufp_index) };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(())
        }
    }
}
