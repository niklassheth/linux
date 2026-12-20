// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Rust DRM KMS bridge: handles every atomic check, modeset, multi-plane swap
//! flush, CTM upload, connector detection, mode list population, and 24 MHz
//! hardware-timestamp vblank conversion called by `shim/kms_shim.c`.

pub(crate) mod color;
pub(crate) mod plane;

use core::ffi::c_int;

use kernel::prelude::*;

use crate::coordinator;
use crate::engine::iomfb::SwapSubmission;
use crate::hw::wire_common::SWAP_SURFACES;
use crate::iface::{ModeSelection, Rect};
use crate::kms::color::{build_ctm_matrix_req, select_color_mode};
use crate::kms::plane::{build_surface, validate_planes, PlaneFrameDesc};
use crate::port::PortId;
use crate::shim::{self, KmsModeDesc, KmsPlaneDesc};
use crate::xbar::EngineId;

/// Apple Silicon DCP firmware timebase frequency (`S3_4_C15_C10_6`: 24 MHz).
const APPLE_FW_CLOCK_HZ: u64 = 24_000_000;

/// Converts a 24 MHz DCP firmware hardware presentation timestamp (`D590`/`D594`
/// `timestamps[2]`) into `(present_ktime_ns, from_hw_ts, counter_ticks)` on
/// `CLOCK_MONOTONIC` using an IRQ-disabled paired `(ktime_get_ns, S3_4_C15_C10_6)`
/// snapshot, falling back cleanly to `(now_ns, false, now_ticks)` when unavailable
/// or stale (`>= 1 s`).
pub(crate) fn fw_ts_to_ktime_ns(hw_ts_ticks: u64) -> (u64, bool, u64) {
    let mut now_ns = 0u64;
    let mut now_ticks = 0u64;
    // SAFETY: reads paired `(ktime_get_ns(), S3_4_C15_C10_6)` with IRQs disabled.
    unsafe { shim::appledrm_subsys_fw_clock_snapshot(&mut now_ns, &mut now_ticks) };

    if hw_ts_ticks == 0 || hw_ts_ticks > now_ticks {
        return (now_ns, false, now_ticks);
    }
    let delta_ticks = now_ticks - hw_ts_ticks;
    if delta_ticks >= APPLE_FW_CLOCK_HZ {
        return (now_ns, false, now_ticks);
    }
    // `delta_ticks < 24_000_000`, so `delta_ticks * 1_000_000_000 < 2.4e16 << u64::MAX`.
    let age_ns = (delta_ticks * 1_000_000_000) / APPLE_FW_CLOCK_HZ;
    (now_ns.saturating_sub(age_ns), true, now_ticks)
}

fn convert_plane_desc(raw: &KmsPlaneDesc) -> PlaneFrameDesc {
    PlaneFrameDesc {
        drm_format: raw.drm_format,
        modifier: raw.modifier,
        fb_width: raw.fb_width,
        fb_height: raw.fb_height,
        src: Rect {
            x: raw.src_x,
            y: raw.src_y,
            w: raw.src_w,
            h: raw.src_h,
        },
        dst: Rect {
            x: raw.dst_x,
            y: raw.dst_y,
            w: raw.dst_w,
            h: raw.dst_h,
        },
        pitches: raw.pitches,
        offsets: raw.offsets,
        iovas: raw.iovas,
        buf_size: raw.buf_size,
        full_range: raw.full_range != 0,
        ycbcr_encoding: raw.ycbcr_encoding,
        blend_mode: raw.blend_mode,
    }
}

/// Connector detect hook called by `shim/kms_shim.c`.
#[no_mangle]
extern "C" fn appledrm_rs_connector_detect(port_id: u32) -> bool {
    let pid = PortId(port_id);
    // A built-in panel stays attached while its engine is blanked or parked,
    // even though firmware drops the sink for that time.
    if coordinator::get_port(pid).is_some_and(|p| p.has_fixed_sink()) {
        return true;
    }
    if let Some(eng) = coordinator::engine_for_port(pid) {
        return eng.iomfb.is_connected();
    }
    false
}

