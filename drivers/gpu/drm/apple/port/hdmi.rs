// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer-2 physical fixed HDMI output port (`dptxphy` / `lpdptx-phy` + HDMI
//! HPD / power / dp2hdmi GPIOs + optional `dpxbar` mux).

use core::ffi::{c_int, c_void};

use kernel::prelude::*;
use kernel::sync::{Arc, Mutex};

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

struct HdmiHw {
    phy: *mut c_void,
    xbar_mux: *mut c_void,
    hpd_gpio: *mut c_void,
    pwren_gpio: *mut c_void,
    dp2hdmi_gpio: *mut c_void,
    phy_powered: bool,
    selected_ufp: Option<u32>,
}

// SAFETY: handles are only accessed under `FixedHdmiPort::hw` and are revoked
// before the owning platform device unbinds.
unsafe impl Send for HdmiHw {}

/// Physical HDMI output port completely decoupled from any `DcpEngine`.
#[pin_data(PinnedDrop)]
pub(crate) struct FixedHdmiPort {
    id: PortId,
    dptx_target: (u8, u8),
    standalone_dptx_phy: bool,
    #[pin]
    hw: Mutex<Option<HdmiHw>>,
}

impl FixedHdmiPort {
    /// Constructs a fixed HDMI port from an `of_graph`-discovered descriptor.
    pub(crate) fn from_of_port(
        id: PortId,
        dev_raw: *mut c_void,
        of_port: &shim::OfPort,
    ) -> Result<Arc<Self>> {
        let dptx_target = (0u8, of_port.dptx_atc);
        let standalone_dptx_phy = of_port.standalone_dptx_phy;

        let mut phy: *mut c_void = core::ptr::null_mut();
        if !of_port.phy_owner_np.is_null() {
            // SAFETY: `dev_raw` and `of_port.phy_owner_np` are valid during probe.
            let ret = unsafe {
                shim::appledrm_subsys_of_phy_get(
                    dev_raw,
                    of_port.phy_owner_np,
                    c"dp".as_char_ptr(),
                    true,
                    &mut phy,
                )
            };
            if ret < 0 {
                return Err(Error::from_errno(ret));
            }
        }

        let mut xbar_mux: *mut c_void = core::ptr::null_mut();
        if !of_port.xbar_np.is_null() {
            // SAFETY: `dev_raw` and `of_port.xbar_np` are valid during probe.
            let ret = unsafe {
                shim::appledrm_subsys_of_mux_get(dev_raw, of_port.xbar_np, &mut xbar_mux)
            };
            if ret < 0 {
                return Err(Error::from_errno(ret));
            }
        }

        let mut hpd_gpio: *mut c_void = core::ptr::null_mut();
        let mut pwren_gpio: *mut c_void = core::ptr::null_mut();
        let mut dp2hdmi_gpio: *mut c_void = core::ptr::null_mut();
        let mut hdmi_pwr_reg = false;
        let mut dp2hdmi_pwr_reg = false;

        if !of_port.sink_np.is_null() {
            // SAFETY: `dev_raw` and `of_port.sink_np` are valid during probe.
            for (name, output, init_high, slot) in [
                (c"hpd", false, false, &mut hpd_gpio),
                (c"pwren", true, true, &mut pwren_gpio),
                (c"dp2hdmi-pwren", true, true, &mut dp2hdmi_gpio),
            ] {
                let ret = unsafe {
                    shim::appledrm_subsys_of_gpio_get_optional(
                        dev_raw,
                        of_port.sink_np,
                        name.as_char_ptr(),
                        output,
                        init_high,
                        slot,
                    )
                };
                if ret < 0 {
                    return Err(Error::from_errno(ret));
                }
            }

            // Enable standard `regulator-fixed` HDMI / DP-to-HDMI power supplies if present.
            for (supply, flag) in [
                (c"hdmi-pwr", &mut hdmi_pwr_reg),
                (c"dp2hdmi-pwr", &mut dp2hdmi_pwr_reg),
            ] {
                // SAFETY: `dev_raw` and `of_port.sink_np` are valid during probe.
                let ret = unsafe {
                    shim::appledrm_subsys_of_regulator_enable_optional(
                        dev_raw,
                        of_port.sink_np,
                        supply.as_char_ptr(),
                        flag,
                    )
                };
                if ret < 0 {
                    return Err(Error::from_errno(ret));
                }
            }
        }

        let hpd_initial = if !hpd_gpio.is_null() {
            // SAFETY: valid devm-managed GPIO descriptor.
            unsafe { shim::appledrm_subsys_gpio_get_val(hpd_gpio) }
        } else {
            -1
        };

        let initial_delay_ms =
            if !pwren_gpio.is_null() || !dp2hdmi_gpio.is_null() || hdmi_pwr_reg || dp2hdmi_pwr_reg {
                1000
            } else {
                0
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
                    initial_delay_ms,
                )
            };
            if ret < 0 {
                pr_err!(
                    "appledrm: HDMI port {} failed to request HPD IRQ: {}\n",
                    id.0,
                    ret
                );
                return Err(Error::from_errno(ret));
            }
        }

        pr_info!(
            "appledrm: HDMI port {} resources: phy={} xbar={} hpd={}({}) pwr={} dp2hdmi={} target={:?}\n",
            id.0,
            !phy.is_null(),
            !xbar_mux.is_null(),
            !hpd_gpio.is_null(),
            hpd_initial,
            !pwren_gpio.is_null() || hdmi_pwr_reg,
            !dp2hdmi_gpio.is_null() || dp2hdmi_pwr_reg,
            dptx_target
        );

        let hw = HdmiHw {
            phy,
            xbar_mux,
            hpd_gpio,
            pwren_gpio,
            dp2hdmi_gpio,
            phy_powered: false,
            selected_ufp: None,
        };
        Arc::pin_init(
            try_pin_init!(Self {
                id,
                dptx_target,
                standalone_dptx_phy,
                hw <- kernel::new_mutex!(Some(hw), "dcp_hdmi_hw"),
            }),
            GFP_KERNEL,
        )
    }

    fn teardown_hw(hw: &mut HdmiHw) {
        if !hw.phy.is_null() && hw.phy_powered {
            hw.phy_powered = false;
            // SAFETY: balances previous `phy_power(true)`.
            let _ = unsafe { shim::appledrm_subsys_phy_power(hw.phy, false) };
        }
        if !hw.xbar_mux.is_null() && hw.selected_ufp.take().is_some() {
            // SAFETY: balances previous `mux_select`.
            unsafe { shim::appledrm_subsys_mux_deselect(hw.xbar_mux) };
        }
    }
}

