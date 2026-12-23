// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Rust DRM KMS bridge: handles every atomic check, modeset, multi-plane swap
//! flush, CTM upload, connector detection, mode list population, and 24 MHz
//! hardware-timestamp vblank conversion called by `shim/kms_shim.c`.
//!
//! KMS talks exclusively in `(crtc_idx, PortId)`; DCP engine assignment and
//! failover are owned internally by [`crate::coordinator`].

pub(crate) mod color;
pub(crate) mod plane;

use core::ffi::c_int;

use kernel::prelude::*;

use crate::config::BlankPolicy;
use crate::coordinator;
use crate::engine::iomfb::SwapSubmission;
use crate::hw::wire_common::SWAP_SURFACES;
use crate::engine::os_parser::ParsedTimingMode;
use crate::iface::{ModeSelection, Rect};
use crate::kms::color::{build_ctm_matrix_req, select_color_mode};
use crate::kms::plane::{build_surface, validate_planes, PlaneFrameDesc};
use crate::port::PortId;
use crate::shim::{self, KmsModeDesc, KmsPlaneDesc};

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

fn timing_mode_to_kms_desc(m: &ParsedTimingMode, notch: u32) -> KmsModeDesc {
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
    KmsModeDesc {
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
    }
}

fn timing_mode_allowed(m: &ParsedTimingMode, skip_fractional: bool) -> bool {
    if !skip_fractional || m.v.precise_sync_rate <= 0 {
        return true;
    }
    let rate = m.v.precise_sync_rate as u64;
    let nearest_int = (rate + 0x8000) & !0xffffu64;
    rate.abs_diff(nearest_int) < 0x0400
}

/// Resolves a DRM display mode back to the exact firmware `TimingMode`.
///
/// First matches all 9 timing fields identically (distinguishing fractional
/// refresh rates like 59.94 Hz vs 60.00 Hz and CVT vs CEA variants). If no
/// exact timing match exists (e.g. a userspace-synthesized mode), falls back
/// to matching active dimensions and the closest pixel clock within 0.5%.
/// Never silently falls back to an unrelated mode.
fn match_timing_mode<'a>(
    modes: &'a [ParsedTimingMode],
    req: &KmsModeDesc,
    notch: u32,
    skip_fractional: bool,
) -> Option<&'a ParsedTimingMode> {
    if let Some(exact) = modes.iter().find(|m| {
        if !timing_mode_allowed(m, skip_fractional) {
            return false;
        }
        let d = timing_mode_to_kms_desc(m, notch);
        d.clock_khz == req.clock_khz
            && d.hdisplay == req.hdisplay
            && d.hsync_start == req.hsync_start
            && d.hsync_end == req.hsync_end
            && d.htotal == req.htotal
            && d.vdisplay == req.vdisplay
            && d.vsync_start == req.vsync_start
            && d.vsync_end == req.vsync_end
            && d.vtotal == req.vtotal
    }) {
        return Some(exact);
    }

    let mut best: Option<(&ParsedTimingMode, u32)> = None;
    for m in modes {
        if !timing_mode_allowed(m, skip_fractional) {
            continue;
        }
        let d = timing_mode_to_kms_desc(m, notch);
        let v_matches = d.vdisplay == req.vdisplay || m.v.active == req.vdisplay as u32;
        if d.hdisplay != req.hdisplay || !v_matches {
            continue;
        }
        let diff = d.clock_khz.abs_diff(req.clock_khz);
        if (diff as u64) * 200 <= (req.clock_khz.max(1) as u64) {
            if best.map(|(_, b)| diff < b).unwrap_or(true) {
                best = Some((m, diff));
            }
        }
    }
    best.map(|(m, _)| m)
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
    let pid = PortId(port_id);
    let Some(eng) = coordinator::engine_for_port(pid) else {
        return 0;
    };
    let notch = coordinator::get_port(pid)
        .map(|p| p.panel_notch_height())
        .unwrap_or(0);
    let Ok(modes) = eng.iomfb.timing_modes() else {
        return 0;
    };
    let skip_fractional = eng.cfg.skip_fractional_refresh_modes;

    // SAFETY: caller guarantees `out_modes` has space for `max_modes` elements.
    let out_slice = unsafe { core::slice::from_raw_parts_mut(out_modes, max_modes as usize) };
    let mut written = 0usize;
    for m in modes.iter() {
        if written >= out_slice.len() {
            break;
        }
        if !timing_mode_allowed(m, skip_fractional) {
            continue;
        }
        out_slice[written] = timing_mode_to_kms_desc(m, notch);
        written += 1;
    }
    written as c_int
}

