// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer-2 physical USB-C DisplayPort Alt-Mode port (`atcphy` + `typec_mux` +
//! `dpxbar` mux). Completely decoupled from any `DcpEngine`.

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};

use kernel::prelude::*;
use kernel::sync::Arc;

use crate::common::dptx::LinkRate;
use crate::coordinator;
use crate::iface::ConnectorType;
use crate::port::{OutputPort, PortId, PortKind, PortLinkState};
use crate::shim;
use crate::transport::dptx::DptxPhyOps;

/// Physical USB-C DP Alt-Mode port backed by `atcphy` + `typec_mux`.
pub struct TypecDpPort {
    id: PortId,
    dptx_target: (u8, u8),
    phy: *mut c_void,
    xbar_mux: *mut c_void,
    typec_mux: AtomicPtr<c_void>,
    hpd: AtomicBool,
    irq_pending: AtomicBool,
    dp_max_lanes: AtomicU32,
    phy_powered: AtomicBool,
    selected_ufp: AtomicU32,
}

// SAFETY: devm-managed `phy` / `xbar_mux` and registered `typec_mux` are safe
// to invoke from synchronized coordinator / callback threads.
unsafe impl Send for TypecDpPort {}
unsafe impl Sync for TypecDpPort {}

unsafe extern "C" fn typec_mux_callback(ctx: *mut c_void, hpd: bool, irq: bool, dp_max_lanes: u32) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: `ctx` is the stable `Arc` raw pointer registered while `TypecDpPort` is alive.
    let port = unsafe { &*(ctx as *const TypecDpPort) };
    pr_info!(
        "appledrm: USB-C DP port {} (atc={}) event: hpd={} irq={} max_lanes={}\n",
        port.id.0,
        port.dptx_target.1,
        hpd,
        irq,
        dp_max_lanes
    );
    port.hpd.store(hpd, Ordering::Release);
    if irq {
        port.irq_pending.store(true, Ordering::Release);
    }
    port.dp_max_lanes.store(dp_max_lanes, Ordering::Release);
    coordinator::notify_port_event(port.id, hpd, irq, dp_max_lanes);
}

impl TypecDpPort {
    /// Constructs a USB-C DP port from a probed platform `struct device *`.
    pub fn from_device(id: PortId, dev_raw: *mut c_void, dptx_target: (u8, u8)) -> Result<Arc<Self>> {
        let mut phy = core::ptr::null_mut();
        // SAFETY: `dev_raw` is a valid platform `struct device *` during probe.
        let mut ret = unsafe {
            shim::appledrm_subsys_phy_get_required(dev_raw, c"dp-phy".as_char_ptr(), &mut phy)
        };
        if ret == -19 || ret == -2 {
            // Fallback to generic name if DT uses `phy-names = "dp"`.
            ret = unsafe {
                shim::appledrm_subsys_phy_get_required(dev_raw, c"dp".as_char_ptr(), &mut phy)
            };
        }
        if ret < 0 {
            return Err(Error::from_errno(ret));
        }

        let mut xbar_mux = core::ptr::null_mut();
        let mut mret = unsafe {
            shim::appledrm_subsys_mux_get_required(dev_raw, c"dp-xbar".as_char_ptr(), &mut xbar_mux)
        };
        if mret == -19 || mret == -2 {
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

        let port = Arc::new(
            Self {
                id,
                dptx_target,
                phy,
                xbar_mux,
                typec_mux: AtomicPtr::new(core::ptr::null_mut()),
                hpd: AtomicBool::new(false),
                irq_pending: AtomicBool::new(false),
                dp_max_lanes: AtomicU32::new(4),
                phy_powered: AtomicBool::new(false),
                selected_ufp: AtomicU32::new(u32::MAX),
            },
            GFP_KERNEL,
        )?;

        let raw_ctx = Arc::as_ptr(&port) as *mut c_void;
        // SAFETY: `raw_ctx` stays valid until `Drop` unregisters `typec_mux`.
        let tc = unsafe {
            shim::appledrm_subsys_typec_mux_register(dev_raw, typec_mux_callback, raw_ctx)
        };
        if tc.is_null() {
            return Err(ENODEV);
        }
        port.typec_mux.store(tc, Ordering::Release);
        pr_info!(
            "appledrm: USB-C DP port {} registered typec_mux (atc={}, phy=true, xbar=true)\n",
            id.0,
            dptx_target.1
        );
        Ok(port)
    }
}

impl Drop for TypecDpPort {
    fn drop(&mut self) {
        let tc = self.typec_mux.swap(core::ptr::null_mut(), Ordering::AcqRel);
        if !tc.is_null() {
            // SAFETY: unregisters our callback and flushes pending work before freeing `self`.
            unsafe { shim::appledrm_subsys_typec_mux_unregister(tc) };
        }
        let _ = self.sleep_phy();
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
        if !self.phy.is_null() {
            let mut max_rate = 8100u32;
            let mut max_lanes = 4u32;
            // SAFETY: queries `phy_validate` on devm-managed `struct phy *`.
            if unsafe {
                shim::appledrm_subsys_phy_dp_caps(self.phy, &mut max_rate, &mut max_lanes)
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
        Ok(LinkRate::Hbr3)
    }

    fn max_lane_count(&self) -> Result<u32> {
        let mut lanes = self.dp_max_lanes.load(Ordering::Acquire);
        if lanes < 2 {
            lanes = 4;
        }
        if !self.phy.is_null() {
            let mut max_rate = 8100u32;
            let mut phy_lanes = 0u32;
            // SAFETY: queries `phy_validate` on devm-managed `struct phy *`.
            if unsafe {
                shim::appledrm_subsys_phy_dp_caps(self.phy, &mut max_rate, &mut phy_lanes)
            } == 0
                && phy_lanes >= 2
            {
                lanes = lanes.min(phy_lanes);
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
        // `atcphy` lane count is controlled by Type-C DP Alt-Mode pin assignment;
        // do not call `phy_configure(.set_lanes = 1)` on `atcphy`.
        Ok(())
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
            irq: self.irq_pending.swap(false, Ordering::AcqRel),
            dp_mode: self.dp_max_lanes.load(Ordering::Acquire),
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
        if !self.xbar_mux.is_null() && self.selected_ufp.swap(u32::MAX, Ordering::AcqRel) != u32::MAX
        {
            // SAFETY: valid devm-managed `struct mux_control *`.
            unsafe { shim::appledrm_subsys_mux_deselect(self.xbar_mux) };
        }
        if !self.phy.is_null() && self.phy_powered.swap(false, Ordering::AcqRel) {
            // SAFETY: valid devm-managed `struct phy *`.
            let _ = unsafe { shim::appledrm_subsys_phy_power(self.phy, false) };
        }
        Ok(())
    }

    fn select_xbar_mux(&self, ufp_index: u32) -> Result<()> {
        if self.xbar_mux.is_null() {
            return Ok(());
        }
        let prev = self.selected_ufp.load(Ordering::Acquire);
        if prev == ufp_index {
            return Ok(());
        }
        if prev != u32::MAX {
            self.selected_ufp.store(u32::MAX, Ordering::Release);
            // SAFETY: deselect previous state before selecting a new UFP index.
            unsafe { shim::appledrm_subsys_mux_deselect(self.xbar_mux) };
        }
        // SAFETY: valid devm-managed `struct mux_control *`.
        let ret = unsafe { shim::appledrm_subsys_mux_select(self.xbar_mux, ufp_index) };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            self.selected_ufp.store(ufp_index, Ordering::Release);
            Ok(())
        }
    }
}
