// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer-2 physical fixed HDMI output port (`dptxphy` / `lpdptx-phy` + HDMI
//! HPD / power / dp2hdmi GPIOs + optional `dpxbar` mux).

use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicBool, Ordering};

use kernel::prelude::*;
use kernel::sync::Arc;

use crate::common::dptx::LinkRate;
use crate::coordinator;
use crate::iface::ConnectorType;
use crate::port::{OutputPort, PortId, PortKind, PortLinkState};
use crate::shim;
use crate::transport::dptx::DptxPhyOps;

/// Threaded GPIO HPD IRQ callback bridged from `subsys_shim.c`.
unsafe extern "C" fn hdmi_hpd_irq_callback(ctx: *mut c_void, connected: bool) {
    let port_id = PortId(ctx as usize as u32);
    pr_info!(
        "appledrm: HDMI port {} HPD IRQ (connected={})\n",
        port_id.0,
        connected
    );
    coordinator::notify_port_event(port_id, connected, false, 0);
}

/// Physical HDMI output port completely decoupled from any `DcpEngine`.
pub struct FixedHdmiPort {
    id: PortId,
    dptx_target: (u8, u8),
    standalone_dptx_phy: bool,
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
        // Power DP2HDMI rails on during probe (`init_high = true`) because the
        // converter must be powered for HPD detection and link bring-up.
        let (phy, standalone_dptx_phy, xbar_mux, hpd_gpio, pwren_gpio, dp2hdmi_gpio) = unsafe {
            let dptx_phy = shim::appledrm_subsys_phy_get(dev_raw, c"dptx".as_char_ptr());
            let (p, standalone) = if !dptx_phy.is_null() {
                (dptx_phy, true)
            } else {
                (
                    shim::appledrm_subsys_phy_get(dev_raw, c"dp-phy".as_char_ptr()),
                    false,
                )
            };
            let mut m = shim::appledrm_subsys_mux_get(dev_raw, c"dp-xbar".as_char_ptr());
            if m.is_null() {
                m = shim::appledrm_subsys_mux_get(dev_raw, c"dpxbar".as_char_ptr());
            }
            (
                p,
                standalone,
                m,
                shim::appledrm_subsys_gpio_get(dev_raw, c"hpd".as_char_ptr(), false, false),
                shim::appledrm_subsys_gpio_get(dev_raw, c"pwren".as_char_ptr(), true, true),
                shim::appledrm_subsys_gpio_get(
                    dev_raw,
                    c"dp2hdmi-pwren".as_char_ptr(),
                    true,
                    true,
                ),
            )
        };

        let hpd_before = if !hpd_gpio.is_null() {
            // SAFETY: valid devm-managed GPIO descriptor.
            unsafe { shim::appledrm_subsys_gpio_get_val(hpd_gpio) }
        } else {
            -1
        };

        if !pwren_gpio.is_null() || !dp2hdmi_gpio.is_null() {
            // SAFETY: DP2HDMI converter MCU needs ~1s after rail enable to boot and assert DP HPD.
            unsafe { shim::appledrm_subsys_msleep(1000) };
        }

        let hpd_after = if !hpd_gpio.is_null() {
            // SAFETY: valid devm-managed GPIO descriptor.
            unsafe { shim::appledrm_subsys_gpio_get_val(hpd_gpio) }
        } else {
            -1
        };

        if !hpd_gpio.is_null() {
            let ctx = id.0 as usize as *mut c_void;
            // SAFETY: `dev_raw` and `hpd_gpio` are devm-managed for the device lifetime.
            let ret = unsafe {
                shim::appledrm_subsys_gpio_request_irq(
                    dev_raw,
                    hpd_gpio,
                    hdmi_hpd_irq_callback,
                    ctx,
                )
            };
            if ret < 0 {
                pr_warn!(
                    "appledrm: HDMI port {} failed to request HPD IRQ: {}\n",
                    id.0,
                    ret
                );
            }
        }

        pr_info!(
            "appledrm: HDMI port {} resources: phy={} hpd={}({}->{}) pwren={} dp2hdmi={} target={:?}\n",
            id.0,
            !phy.is_null(),
            !hpd_gpio.is_null(),
            hpd_before,
            hpd_after,
            !pwren_gpio.is_null(),
            !dp2hdmi_gpio.is_null(),
            dptx_target
        );

        Ok(Arc::new(
            Self {
                id,
                dptx_target,
                standalone_dptx_phy,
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

    fn is_typec_managed(&self) -> bool {
        false
    }

    fn activate(&self, engine_idx: u32) -> Result<()> {
        if self.phy.is_null() {
            return Ok(());
        }
        // Standalone `dptxphy` uses `submode = engine_idx` to select DCP input.
        let submode = if self.standalone_dptx_phy {
            engine_idx as c_int
        } else {
            0
        };
        // SAFETY: valid devm-managed `struct phy *`.
        let ret = unsafe { shim::appledrm_subsys_phy_set_mode(self.phy, true, submode) };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(())
        }
    }

    fn deactivate(&self) -> Result<()> {
        if self.phy.is_null() {
            return Ok(());
        }
        // SAFETY: valid devm-managed `struct phy *`.
        let _ = unsafe { shim::appledrm_subsys_phy_set_mode(self.phy, false, 0) };
        Ok(())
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
        if self.phy.is_null() || !self.standalone_dptx_phy {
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
        let mbps = match rate {
            LinkRate::Rbr => 1620,
            LinkRate::Hbr => 2700,
            LinkRate::Hbr2 => 5400,
            LinkRate::Hbr3 => 8100,
        };
        self.set_link_rate_mbps(mbps)
    }

    fn set_link_rate_mbps(&self, mbps: u32) -> Result<()> {
        if self.phy.is_null() {
            return Ok(());
        }
        // SAFETY: valid devm-managed `struct phy *`.
        let ret = unsafe { shim::appledrm_subsys_phy_dp_configure(self.phy, mbps, 0, true, false) };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(())
        }
    }

    fn supports_hpd(&self) -> bool {
        // Fixed DP2HDMI reports `supported = 0` to firmware (`dptxep.c:525`).
        false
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