#[pinned_drop]
impl PinnedDrop for FixedHdmiPort {
    fn drop(self: Pin<&mut Self>) {
        self.revoke();
    }
}

impl DptxPhyOps for FixedHdmiPort {
    fn dptx_target(&self) -> (u8, u8) {
        self.dptx_target
    }

    fn is_typec_managed(&self) -> bool {
        false
    }

    fn activate(&self, ufp_or_engine: u32) -> Result<()> {
        let guard = self.hw.lock();
        let Some(hw) = guard.as_ref() else {
            return Err(ENODEV);
        };
        if hw.phy.is_null() {
            return Ok(());
        }
        let submode = if self.standalone_dptx_phy {
            ufp_or_engine as c_int
        } else {
            0
        };
        // SAFETY: `hw.phy` is valid while `Some` under `self.hw`.
        let ret = unsafe { shim::appledrm_subsys_phy_set_mode(hw.phy, true, submode) };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(())
        }
    }

    fn deactivate(&self) -> Result<()> {
        let guard = self.hw.lock();
        let Some(hw) = guard.as_ref() else {
            return Ok(());
        };
        if hw.phy.is_null() {
            return Ok(());
        }
        // SAFETY: `hw.phy` is valid while `Some` under `self.hw`.
        let _ = unsafe { shim::appledrm_subsys_phy_set_mode(hw.phy, false, 0) };
        Ok(())
    }

    fn max_link_rate(&self) -> Result<LinkRate> {
        let mut rate = 8100u32;
        let mut lanes = 4u32;
        let guard = self.hw.lock();
        if let Some(hw) = guard.as_ref() {
            if !hw.phy.is_null() {
                // SAFETY: `hw.phy` is valid while `Some` under `self.hw`.
                let _ =
                    unsafe { shim::appledrm_subsys_phy_dp_caps(hw.phy, &mut rate, &mut lanes) };
            }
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
        let guard = self.hw.lock();
        if let Some(hw) = guard.as_ref() {
            if !hw.phy.is_null() {
                // SAFETY: `hw.phy` is valid while `Some` under `self.hw`.
                let _ =
                    unsafe { shim::appledrm_subsys_phy_dp_caps(hw.phy, &mut rate, &mut lanes) };
            }
        }
        Ok(lanes.clamp(1, 4))
    }

    fn set_active_lane_count(&self, lanes: u32) -> Result<()> {
        let guard = self.hw.lock();
        let Some(hw) = guard.as_ref() else {
            return Err(ENODEV);
        };
        if hw.phy.is_null() || !self.standalone_dptx_phy {
            return Ok(());
        }
        // SAFETY: `hw.phy` is valid while `Some` under `self.hw`.
        let ret = unsafe { shim::appledrm_subsys_phy_dp_configure(hw.phy, 0, lanes, false, true) };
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
        let guard = self.hw.lock();
        let Some(hw) = guard.as_ref() else {
            return Err(ENODEV);
        };
        if hw.phy.is_null() {
            return Ok(());
        }
        // SAFETY: `hw.phy` is valid while `Some` under `self.hw`.
        let ret = unsafe { shim::appledrm_subsys_phy_dp_configure(hw.phy, mbps, 0, true, false) };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(())
        }
    }

    fn supports_hpd(&self) -> bool {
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
        let guard = self.hw.lock();
        let hpd = match guard.as_ref() {
            Some(hw) if !hw.hpd_gpio.is_null() => {
                // SAFETY: `hw.hpd_gpio` is valid while `Some` under `self.hw`.
                unsafe { shim::appledrm_subsys_gpio_get_val(hw.hpd_gpio) > 0 }
            }
            Some(_) => true,
            None => false,
        };
        PortLinkState {
            hpd,
            dp_max_lanes: 0,
        }
    }

    fn wake_phy(&self) -> Result<()> {
        let mut guard = self.hw.lock();
        let Some(hw) = (*guard).as_mut() else {
            return Err(ENODEV);
        };
        if !hw.pwren_gpio.is_null() {
            // SAFETY: `hw.pwren_gpio` is valid while `Some` under `self.hw`.
            unsafe { shim::appledrm_subsys_gpio_set_val(hw.pwren_gpio, true) };
        }
        if !hw.dp2hdmi_gpio.is_null() {
            // SAFETY: `hw.dp2hdmi_gpio` is valid while `Some` under `self.hw`.
            unsafe { shim::appledrm_subsys_gpio_set_val(hw.dp2hdmi_gpio, true) };
        }
        if !hw.phy.is_null() && !hw.phy_powered {
            // SAFETY: `hw.phy` is valid while `Some` under `self.hw`.
            let ret = unsafe { shim::appledrm_subsys_phy_power(hw.phy, true) };
            if ret < 0 {
                return Err(Error::from_errno(ret));
            }
            hw.phy_powered = true;
        }
        Ok(())
    }

    fn sleep_phy(&self) -> Result<()> {
        let mut guard = self.hw.lock();
        let Some(hw) = (*guard).as_mut() else {
            return Ok(());
        };
        if !hw.phy.is_null() && hw.phy_powered {
            hw.phy_powered = false;
            // SAFETY: `hw.phy` is valid while `Some` under `self.hw`.
            let _ = unsafe { shim::appledrm_subsys_phy_power(hw.phy, false) };
        }
        if !hw.xbar_mux.is_null() && hw.selected_ufp.take().is_some() {
            // SAFETY: balances previous `mux_select`.
            unsafe { shim::appledrm_subsys_mux_deselect(hw.xbar_mux) };
        }
        Ok(())
    }

    fn select_xbar_mux(&self, ufp_index: u32) -> Result<()> {
        let mut guard = self.hw.lock();
        let Some(hw) = (*guard).as_mut() else {
            return Err(ENODEV);
        };
        if hw.xbar_mux.is_null() {
            return Ok(());
        }
        if hw.selected_ufp == Some(ufp_index) {
            return Ok(());
        }
        if hw.selected_ufp.take().is_some() {
            // SAFETY: deselect previous state before selecting a new UFP index.
            unsafe { shim::appledrm_subsys_mux_deselect(hw.xbar_mux) };
        }
        // SAFETY: `hw.xbar_mux` is valid while `Some` under `self.hw`.
        let ret = unsafe { shim::appledrm_subsys_mux_select(hw.xbar_mux, ufp_index) };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            hw.selected_ufp = Some(ufp_index);
            Ok(())
        }
    }

    fn revoke(&self) {
        let mut taken = self.hw.lock().take();
        if let Some(hw) = taken.as_mut() {
            Self::teardown_hw(hw);
        }
    }
}
