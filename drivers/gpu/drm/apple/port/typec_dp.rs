// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer-2 physical USB-C DisplayPort Alt-Mode port (`atcphy` + `typec_mux` +
//! `dpxbar` mux). Completely decoupled from any `DcpEngine`.

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use kernel::prelude::*;
use kernel::sync::{Arc, Mutex};

use crate::common::dptx::LinkRate;
use crate::coordinator;
use crate::iface::ConnectorType;
use crate::port::{OutputPort, PortId, PortKind, PortLinkState};
use crate::shim;
use crate::transport::dptx::DptxPhyOps;

/// Devm-owned hardware handles revoked atomically on driver unbind.
struct TypecHw {
    phy: *mut c_void,
    xbar_mux: *mut c_void,
    typec_mux: *mut c_void,
    phy_powered: bool,
    selected_ufp: Option<u32>,
}

// SAFETY: handles are only accessed while holding `TypecDpPort::hw` and are
// revoked before the owning platform device unbinds.
unsafe impl Send for TypecHw {}

/// Physical USB-C DP Alt-Mode port backed by `atcphy` + `typec_mux`.
#[pin_data(PinnedDrop)]
pub(crate) struct TypecDpPort {
    id: PortId,
    dptx_target: (u8, u8),
    #[pin]
    hw: Mutex<Option<TypecHw>>,
    hpd: AtomicBool,
    dp_max_lanes: AtomicU32,
}

unsafe extern "C" fn typec_mux_callback(ctx: *mut c_void, hpd: bool, irq: bool, dp_max_lanes: u32) {
    let port_id = PortId(ctx as usize as u32);
    if let Some(port) = coordinator::get_port(port_id) {
        port.on_typec_mux_event(hpd, irq, dp_max_lanes);
    }
}

impl TypecDpPort {
    /// Constructs a USB-C DP port from a probed platform `struct device *`.
    pub(crate) fn from_device(
        id: PortId,
        dev_raw: *mut c_void,
        dptx_target: (u8, u8),
    ) -> Result<Arc<Self>> {
        let mut phy = core::ptr::null_mut();
        // SAFETY: `dev_raw` is a valid platform `struct device *` during probe.
        let mut ret = unsafe {
            shim::appledrm_subsys_phy_get_required(dev_raw, c"dp-phy".as_char_ptr(), &mut phy)
        };
        if ret == -19 || ret == -2 {
            // SAFETY: fallback to generic name if DT uses `phy-names = "dp"`.
            ret = unsafe {
                shim::appledrm_subsys_phy_get_required(dev_raw, c"dp".as_char_ptr(), &mut phy)
            };
        }
        if ret < 0 {
            return Err(Error::from_errno(ret));
        }

        let mut xbar_mux = core::ptr::null_mut();
        // SAFETY: `dev_raw` is a valid platform `struct device *` during probe.
        let mut mret = unsafe {
            shim::appledrm_subsys_mux_get_required(dev_raw, c"dp-xbar".as_char_ptr(), &mut xbar_mux)
        };
        if mret == -19 || mret == -2 {
            // SAFETY: fallback to generic name if DT uses `mux-control-names = "dpxbar"`.
            mret = unsafe {
                shim::appledrm_subsys_mux_get_required(
                    dev_raw,
                    c"dpxbar".as_char_ptr(),
                    &mut xbar_mux,
                )
            };
        }
        if mret < 0 {
            return Err(Error::from_errno(mret));
        }

        let id_ctx = id.0 as usize as *mut c_void;
        // SAFETY: callback routes via `PortId` lookup; unregistered in `revoke()`/`Drop`.
        let tc = unsafe {
            shim::appledrm_subsys_typec_mux_register(dev_raw, typec_mux_callback, id_ctx)
        };
        if tc.is_null() {
            return Err(ENODEV);
        }

        let hw = TypecHw {
            phy,
            xbar_mux,
            typec_mux: tc,
            phy_powered: false,
            selected_ufp: None,
        };
        let port = Arc::pin_init(
            try_pin_init!(Self {
                id,
                dptx_target,
                hw <- kernel::new_mutex!(Some(hw), "dcp_typec_hw"),
                hpd: AtomicBool::new(false),
                dp_max_lanes: AtomicU32::new(4),
            }),
            GFP_KERNEL,
        )?;
        pr_info!(
            "appledrm: USB-C DP port {} registered typec_mux (atc={}, phy=true, xbar=true)\n",
            id.0,
            dptx_target.1
        );
        Ok(port)
    }

    fn teardown_hw(hw: &mut TypecHw) {
        if !hw.typec_mux.is_null() {
            let tc = core::mem::replace(&mut hw.typec_mux, core::ptr::null_mut());
            // SAFETY: unregisters callback and flushes pending mux work.
            unsafe { shim::appledrm_subsys_typec_mux_unregister(tc) };
        }
        if !hw.xbar_mux.is_null() && hw.selected_ufp.take().is_some() {
            // SAFETY: balances previous `mux_select`.
            unsafe { shim::appledrm_subsys_mux_deselect(hw.xbar_mux) };
        }
        if !hw.phy.is_null() && hw.phy_powered {
            hw.phy_powered = false;
            // SAFETY: balances previous `phy_power(true)`.
            let _ = unsafe { shim::appledrm_subsys_phy_power(hw.phy, false) };
        }
    }
}