/// Connector refresh range hook called by `shim/kms_shim.c`: reports the range
/// in Hz if the port is a built-in panel with a variable refresh mode.
#[no_mangle]
unsafe extern "C" fn appledrm_rs_connector_get_vrr_range(
    port_id: u32,
    min_hz: *mut u32,
    max_hz: *mut u32,
) -> bool {
    if min_hz.is_null() || max_hz.is_null() {
        return false;
    }
    let pid = PortId(port_id);
    if !coordinator::get_port(pid).is_some_and(|p| p.has_fixed_sink()) {
        return false;
    }
    let Some(range) =
        coordinator::engine_for_port(pid).and_then(|e| e.iomfb.advertised_refresh_range())
    else {
        return false;
    };
    let hz = |interval: u64| ((APPLE_FW_CLOCK_HZ + interval / 2) / interval) as u32;
    // SAFETY: both pointers are non-null and writable for the duration of this call.
    unsafe {
        *min_hz = hz(range.maximum);
        *max_hz = hz(range.minimum);
    }
    true
}

/// Returns the longest frame interval in nanoseconds of the port's active mode,
/// or `0` if its refresh rate is fixed.
#[no_mangle]
extern "C" fn appledrm_rs_crtc_vrr_max_interval_ns(port_id: u32) -> u64 {
    coordinator::leased_engine_for_port(PortId(port_id))
        .and_then(|e| e.iomfb.active_refresh_range())
        .map_or(0, |r| {
            r.maximum.saturating_mul(1_000_000_000) / APPLE_FW_CLOCK_HZ
        })
}

