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

use crate::coordinator;
use crate::iface::ConnectorType;
use crate::port::{OutputPort, PanelController, PortId, PortKind, PortLinkState};
use crate::shim;

/// Internal built-in display panel port + non-blocking backlight controller.
pub struct EdpPanelPort {
    id: PortId,
    phy: *mut c_void,
    phy_powered: AtomicBool,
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

// SAFETY: `phy` and `bl_dev` are devm/lifecycle-managed and all brightness state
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

unsafe extern "C" fn bl_flush_cb(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: `ctx` points to `EdpPanelPort`; `appledrm_subsys_backlight_unregister`
    // cancels `flush_work` synchronously before `EdpPanelPort` drops.
    let port = unsafe { &*(ctx as *const EdpPanelPort) };
    coordinator::flush_port_brightness(port.id);
}

impl EdpPanelPort {
    /// Parses DT geometry, notch height, max brightness, and optional `dptxphy`
    /// for an internal eDP / mini-LED / OLED panel port.
    pub fn from_device(
        id: PortId,
        dev_raw: *mut c_void,
        targets: &[(*const c_void, u32)],
        is_oled: bool,
    ) -> Result<Arc<Self>> {
        let mut width_mm = 0u32;
        let mut height_mm = 0u32;
        let mut adj_height_mm = 0u32;
        let mut max_nits = 500u32;
        let mut notch_height = 0u32;

        if !dev_raw.is_null() {
            // SAFETY: `dev_raw` is a valid platform `struct device *` during probe.
            unsafe {
                let _ = shim::appledrm_subsys_of_read_u32_index(
                    dev_raw,
                    c"width-mm".as_char_ptr(),
                    0,
                    &mut width_mm,
                );
                let _ = shim::appledrm_subsys_of_read_u32_index(
                    dev_raw,
                    c"height-mm".as_char_ptr(),
                    0,
                    &mut height_mm,
                );
                let _ = shim::appledrm_subsys_of_read_u32_index(
                    dev_raw,
                    c"adj-height-mm".as_char_ptr(),
                    0,
                    &mut adj_height_mm,
                );
                let _ = shim::appledrm_subsys_of_read_u32_index(
                    dev_raw,
                    c"apple,max-brightness".as_char_ptr(),
                    0,
                    &mut max_nits,
                );

                // `gravity-bootloader` appends `apple,notch-height` onto `/aliases/dcp`;
                // check port node first, then routed engine DT node, then `dcp` alias.
                if shim::appledrm_subsys_of_read_u32_index(
                    dev_raw,
                    c"apple,notch-height".as_char_ptr(),
                    0,
                    &mut notch_height,
                ) != 0
                {
                    let mut found = false;
                    for &(eng_np, _) in targets.iter() {
                        if !eng_np.is_null()
                            && shim::appledrm_subsys_of_node_read_u32(
                                eng_np,
                                c"apple,notch-height".as_char_ptr(),
                                &mut notch_height,
                            ) == 0
                        {
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        let _ = shim::appledrm_subsys_of_alias_read_u32(
                            c"dcp".as_char_ptr(),
                            c"apple,notch-height".as_char_ptr(),
                            &mut notch_height,
                        );
                    }
                }
            }
        }

        let eff_height_mm = if notch_height > 0 && adj_height_mm > 0 {
            adj_height_mm
        } else {
            height_mm
        };

        let phy = if !dev_raw.is_null() {
            // SAFETY: optional `dptx` or `dp-phy` handle owned by devm on `dev_raw`.
            unsafe {
                let p = shim::appledrm_subsys_phy_get(dev_raw, c"dptx".as_char_ptr());
                if !p.is_null() {
                    p
                } else {
                    shim::appledrm_subsys_phy_get(dev_raw, c"dp-phy".as_char_ptr())
                }
            }
        } else {
            core::ptr::null_mut()
        };

        pr_info!(
            "appledrm: eDP panel port {}: size={}x{}mm notch={}px max_nits={} phy={}\n",
            id.0,
            width_mm,
            eff_height_mm,
            notch_height,
            max_nits,
            !phy.is_null()
        );

        Self::new_with_phy(
            id,
            dev_raw,
            phy,
            width_mm,
            eff_height_mm,
            notch_height,
            max_nits,
            is_oled,
        )
    }

    /// Creates an internal panel port and registers its non-blocking backlight device.
    pub fn new_with_phy(
        id: PortId,
        dev_raw: *mut c_void,
        phy: *mut c_void,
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
                phy,
                phy_powered: AtomicBool::new(false),
                width_mm,
                height_mm,
                notch_height,
                max_nits,
                is_oled,
                target_nits: AtomicU32::new(initial),
                applied_nits: AtomicU32::new(initial),
                // Mark initial brightness dirty so the first KMS swap lights the backlight!
                brightness_dirty: AtomicBool::new(true),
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
                    bl_flush_cb,
                    raw_ctx,
                )
            };
            port.bl_dev.store(bd, Ordering::Release);
        }
        Ok(port)
    }

    /// Consumes any staged brightness update to embed into the next swap record.
    pub fn take_pending_nits_inner(&self) -> Option<u32> {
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
            // SAFETY: unregisters sysfs backlight & flushes work before dropping `self`.
            unsafe { shim::appledrm_subsys_backlight_unregister(bd) };
        }
        let _ = self.sleep_phy();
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
        if !self.phy.is_null() && !self.phy_powered.swap(true, Ordering::AcqRel) {
            // SAFETY: `self.phy` is a valid devm-managed `struct phy *` (`dptxphy`).
            let ret = unsafe { shim::appledrm_subsys_phy_power(self.phy, true) };
            if ret < 0 {
                self.phy_powered.store(false, Ordering::Release);
                return Err(Error::from_errno(ret));
            }
        }
        self.on_panel_prepare()
    }

    fn sleep_phy(&self) -> Result<()> {
        let res = self.on_panel_unprepare();
        if !self.phy.is_null() && self.phy_powered.swap(false, Ordering::AcqRel) {
            // SAFETY: powers down `dptxphy` cleanly when panel port sleeps.
            let _ = unsafe { shim::appledrm_subsys_phy_power(self.phy, false) };
        }
        res
    }

    fn take_pending_nits(&self) -> Option<u32> {
        self.take_pending_nits_inner()
    }

    fn panel_max_nits(&self) -> u32 {
        self.max_nits
    }

    fn panel_size_mm(&self) -> Option<(u32, u32)> {
        self.size_mm()
    }

    fn panel_notch_height(&self) -> u32 {
        self.notch_height
    }
}