#[pinned_drop]
impl PinnedDrop for TypecDpPort {
    fn drop(self: Pin<&mut Self>) {
        self.revoke();
    }
}

impl DptxPhyOps for TypecDpPort {
    fn dptx_target(&self) -> (u8, u8) {
        self.dptx_target
    }

    fn is_typec_managed(&self) -> bool {
        true
    }

    fn max_link_rate(&self) -> Result<LinkRate> {
        let guard = self.hw.lock();
        if let Some(hw) = guard.as_ref() {
            if !hw.phy.is_null() {
                let mut max_rate = 8100u32;
                let mut max_lanes = 4u32;
                // SAFETY: `hw.phy` is valid while `Some` under `self.hw`.
                if unsafe {
                    shim::appledrm_subsys_phy_dp_caps(hw.phy, &mut max_rate, &mut max_lanes)
                } == 0
                {
                    return Ok(match max_rate {
                        0..=1620 => LinkRate::Rbr,
                        1621..=2700 => LinkRate::Hbr,
                        2701..=5400 => LinkRate::Hbr2,
                        _ => LinkRate::Hbr3,
                    });
                }
            }
        }
        Ok(LinkRate::Hbr3)
    }

    fn max_lane_count(&self) -> Result<u32> {
        let mut lanes = self.dp_max_lanes.load(Ordering::Acquire);
        if lanes < 2 {
            lanes = 4;
        }
        let guard = self.hw.lock();
        if let Some(hw) = guard.as_ref() {
            if !hw.phy.is_null() {
                let mut max_rate = 8100u32;
                let mut phy_lanes = 0u32;
                // SAFETY: `hw.phy` is valid while `Some` under `self.hw`.
                if unsafe {
                    shim::appledrm_subsys_phy_dp_caps(hw.phy, &mut max_rate, &mut phy_lanes)
                } == 0
                    && phy_lanes >= 2
                {
                    lanes = lanes.min(phy_lanes);
                }
            }
        }
        Ok(lanes)
    }

    fn set_active_lane_count(&self, lanes: u32) -> Result<()> {
        if lanes > 0 {
            let max_lanes = self.max_lane_count().unwrap_or(4);
            if lanes > max_lanes {
                pr_warn!(
                    "appledrm: USB-C DP port {} rejecting {} lanes (max={})\n",
                    self.id.0,
                    lanes,
                    max_lanes
                );
                return Err(EINVAL);
            }
        }
        Ok(())
    }

    fn set_link_rate(&self, rate: LinkRate) -> Result<()> {
        let guard = self.hw.lock();
        let Some(hw) = guard.as_ref() else {
            return Err(ENODEV);
        };
        if hw.phy.is_null() {
            return Ok(());
        }
        let mbps = match rate {
            LinkRate::Rbr => 1620,
            LinkRate::Hbr => 2700,
            LinkRate::Hbr2 => 5400,
            LinkRate::Hbr3 => 8100,
        };
        // SAFETY: `hw.phy` is valid while `Some` under `self.hw`.
        let ret = unsafe { shim::appledrm_subsys_phy_dp_configure(hw.phy, mbps, 0, true, false) };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(())
        }
    }

    fn supports_hpd(&self) -> bool {
        true
    }
}

impl OutputPort for TypecDpPort {
    fn id(&self) -> PortId {
        self.id
    }

    fn name(&self) -> &str {
        "USB-C-DP"
    }

    fn kind(&self) -> PortKind {
        PortKind::TypecDp
    }

    fn connector_type(&self) -> ConnectorType {
        ConnectorType::DisplayPort
    }

    fn link_state(&self) -> PortLinkState {
        PortLinkState {
            hpd: self.hpd.load(Ordering::Acquire),
            irq: false,
            dp_mode: self.dp_max_lanes.load(Ordering::Acquire),
        }
    }

    fn wake_phy(&self) -> Result<()> {
        let mut guard = self.hw.lock();
        let Some(hw) = (*guard).as_mut() else {
            return Err(ENODEV);
        };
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
        if !hw.xbar_mux.is_null() && hw.selected_ufp.take().is_some() {
            // SAFETY: `hw.xbar_mux` is valid while `Some` under `self.hw`.
            unsafe { shim::appledrm_subsys_mux_deselect(hw.xbar_mux) };
        }
        if !hw.phy.is_null() && hw.phy_powered {
            hw.phy_powered = false;
            // SAFETY: `hw.phy` is valid while `Some` under `self.hw`.
            let _ = unsafe { shim::appledrm_subsys_phy_power(hw.phy, false) };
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

    fn on_typec_mux_event(&self, hpd: bool, irq: bool, dp_max_lanes: u32) {
        pr_info!(
            "appledrm: USB-C DP port {} (atc={}) event: hpd={} irq={} max_lanes={}\n",
            self.id.0,
            self.dptx_target.1,
            hpd,
            irq,
            dp_max_lanes
        );
        self.hpd.store(hpd, Ordering::Release);
        self.dp_max_lanes.store(dp_max_lanes, Ordering::Release);
        coordinator::notify_port_event(self.id, hpd, irq, dp_max_lanes);
    }
}