/// CRTC `atomic_check` hook validating active mode and planes against `PlaneCaps`.
///
/// Virtual CRTC slots (`0..nr_crtcs`) bind dynamically to any advertised port;
/// `atomic_check` never rejects a compositor's choice of an advertised CRTC.
#[no_mangle]
unsafe extern "C" fn appledrm_rs_crtc_atomic_check(
    crtc_idx: u32,
    port_id: u32,
    mode: *const KmsModeDesc,
    planes: *const KmsPlaneDesc,
    nr_planes: u32,
) -> c_int {
    if crtc_idx >= coordinator::nr_crtcs() {
        return EINVAL.to_errno();
    }

    if !mode.is_null() && port_id != u32::MAX {
        let pid = PortId(port_id);
        if let Some(eng) = coordinator::engine_for_port(pid) {
            if let Ok(modes) = eng.iomfb.timing_modes() {
                if !modes.is_empty() {
                    let notch = coordinator::get_port(pid)
                        .map(|p| p.panel_notch_height())
                        .unwrap_or(0);
                    // SAFETY: `mode` is non-null and valid for the duration of this call.
                    let req = unsafe { &*mode };
                    if match_timing_mode(
                        &modes,
                        req,
                        notch,
                        eng.cfg.skip_fractional_refresh_modes,
                    )
                    .is_none()
                    {
                        return EINVAL.to_errno();
                    }
                }
            }
        }
    }

    if nr_planes == 0 || planes.is_null() {
        return 0;
    }
    let caps = if port_id != u32::MAX {
        coordinator::engine_for_port(PortId(port_id))
            .map(|e| e.cfg.plane_caps)
            .or_else(coordinator::default_plane_caps)
    } else {
        coordinator::default_plane_caps()
    };
    let Some(caps) = caps else {
        return ENODEV.to_errno();
    };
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
    match validate_planes(&caps, &parsed[..count]) {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

/// CRTC `atomic_enable` hook selecting matching timing + color mode, powering
/// output on, and installing the route-scoped `crtc_idx <-> (PortId, DcpEngine)`
/// lease only once `enable_output()` succeeds.
#[no_mangle]
unsafe extern "C" fn appledrm_rs_crtc_enable(
    crtc_idx: u32,
    port_id: u32,
    mode: *const KmsModeDesc,
) -> c_int {
    if mode.is_null() {
        return EINVAL.to_errno();
    }
    // SAFETY: `mode` is non-null and valid for the duration of this call.
    let req = unsafe { &*mode };

    let pid = PortId(port_id);
    let Some(port_lock) = coordinator::port_lock_handle(pid) else {
        return ENODEV.to_errno();
    };
    let _guard = port_lock.lock();

    // Ensure no stale lease survives if this enable fails before `enable_output`.
    let _ = coordinator::revoke_crtc_lease(crtc_idx, pid);

    let Some(port) = coordinator::get_port(pid) else {
        return ENODEV.to_errno();
    };
    let Some(eng) = coordinator::engine_for_port(pid) else {
        return ENODEV.to_errno();
    };
    let notch = port.panel_notch_height();

    if port.has_fixed_sink() {
        // Undo the blanking park: PHY first, then the engine.
        if let Err(e) = port.wake_phy() {
            pr_warn!("appledrm: port {} wake_phy failed: {:?}\n", port_id, e);
        }
        if let Err(e) = eng.wake_and_boot() {
            pr_err!(
                "appledrm: crtc {} port {} wake failed: {:?}\n",
                crtc_idx,
                port_id,
                e
            );
            return e.to_errno();
        }
    }
    // The backlight target has to follow the output power-up.
    port.restage_nits();

    let modes = match eng.iomfb.timing_modes() {
        Ok(m) => m,
        Err(e) => return e.to_errno(),
    };
    let Some(tm) = match_timing_mode(
        &modes,
        req,
        notch,
        eng.cfg.skip_fractional_refresh_modes,
    ) else {
        pr_err!(
            "appledrm: crtc {} port {} requested mode {}x{} ({} kHz) does not match any firmware mode\n",
            crtc_idx,
            port_id,
            req.hdisplay,
            req.vdisplay,
            req.clock_khz
        );
        return EINVAL.to_errno();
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
            "appledrm: crtc {} port {} mode {}x{}@{}Hz timing={} color={} (enc={} depth={} eotf={} range={} col={} boot={:?})\n",
            crtc_idx,
            port_id,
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
        built_in: port.has_fixed_sink(),
        period_nclks: tm.period_nclks(),
    };
    if let Err(e) = eng.enable_output(sel) {
        pr_warn!(
            "appledrm: crtc {} port {} enable_output failed: {:?}\n",
            crtc_idx,
            port_id,
            e
        );
        if !eng.is_usable() {
            return ENODEV.to_errno();
        }
        return e.to_errno();
    }

    // Install the CRTC<->engine lease only after `enable_output()` succeeds,
    // while still holding `PortLock` so a concurrent unplug cannot race it.
    coordinator::bind_crtc_lease(crtc_idx, pid, port, eng.clone());

    let (lead_nclks, period_nclks) = eng.iomfb.timing_params();
    if lead_nclks != 0 || period_nclks != 0 {
        coordinator::notify_engine_timing_params(eng.id, lead_nclks, period_nclks);
    }
    0
}

/// CRTC `atomic_disable` hook revoking the CRTC<->engine lease first, then
/// blanking and powering down the leased display pipe.
#[no_mangle]
extern "C" fn appledrm_rs_crtc_disable(crtc_idx: u32, port_id: u32) {
    let pid = PortId(port_id);
    if let Some(port_lock) = coordinator::port_lock_handle(pid) {
        let _guard = port_lock.lock();
        // Revoke the lease first: if an unplug or crash already tore down this
        // route, the lease is already gone and we will not touch a newly
        // replugged engine.
        if let Some((eng, port)) = coordinator::revoke_crtc_lease(crtc_idx, pid) {
            eng.disable_output();
            if port.has_fixed_sink() && eng.cfg.blank_policy == BlankPolicy::PowerOffAndPark {
                if let Err(e) = eng.park() {
                    pr_warn!(
                        "appledrm: crtc {} port {} park failed: {:?}\n",
                        crtc_idx,
                        port_id,
                        e
                    );
                }
                let _ = port.sleep_phy();
            }
        }
    } else {
        let _ = coordinator::revoke_crtc_lease(crtc_idx, pid);
    }
}

/// CRTC `atomic_flush` hook submitting up to 4 planes + optional CTM + staged
/// panel brightness to firmware. Resolves `(DcpEngine, OutputPort)` exclusively
/// from the leaf spinlock lease without touching `fabric.state`.
#[no_mangle]
unsafe extern "C" fn appledrm_rs_crtc_flush(
    crtc_idx: u32,
    port_id: u32,
    planes: *const KmsPlaneDesc,
    nr_planes: u32,
    vrr: bool,
    ctm_changed: bool,
    ctm9: *const u64,
) -> i64 {
    let pid = PortId(port_id);
    // Lease-only lookup under the leaf spinlock: no fabric mutex per frame, and
    // a revoked/absent lease returns -ENOLINK so KMS retires via vblank timer.
    let Some((eng, port)) = coordinator::lease_for_crtc(crtc_idx, pid) else {
        return ENOLINK.to_errno() as i64;
    };

    if ctm_changed && eng.cfg.supports_ctm {
        let req = if !ctm9.is_null() {
            // SAFETY: `ctm9` points to 9 `u64` DRM CTM entries when non-null.
            let arr: &[u64; 9] = unsafe { &*(ctm9 as *const [u64; 9]) };
            build_ctm_matrix_req(Some(arr))
        } else {
            // CTM property was cleared: restore identity matrix.
            build_ctm_matrix_req(None)
        };
        if let Err(e) = eng.iomfb.set_matrix(&req) {
            pr_warn!(
                "appledrm: crtc {} port {} set_matrix failed: {:?}\n",
                crtc_idx,
                port_id,
                e
            );
            return e.to_errno() as i64;
        }
    }

    let mut sub = SwapSubmission {
        vrr,
        brightness_milli_nits: port.take_pending_milli_nits(),
        max_milli_nits: port.panel_max_milli_nits(),
        ..Default::default()
    };
    let notch = port.panel_notch_height();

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
            pr_warn!(
                "appledrm: crtc {} port {} submit_swap failed: {:?}\n",
                crtc_idx,
                port_id,
                e
            );
            if sub.brightness_milli_nits.is_some() {
                port.restage_nits();
            }
            e.to_errno() as i64
        }
    }
}
