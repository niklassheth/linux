// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer-2 internal panel output port (`eDP` LCD / mini-LED / PROLED XDR OLED).

use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use kernel::{
    device::Core,
    of,
    platform,
    prelude::*,
    sync::{Arc, Mutex},
};

use crate::common::modes::MILLI_NITS_PER_NIT;
use crate::coordinator;
use crate::iface::ConnectorType;
use crate::port::{OutputPort, PortId, PortKind, PortLinkState};
use crate::shim;

struct EdpHw {
    phy: *mut c_void,
    phy_powered: bool,
    bl_dev: *mut c_void,
}

// SAFETY: handles are only accessed under `EdpPanelPort::hw` and are revoked
// before the owning platform device unbinds.
unsafe impl Send for EdpHw {}

/// Internal built-in display panel port + non-blocking backlight controller.
#[pin_data(PinnedDrop)]
pub(crate) struct EdpPanelPort {
    id: PortId,
    #[pin]
    hw: Mutex<Option<EdpHw>>,
    width_mm: u32,
    height_mm: u32,
    notch_height: u32,
    max_nits: u32,
    is_oled: bool,
    /// Current target brightness in fixed-point milli-nits (`1 nit = 1000 mNits`).
    target_milli_nits: AtomicU32,
    brightness_dirty: AtomicBool,
}

/// Sysfs backlight resolution: centi-nits (0.01 nit per step, 10 mNits/step)
/// so low-end ramps (1..40 nits) fade smoothly into DCP's `binary64` `bl_nits`.
const BACKLIGHT_STEPS_PER_NIT: u32 = 100;
const MILLI_NITS_PER_STEP: u32 = MILLI_NITS_PER_NIT / BACKLIGHT_STEPS_PER_NIT;

unsafe extern "C" fn bl_set_cb(ctx: *mut c_void, level: u32) -> c_int {
    let port_id = PortId(ctx as usize as u32);
    match coordinator::get_port(port_id) {
        Some(port) => port.on_backlight_set(level),
        None => -19, // -ENODEV
    }
}

unsafe extern "C" fn bl_get_cb(ctx: *mut c_void) -> u32 {
    let port_id = PortId(ctx as usize as u32);
    coordinator::get_port(port_id)
        .map(|p| p.on_backlight_get())
        .unwrap_or(0)
}

unsafe extern "C" fn bl_flush_cb(ctx: *mut c_void) -> c_int {
    let port_id = PortId(ctx as usize as u32);
    coordinator::flush_port_brightness(port_id)
}

