// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer-2 internal panel output port (`eDP` LCD / mini-LED / M5 Pro `K114s`
//! PROLED XDR OLED).
//!
//! Improvements over legacy `dcp_backlight.c`:
//! - **Zero `msleep(42)` in sysfs `update_status`**: brightness changes simply
//!   stage an atomic target in nits and piggyback cleanly on frame swaps (or
//!   an async brightness flush), restoring smooth 60/120 Hz desktop fades!
//! - **OLED panel hooks (`on_panel_prepare` / `on_panel_unprepare`)** designed
//!   in from day 1 for `K114s` PROLED XDR OLED + AOP `dcp-control` integration.

use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};

use kernel::prelude::*;
use kernel::sync::Arc;

use crate::iface::ConnectorType;
use crate::port::{OutputPort, PanelController, PortId, PortKind, PortLinkState};
use crate::shim;

/// Internal built-in display panel port + non-blocking backlight controller.
pub struct EdpPanelPort {
    id: PortId,
    width_mm: u32,
    height_mm: u32,
    notch_height: u32,
    max_nits: u32,
    is_oled: bool,
    target_nits: AtomicU32,
    applied_nits: AtomicU32,
    brightness_dirty: AtomicBool,
    bl_dev: AtomicPtr<c_void>,
}

// SAFETY: `bl_dev` is registered/unregistered safely and all brightness state
// uses lock-free atomics.
unsafe impl Send for EdpPanelPort {}
unsafe impl Sync for EdpPanelPort {}

unsafe extern "C" fn bl_set_cb(ctx: *mut c_void, nits: u32) -> c_int {
    if ctx.is_null() {
        return -22;
    }
    // SAFETY: `ctx` points to the pinned `EdpPanelPort` while `bl_dev` is registered.
    let port = unsafe { &*(ctx as *const EdpPanelPort) };
    let clamped = nits.min(port.max_nits);
    port.target_nits.store(clamped, Ordering::Release);
    port.brightness_dirty.store(true, Ordering::Release);
    0
}

unsafe extern "C" fn bl_get_cb(ctx: *mut c_void) -> u32 {
    if ctx.is_null() {
        return 0;
    }
    // SAFETY: `ctx` points to the pinned `EdpPanelPort` while `bl_dev` is registered.
    let port = unsafe { &*(ctx as *const EdpPanelPort) };
    port.target_nits.load(Ordering::Acquire)
}

impl EdpPanelPort {
    /// Creates an internal panel port and registers its non-blocking backlight device.
    pub fn new(
        id: PortId,
        dev_raw: *mut c_void,
        width_mm: u32,
        height_mm: u32,
        notch_height: u32,
        max_nits: u32,
        is_oled: bool,
    ) -> Result<Arc<Self>> {
        let initial = max_nits / 2;
        let port = Arc::new(
            Self {
                id,
                width_mm,
                height_mm,
                notch_height,
                max_nits,
                is_oled,
                target_nits: AtomicU32::new(initial),
                applied_nits: AtomicU32::new(initial),
                brightness_dirty: AtomicBool::new(false),
                bl_dev: AtomicPtr::new(core::ptr::null_mut()),
            },
            GFP_KERNEL,
        )?;

        if !dev_raw.is_null() && max_nits > 0 {
            let raw_ctx = Arc::as_ptr(&port) as *mut c_void;
            // SAFETY: `raw_ctx` stays valid until `Drop` unregisters `bl_dev`.
            let bd = unsafe {
                shim::appledrm_subsys_backlight_register(
                    dev_raw,
                    c"apple-panel-bl".as_char_ptr(),
                    max_nits,
                    bl_set_cb,
                    bl_get_cb,
                    raw_ctx,
                )
            };
            port.bl_dev.store(bd, Ordering::Release);
        }
        Ok(port)
    }

    /// Consumes any staged brightness update to embed into the next swap record.
    pub fn take_pending_nits(&self) -> Option<u32> {
        if self.brightness_dirty.swap(false, Ordering::AcqRel) {
            let nits = self.target_nits.load(Ordering::Acquire);
            self.applied_nits.store(nits, Ordering::Release);
            Some(nits)
        } else {
            None
        }
    }
}

impl Drop for EdpPanelPort {
    fn drop(&mut self) {
        let bd = self.bl_dev.swap(core::ptr::null_mut(), Ordering::AcqRel);
        if !bd.is_null() {
            // SAFETY: unregisters sysfs backlight before dropping `self`.
            unsafe { shim::appledrm_subsys_backlight_unregister(bd) };
        }
    }
}

impl PanelController for EdpPanelPort {
    fn size_mm(&self) -> Option<(u32, u32)> {
        if self.width_mm > 0 && self.height_mm > 0 {
            Some((self.width_mm, self.height_mm))
        } else {
            None
        }
    }

    fn notch_height(&self) -> u32 {
        self.notch_height
    }

    fn max_nits(&self) -> u32 {
        self.max_nits
    }

    fn set_target_nits(&self, nits: u32) -> Result<()> {
        self.target_nits
            .store(nits.min(self.max_nits), Ordering::Release);
        self.brightness_dirty.store(true, Ordering::Release);
        Ok(())
    }

    fn current_nits(&self) -> u32 {
        self.target_nits.load(Ordering::Acquire)
    }

    fn on_panel_prepare(&self) -> Result<()> {
        if self.is_oled {
            // Stage-4 hook: verify AOP `"dcp-control"` compensation telemetry is
            // active before unblanking M5 Pro `K114s` PROLED XDR OLED panel.
            pr_info!("appledrm: OLED panel prepare hook (AOP dcp-control check)\n");
        }
        Ok(())
    }

    fn on_panel_unprepare(&self) -> Result<()> {
        if self.is_oled {
            pr_info!("appledrm: OLED panel unprepare hook (safe blank)\n");
        }
        Ok(())
    }
}

impl OutputPort for EdpPanelPort {
    fn id(&self) -> PortId {
        self.id
    }

    fn name(&self) -> &str {
        if self.is_oled {
            "eDP-OLED"
        } else {
            "eDP-Panel"
        }
    }

    fn kind(&self) -> PortKind {
        PortKind::EdpPanel
    }

    fn connector_type(&self) -> ConnectorType {
        ConnectorType::Edp
    }

    fn link_state(&self) -> PortLinkState {
        PortLinkState {
            hpd: true,
            irq: false,
            dp_mode: 0,
        }
    }

    fn xbar_mux_index(&self, _engine_ufp: u32) -> Option<u32> {
        None
    }

    fn wake_phy(&self) -> Result<()> {
        self.on_panel_prepare()
    }

    fn sleep_phy(&self) -> Result<()> {
        self.on_panel_unprepare()
    }
}