/// Connector EDID fetch hook called by `shim/kms_shim.c`.
/// Returns number of EDID bytes copied into `out_buf`, or a negative errno.
#[no_mangle]
unsafe extern "C" fn appledrm_rs_connector_get_edid(
    port_id: u32,
    out_buf: *mut u8,
    max_len: usize,
) -> c_int {
    if out_buf.is_null() || max_len == 0 {
        return EINVAL.to_errno();
    }
    let Some(eng) = coordinator::engine_for_port(PortId(port_id)) else {
        return ENODEV.to_errno();
    };
    let edid = match eng.copy_edid() {
        Ok(b) => b,
        Err(e) => return e.to_errno(),
    };
    if edid.len() > max_len {
        return EMSGSIZE.to_errno();
    }
    // SAFETY: caller provides a writable buffer of `max_len >= edid.len()` bytes.
    let dst = unsafe { core::slice::from_raw_parts_mut(out_buf, edid.len()) };
    dst.copy_from_slice(&edid);
    edid.len() as c_int
}

/// Connector `get_modes` hook called by `shim/kms_shim.c`.
#[no_mangle]
unsafe extern "C" fn appledrm_rs_connector_get_modes(
    port_id: u32,
    out_modes: *mut KmsModeDesc,
    max_modes: u32,
) -> c_int {
    if out_modes.is_null() || max_modes == 0 {
        return 0;
    }
    let Some(eng) = coordinator::engine_for_port(PortId(port_id)) else {
        return 0;
    };
    let notch = coordinator::get_port(PortId(port_id))
        .map(|p| p.panel_notch_height())
        .unwrap_or(0);
    let Ok(modes) = eng.iomfb.timing_modes() else {
        return 0;
    };

    let limit = modes.len().min(max_modes as usize);
    // SAFETY: caller guarantees `out_modes` has space for `max_modes` elements.
    let out_slice = unsafe { core::slice::from_raw_parts_mut(out_modes, limit) };
    for i in 0..limit {
        let m = &modes[i];
        let eff_notch = if notch > 0 && m.v.active > notch {
            notch
        } else {
            0
        };
        let v_active = m.v.active.saturating_sub(eff_notch);
        let hsync_start = m.h.active.saturating_add(m.h.front_porch);
        let hsync_end = hsync_start.saturating_add(m.h.sync_width);
        let vsync_start = v_active.saturating_add(m.v.front_porch);
        let vsync_end = vsync_start
            .saturating_add(m.v.sync_width)
            .saturating_add(eff_notch);
        out_slice[i] = KmsModeDesc {
            clock_khz: m.clock_khz(),
            hdisplay: m.h.active as u16,
            hsync_start: hsync_start as u16,
            hsync_end: hsync_end as u16,
            htotal: m.h.total.max(hsync_end) as u16,
            vdisplay: v_active as u16,
            vsync_start: vsync_start as u16,
            vsync_end: vsync_end as u16,
            vtotal: m.v.total.max(vsync_end) as u16,
            timing_mode_id: m.id,
            is_preferred: if m.is_preferred { 1 } else { 0 },
            _pad: [0; 3],
        };
    }
    limit as c_int
}