impl EdpPanelPort {
    /// Parses DT geometry, notch height, max brightness, and optional `dptxphy`
    /// for an internal eDP / mini-LED / OLED panel port.
    pub(crate) fn from_device(
        id: PortId,
        pdev: &platform::Device<Core<'_>>,
        targets: &[(u32, u32)],
        is_oled: bool,
    ) -> Result<Arc<Self>> {
        let dev_raw = pdev.as_ref().as_raw().cast::<c_void>();
        let mut width_mm = 0u32;
        let mut height_mm = 0u32;
        let mut adj_height_mm = 0u32;
        let mut max_nits = 500u32;
        let mut notch_height = 0u32;

        if let Some(np) = pdev.as_ref().of_node() {
            width_mm = np.get_property::<u32>(c"width-mm").unwrap_or(0);
            height_mm = np.get_property::<u32>(c"height-mm").unwrap_or(0);
            adj_height_mm = np.get_property::<u32>(c"adj-height-mm").unwrap_or(0);
            max_nits = np.get_property::<u32>(c"apple,max-brightness").unwrap_or(500);

            if let Ok(nh) = np.get_property::<u32>(c"apple,notch-height") {
                notch_height = nh;
            } else {
                let mut found = false;
                for &(eng_phandle, _) in targets.iter() {
                    if let Some(eng_np) = of::find_node_by_phandle(eng_phandle) {
                        if let Ok(nh) = eng_np.get_property::<u32>(c"apple,notch-height") {
                            notch_height = nh;
                            found = true;
                            break;
                        }
                    }
                }
                if !found {
                    // SAFETY: reads optional `apple,notch-height` from `/aliases/dcp`.
                    let _ = unsafe {
                        shim::appledrm_subsys_of_alias_read_u32(
                            c"dcp".as_char_ptr(),
                            c"apple,notch-height".as_char_ptr(),
                            &mut notch_height,
                        )
                    };
                }
            }
        }

        let eff_height_mm = if notch_height > 0 && adj_height_mm > 0 {
            adj_height_mm
        } else {
            height_mm
        };

        let mut phy: *mut c_void = core::ptr::null_mut();
        if !dev_raw.is_null() {
            // SAFETY: optional `dptx` or `dp-phy` handle owned by devm on `dev_raw`.
            let ret = unsafe {
                shim::appledrm_subsys_phy_get_optional(dev_raw, c"dptx".as_char_ptr(), &mut phy)
            };
            if ret < 0 {
                return Err(Error::from_errno(ret));
            }
            if phy.is_null() {
                // SAFETY: optional `dp-phy` fallback handle owned by devm on `dev_raw`.
                let ret = unsafe {
                    shim::appledrm_subsys_phy_get_optional(
                        dev_raw,
                        c"dp-phy".as_char_ptr(),
                        &mut phy,
                    )
                };
                if ret < 0 {
                    return Err(Error::from_errno(ret));
                }
            }
        }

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
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_with_phy(
        id: PortId,
        dev_raw: *mut c_void,
        phy: *mut c_void,
        width_mm: u32,
        height_mm: u32,
        notch_height: u32,
        max_nits: u32,
        is_oled: bool,
    ) -> Result<Arc<Self>> {
        let initial = if is_oled {
            max_nits.min(50)
        } else {
            max_nits / 2
        };

        let max_steps = max_nits.saturating_mul(BACKLIGHT_STEPS_PER_NIT);
        let initial_steps = initial.saturating_mul(BACKLIGHT_STEPS_PER_NIT);

        let bl_dev = if !dev_raw.is_null() && max_steps > 0 {
            let id_ctx = id.0 as usize as *mut c_void;
            // SAFETY: callbacks route via `PortId` lookup; unregistered in `revoke()`/`Drop`.
            let bd = unsafe {
                shim::appledrm_subsys_backlight_register(
                    dev_raw,
                    c"apple-panel-bl".as_char_ptr(),
                    max_steps,
                    initial_steps,
                    bl_set_cb,
                    bl_get_cb,
                    bl_flush_cb,
                    id_ctx,
                )
            };
            if bd.is_null() {
                pr_warn!(
                    "appledrm: eDP panel port {} failed to register backlight\n",
                    id.0
                );
            }
            bd
        } else {
            core::ptr::null_mut()
        };

        let hw = EdpHw {
            phy,
            phy_powered: false,
            bl_dev,
        };
        Arc::pin_init(
            try_pin_init!(Self {
                id,
                hw <- kernel::new_mutex!(Some(hw), "dcp_edp_hw"),
                width_mm,
                height_mm,
                notch_height,
                max_nits,
                is_oled,
                target_milli_nits: AtomicU32::new(initial.saturating_mul(MILLI_NITS_PER_NIT)),
                brightness_dirty: AtomicBool::new(true),
            }),
            GFP_KERNEL,
        )
    }

    fn teardown_hw(hw: &mut EdpHw) {
        if !hw.bl_dev.is_null() {
            let bd = core::mem::replace(&mut hw.bl_dev, core::ptr::null_mut());
            // SAFETY: unregisters sysfs backlight & flushes work before teardown.
            unsafe { shim::appledrm_subsys_backlight_unregister(bd) };
        }
        if !hw.phy.is_null() && hw.phy_powered {
            hw.phy_powered = false;
            // SAFETY: balances previous `phy_power(true)`.
            let _ = unsafe { shim::appledrm_subsys_phy_power(hw.phy, false) };
        }
    }

    /// Consumes any staged brightness update (in milli-nits) to embed into the next swap record.
    pub(crate) fn take_pending_milli_nits_inner(&self) -> Option<u32> {
        if self.brightness_dirty.swap(false, Ordering::AcqRel) {
            Some(self.target_milli_nits.load(Ordering::Acquire))
        } else {
            None
        }
    }
}

#[pinned_drop]
impl PinnedDrop for EdpPanelPort {
    fn drop(self: Pin<&mut Self>) {
        self.revoke();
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
            dp_max_lanes: 0,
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
        if !hw.phy.is_null() && hw.phy_powered {
            hw.phy_powered = false;
            // SAFETY: `hw.phy` is valid while `Some` under `self.hw`.
            let _ = unsafe { shim::appledrm_subsys_phy_power(hw.phy, false) };
        }
        Ok(())
    }

    fn take_pending_milli_nits(&self) -> Option<u32> {
        self.take_pending_milli_nits_inner()
    }

    fn restage_nits(&self) {
        self.brightness_dirty.store(true, Ordering::Release);
    }

    fn has_fixed_sink(&self) -> bool {
        true
    }

    fn panel_max_milli_nits(&self) -> u32 {
        self.max_nits.saturating_mul(MILLI_NITS_PER_NIT)
    }

    fn panel_size_mm(&self) -> Option<(u32, u32)> {
        if self.width_mm > 0 && self.height_mm > 0 {
            Some((self.width_mm, self.height_mm))
        } else {
            None
        }
    }

    fn panel_notch_height(&self) -> u32 {
        self.notch_height
    }

    fn revoke(&self) {
        let mut taken = self.hw.lock().take();
        if let Some(hw) = taken.as_mut() {
            Self::teardown_hw(hw);
        }
    }

    fn on_backlight_set(&self, level: u32) -> c_int {
        let max_steps = self.max_nits.saturating_mul(BACKLIGHT_STEPS_PER_NIT);
        let clamped_milli = level
            .min(max_steps)
            .saturating_mul(MILLI_NITS_PER_STEP);
        self.target_milli_nits.store(clamped_milli, Ordering::Release);
        self.brightness_dirty.store(true, Ordering::Release);
        0
    }

    fn on_backlight_get(&self) -> u32 {
        self.target_milli_nits.load(Ordering::Acquire) / MILLI_NITS_PER_STEP
    }

    fn has_pending_brightness(&self) -> bool {
        self.brightness_dirty.load(Ordering::Acquire)
    }
}
