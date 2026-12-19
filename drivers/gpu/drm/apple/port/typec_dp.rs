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
    dp_mode: AtomicU32,
    phy_powered: AtomicBool,
}

// SAFETY: devm-managed `phy` / `xbar_mux` and registered `typec_mux` are safe
// to invoke from synchronized coordinator / callback threads.
unsafe impl Send for TypecDpPort {}
unsafe impl Sync for TypecDpPort {}

unsafe extern "C" fn typec_mux_callback(ctx: *mut c_void, hpd: bool, irq: bool, dp_mode: u32) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: `ctx` is the stable `Arc` raw pointer registered while `TypecDpPort` is alive.
    let port = unsafe { &*(ctx as *const TypecDpPort) };
    port.hpd.store(hpd, Ordering::Release);
    if irq {
        port.irq_pending.store(true, Ordering::Release);
    }
    port.dp_mode.store(dp_mode, Ordering::Release);
    coordinator::notify_port_event(port.id, hpd, irq, dp_mode);
}

impl TypecDpPort {
    /// Constructs a USB-C DP port from a probed platform `struct device *`.
    pub fn from_device(id: PortId, dev_raw: *mut c_void, dptx_target: (u8, u8)) -> Result<Arc<Self>> {
        // SAFETY: `dev_raw` is a valid platform `struct device *` during probe.
        let (phy, xbar_mux) = unsafe {
            (
                shim::appledrm_subsys_phy_get(dev_raw, c"dp".as_char_ptr()),
                shim::appledrm_subsys_mux_get(dev_raw, c"dpxbar".as_char_ptr()),
            )
        };

        let port = Arc::new(
            Self {
                id,
                dptx_target,
                phy,
                xbar_mux,
                typec_mux: AtomicPtr::new(core::ptr::null_mut()),
                hpd: AtomicBool::new(false),
                irq_pending: AtomicBool::new(false),
                dp_mode: AtomicU32::new(0),
                phy_powered: AtomicBool::new(false),
            },
            GFP_KERNEL,
        )?;

        let raw_ctx = Arc::as_ptr(&port) as *mut c_void;
        // SAFETY: `raw_ctx` stays valid until `Drop` unregisters `typec_mux`.
        let tc = unsafe {
            shim::appledrm_subsys_typec_mux_register(dev_raw, typec_mux_callback, raw_ctx)
        };
        port.typec_mux.store(tc, Ordering::Release);
        Ok(port)
    }
}

impl Drop for TypecDpPort {
    fn drop(&mut self) {
        let tc = self.typec_mux.swap(core::ptr::null_mut(), Ordering::AcqRel);
        if !tc.is_null() {
            // SAFETY: unregisters our callback before freeing `self`.
            unsafe { shim::appledrm_subsys_typec_mux_unregister(tc) };
        }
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
        Ok(LinkRate::Hbr3)
    }

    fn max_lane_count(&self) -> Result<u32> {
        let mode = self.dp_mode.load(Ordering::Acquire);
        // Pin assignment D = 2 lanes; C/E = 4 lanes.
        Ok(if mode == 4 { 2 } else { 4 })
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
            dp_mode: self.dp_mode.load(Ordering::Acquire),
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