/// CRTC `atomic_check` hook validating connector->engine routing and all active
/// planes against `ChipConfig::plane_caps`.
#[no_mangle]
unsafe extern "C" fn appledrm_rs_crtc_atomic_check(
    crtc_idx: u32,
    port_id: u32,
    planes: *const KmsPlaneDesc,
    nr_planes: u32,
) -> c_int {
    let target_eid = EngineId(crtc_idx);
    let Some(eng) = coordinator::get_engine(target_eid) else {
        return -19; // -ENODEV
    };
    if port_id != u32::MAX {
        match coordinator::engine_for_port(PortId(port_id)) {
            Some(routed) if routed.id == target_eid => {}
            _ => return -22, // -EINVAL: port is not currently routed to this CRTC
        }
    }
    if nr_planes == 0 || planes.is_null() {
        return 0;
    }
    let count = (nr_planes as usize).min(SWAP_SURFACES);
    // SAFETY: caller passes a valid array of `nr_planes` descriptors.
    let raw_slice = unsafe { core::slice::from_raw_parts(planes, count) };
    let mut parsed = [PlaneFrameDesc {
        drm_format: 0,
        modifier: 0,
        fb_width: 0,
        fb_height: 0,
        src: Rect::default(),
        dst: Rect::default(),
        pitches: [0; 3],
        offsets: [0; 3],
        iovas: [0; 3],
        buf_size: 0,
        full_range: false,
        ycbcr_encoding: 0,
        blend_mode: 0,
    }; SWAP_SURFACES];
    for i in 0..count {
        parsed[i] = convert_plane_desc(&raw_slice[i]);
    }
    match validate_planes(&eng.cfg.plane_caps, &parsed[..count]) {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

/// CRTC `atomic_enable` hook selecting matching timing + color mode and powering output on.
#[no_mangle]
extern "C" fn appledrm_rs_crtc_enable(
    crtc_idx: u32,
    port_id: u32,
    hdisplay: u32,
    vdisplay: u32,
    vrefresh_hz: u32,
) {
    let Some(fab) = coordinator::routed_fabric() else {
        return;
    };
    let _route = fab.lock();
    let Some(eng) = routed_engine(crtc_idx, port_id) else {
        return;
    };
    let port = coordinator::get_port(PortId(port_id));
    let notch = port.as_ref().map(|p| p.panel_notch_height()).unwrap_or(0);
    let hw_vdisplay = vdisplay.saturating_add(notch);

    if let Some(p) = port.as_ref() {
        if p.has_fixed_sink() {
            // Undo the blanking park: PHY first, then the engine.
            if let Err(e) = p.wake_phy() {
                pr_warn!("appledrm: port {} wake_phy failed: {:?}\n", port_id, e);
            }
            if let Err(e) = eng.wake_and_boot() {
                pr_err!("appledrm: engine {} wake failed: {:?}\n", crtc_idx, e);
                return;
            }
        }
        // The backlight target has to follow the output power-up.
        p.restage_nits();
    }

    let Ok(modes) = eng.iomfb.timing_modes() else {
        return;
    };
    let chosen = modes
        .iter()
        .find(|m| {
            m.h.active == hdisplay
                && (m.v.active == hw_vdisplay || m.v.active == vdisplay)
                && m.vrefresh_hz() == vrefresh_hz
        })
        .or_else(|| {
            modes.iter().find(|m| {
                m.h.active == hdisplay && (m.v.active == hw_vdisplay || m.v.active == vdisplay)
            })
        })
        .or_else(|| modes.first());

    let Some(tm) = chosen else {
        let _ = eng.wake_and_boot();
        return;
    };

    let global_colors = eng.iomfb.color_modes().ok();
    let color_slice = if !tm.color_modes.is_empty() {
        tm.color_modes.as_slice()
    } else if let Some(ref gc) = global_colors {
        gc.as_slice()
    } else {
        &[]
    };
    let (color_id, boot_color_id) = select_color_mode(color_slice).unwrap_or((0, None));
    if let Some(cm) = color_slice.iter().find(|c| c.id == color_id) {
        pr_info!(
            "appledrm: engine {} mode {}x{}@{}Hz timing={} color={} (enc={} depth={} eotf={} range={} col={} boot={:?})\n",
            crtc_idx,
            tm.h.active,
            tm.v.active,
            tm.vrefresh_hz(),
            tm.id,
            cm.id,
            cm.pixel_encoding,
            cm.depth,
            cm.eotf,
            cm.dynamic_range,
            cm.colorimetry,
            boot_color_id
        );
    }

    let sel = ModeSelection {
        timing_mode_id: tm.id,
        color_mode_id: color_id,
        bootstrap_color_mode_id: boot_color_id,
        mode_vrr: tm.is_vrr(),
    };
    if let Err(e) = eng.enable_output(sel) {
        pr_warn!("appledrm: engine {} enable_output failed: {:?}\n", crtc_idx, e);
    } else {
        let (lead_nclks, period_nclks) = eng.iomfb.timing_params();
        if lead_nclks != 0 || period_nclks != 0 {
            coordinator::notify_engine_timing_params(eng.id, lead_nclks, period_nclks);
        }
    }
}

/// CRTC `atomic_disable` hook aborting swaps and powering down display pipe.
#[no_mangle]
extern "C" fn appledrm_rs_crtc_disable(crtc_idx: u32, port_id: u32) {
    let Some(fab) = coordinator::routed_fabric() else {
        return;
    };
    let _route = fab.lock();
    // An engine whose port went away was already shut off by the unplug.
    let Some(eng) = routed_engine(crtc_idx, port_id) else {
        return;
    };
    eng.disable_output();
    if let Some(port) = coordinator::get_port(PortId(port_id)) {
        if port.has_fixed_sink() && eng.cfg.park_on_blank {
            if let Err(e) = eng.park() {
                pr_warn!("appledrm: engine {} park failed: {:?}\n", crtc_idx, e);
            }
            let _ = port.sleep_phy();
        }
    }
}

/// Returns the engine behind CRTC `crtc_idx` if `port_id` is routed to it.
/// Only stable while the caller holds the fabric's routing lock.
fn routed_engine(crtc_idx: u32, port_id: u32) -> Option<kernel::sync::Arc<crate::engine::DcpEngine>> {
    let eng = coordinator::engine_for_port(PortId(port_id))?;
    if eng.id == EngineId(crtc_idx) {
        Some(eng)
    } else {
        None
    }
}

/// CRTC `atomic_flush` hook submitting up to 4 planes + optional CTM + staged
/// panel brightness to firmware. Returns the id of the submitted swap, or a
/// negative errno if no swap was submitted.
#[no_mangle]
unsafe extern "C" fn appledrm_rs_crtc_flush(
    crtc_idx: u32,
    port_id: u32,
    planes: *const KmsPlaneDesc,
    nr_planes: u32,
    has_ctm: bool,
    ctm9: *const u64,
) -> i64 {
    let Some(fab) = coordinator::routed_fabric() else {
        return ENODEV.to_errno() as i64;
    };
    let _route = fab.lock();
    // The port may have been unplugged since the commit was checked.
    let Some(eng) = routed_engine(crtc_idx, port_id) else {
        return ENODEV.to_errno() as i64;
    };

    if has_ctm && !ctm9.is_null() && eng.cfg.supports_ctm {
        // SAFETY: `ctm9` points to 9 `u64` DRM CTM entries when `has_ctm` is true.
        let arr: &[u64; 9] = unsafe { &*(ctm9 as *const [u64; 9]) };
        let req = build_ctm_matrix_req(Some(arr));
        let _ = eng.iomfb.set_matrix(&req);
    }

    let mut sub = SwapSubmission::default();
    let mut notch = 0u32;
    let port = coordinator::get_port(PortId(port_id));
    if let Some(port) = port.as_ref() {
        sub.brightness_nits = port.take_pending_nits();
        sub.max_nits = port.panel_max_nits();
        notch = port.panel_notch_height();
    }

    if !planes.is_null() && nr_planes > 0 {
        let count = (nr_planes as usize).min(SWAP_SURFACES);
        // SAFETY: caller guarantees `planes` has `nr_planes` valid descriptors.
        let raw_slice = unsafe { core::slice::from_raw_parts(planes, count) };
        for i in 0..count {
            let mut desc = convert_plane_desc(&raw_slice[i]);
            if notch > 0 {
                desc.dst.y = desc.dst.y.saturating_add(notch);
            }
            if let Ok((surf, iova)) =
                build_surface(&eng.cfg.plane_caps, &desc, (i as u32) + 1)
            {
                sub.surfaces[i] = Some((surf, iova, desc.src, desc.dst));
            }
        }
    } else {
        sub.clear = true;
    }

    match eng.submit_swap(&sub) {
        Ok(swap_id) => swap_id as i64,
        Err(e) => {
            pr_warn!("appledrm: engine {} submit_swap failed: {:?}\n", crtc_idx, e);
            if sub.brightness_nits.is_some() {
                if let Some(port) = port.as_ref() {
                    port.restage_nits();
                }
            }
            e.to_errno() as i64
        }
    }
}
