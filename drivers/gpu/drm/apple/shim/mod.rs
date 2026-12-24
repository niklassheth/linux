// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Rust FFI declarations for the thin C consumer shims (`subsys_shim.c` and
//! `kms_shim.c`).

use core::ffi::{c_char, c_int, c_void};

/// Mirror of `struct appledrm_pm_handles`.
#[repr(C)]
#[derive(Copy, Clone)]
pub(crate) struct PmHandles {
    pub(crate) fe_dev: *mut c_void,
    pub(crate) cpu_dev: *mut c_void,
    pub(crate) pmp_dev: *mut c_void,
    pub(crate) shared_pmgr: *mut c_void,
    pub(crate) shared_base: u32,
    pub(crate) shared_mask_bit: u32,
    pub(crate) shared_pwr_bit: u32,
    pub(crate) has_shared_pmgr: bool,
}

impl Default for PmHandles {
    fn default() -> Self {
        Self {
            fe_dev: core::ptr::null_mut(),
            cpu_dev: core::ptr::null_mut(),
            pmp_dev: core::ptr::null_mut(),
            shared_pmgr: core::ptr::null_mut(),
            shared_base: 0,
            shared_mask_bit: 0,
            shared_pwr_bit: 0,
            has_shared_pmgr: false,
        }
    }
}

/// Maximum CRTCs supported by `kms_shim.c`.
pub(crate) const MAX_CRTCS: usize = 8;
/// Maximum output ports supported by `kms_shim.c`.
pub(crate) const MAX_PORTS: usize = 8;

/// Mirror of `struct appledrm_kms_plane_desc`.
#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(crate) struct KmsPlaneDesc {
    pub(crate) plane_idx: u8,
    pub(crate) num_planes: u8,
    pub(crate) full_range: u8,
    pub(crate) ycbcr_encoding: u8,
    pub(crate) blend_mode: u8,
    pub(crate) _pad: [u8; 3],
    pub(crate) drm_format: u32,
    pub(crate) modifier: u64,
    pub(crate) fb_width: u32,
    pub(crate) fb_height: u32,
    pub(crate) src_x: u32,
    pub(crate) src_y: u32,
    pub(crate) src_w: u32,
    pub(crate) src_h: u32,
    pub(crate) dst_x: u32,
    pub(crate) dst_y: u32,
    pub(crate) dst_w: u32,
    pub(crate) dst_h: u32,
    pub(crate) pitches: [u32; 3],
    pub(crate) offsets: [u32; 3],
    pub(crate) iovas: [u64; 3],
    pub(crate) buf_size: u32,
}

/// Mirror of `struct appledrm_kms_mode_desc`.
#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(crate) struct KmsModeDesc {
    pub(crate) clock_khz: u32,
    pub(crate) hdisplay: u16,
    pub(crate) hsync_start: u16,
    pub(crate) hsync_end: u16,
    pub(crate) htotal: u16,
    pub(crate) vdisplay: u16,
    pub(crate) vsync_start: u16,
    pub(crate) vsync_end: u16,
    pub(crate) vtotal: u16,
    pub(crate) timing_mode_id: u32,
    pub(crate) is_preferred: u8,
    pub(crate) _pad: [u8; 3],
}

/// Mirror of `struct appledrm_kms_port_info`.
#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(crate) struct KmsPortInfo {
    pub(crate) port_id: u32,
    pub(crate) connector_type: u32,
    pub(crate) possible_crtcs: u32,
    pub(crate) width_mm: u32,
    pub(crate) height_mm: u32,
}

/// Mirror of `struct appledrm_kms_topology`.
#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(crate) struct KmsTopology {
    pub(crate) nr_crtcs: u32,
    pub(crate) planes_per_crtc: u32,
    pub(crate) nr_ports: u32,
    pub(crate) ports: [KmsPortInfo; MAX_PORTS],
}

pub(crate) type TypecCallback = unsafe extern "C" fn(ctx: *mut c_void, hpd: bool, irq: bool, dp_mode: u32);
pub(crate) type HpdCallback = unsafe extern "C" fn(ctx: *mut c_void, connected: bool);
pub(crate) type BlSetCallback = unsafe extern "C" fn(ctx: *mut c_void, level: u32) -> c_int;
pub(crate) type BlGetCallback = unsafe extern "C" fn(ctx: *mut c_void) -> u32;
pub(crate) type BlFlushCallback = unsafe extern "C" fn(ctx: *mut c_void) -> c_int;

pub(crate) type BicsCopyCb =
    unsafe extern "C" fn(user_ctx: *mut c_void, src: *const u8, len: usize) -> c_int;

/// Mirror of `struct appledrm_bics_ops`.
#[repr(C)]
pub(crate) struct BicsOps {
    pub(crate) cmd: unsafe extern "C" fn(
        ctx: *mut c_void,
        cmd: u32,
        argc: u32,
        args: *const u64,
        status_out: *mut u32,
    ) -> c_int,
    pub(crate) upload_inline: unsafe extern "C" fn(
        ctx: *mut c_void,
        block_id: u32,
        sub: u32,
        pcnt: u32,
        params: *const u64,
        data: *const u8,
        len: usize,
        status_out: *mut u32,
    ) -> c_int,
    pub(crate) upload_tbics: unsafe extern "C" fn(
        ctx: *mut c_void,
        block_id: u32,
        data: *const u8,
        len: usize,
        status_out: *mut u32,
    ) -> c_int,
    pub(crate) upload_chunk: unsafe extern "C" fn(
        ctx: *mut c_void,
        block_id: u32,
        sub: u32,
        chunk_idx: u64,
        scale_x: u64,
        scale_y: u64,
        total_nwords: u32,
        chunk_data: *const u8,
        chunk_len: usize,
        status_out: *mut u32,
    ) -> c_int,
    pub(crate) get_block: unsafe extern "C" fn(
        ctx: *mut c_void,
        block_id: u32,
        sub: u32,
        pcnt: u32,
        params: *const u64,
        req_len: u32,
        out_buf: *mut u8,
        out_cap: usize,
        out_len: *mut usize,
        status_out: *mut u32,
    ) -> c_int,
    pub(crate) fetch_machine: unsafe extern "C" fn(
        ctx: *mut c_void,
        block_id: u32,
        sub: u32,
        pcnt: u32,
        params: *const u64,
        req_len: u32,
        out_buf: *mut u8,
        out_cap: usize,
        out_len: *mut usize,
        status_out: *mut u32,
    ) -> c_int,
    pub(crate) query_dma_size:
        unsafe extern "C" fn(ctx: *mut c_void, block_id: u32, size_out: *mut u64) -> c_int,
    pub(crate) dma_read: unsafe extern "C" fn(
        ctx: *mut c_void,
        block_id: u32,
        copy_cb: BicsCopyCb,
        user_ctx: *mut c_void,
        len_out: *mut u64,
    ) -> c_int,
    pub(crate) read_tbics: unsafe extern "C" fn(
        ctx: *mut c_void,
        block_id: u32,
        out_buf: *mut u8,
        len: usize,
        status_out: *mut u32,
    ) -> c_int,
    pub(crate) set_serial:
        unsafe extern "C" fn(ctx: *mut c_void, serial: *const u8, len: usize) -> c_int,
}

pub(crate) const MAX_OF_ROUTES: usize = 8;

/// Mirror of `enum appledrm_of_port_kind`.
pub(crate) const OF_PORT_EDP_PANEL: u32 = 0;
pub(crate) const OF_PORT_FIXED_HDMI: u32 = 1;
pub(crate) const OF_PORT_TYPEC_DP: u32 = 2;

/// Mirror of `struct appledrm_of_route`.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct OfRoute {
    pub(crate) engine_np: *mut c_void,
    pub(crate) ufp_index: u32,
}

impl Default for OfRoute {
    fn default() -> Self {
        Self {
            engine_np: core::ptr::null_mut(),
            ufp_index: 0,
        }
    }
}

/// Mirror of `struct appledrm_of_port`.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct OfPort {
    pub(crate) kind: u32,
    pub(crate) dptx_atc: u8,
    pub(crate) standalone_dptx_phy: bool,
    pub(crate) is_oled_hint: bool,
    pub(crate) phy_owner_np: *mut c_void,
    pub(crate) xbar_np: *mut c_void,
    pub(crate) sink_np: *mut c_void,
    pub(crate) num_routes: u32,
    pub(crate) routes: [OfRoute; MAX_OF_ROUTES],
}

impl Default for OfPort {
    fn default() -> Self {
        Self {
            kind: 0,
            dptx_atc: 0,
            standalone_dptx_phy: false,
            is_oled_hint: false,
            phy_owner_np: core::ptr::null_mut(),
            xbar_np: core::ptr::null_mut(),
            sink_np: core::ptr::null_mut(),
            num_routes: 0,
            routes: [OfRoute::default(); MAX_OF_ROUTES],
        }
    }
}

extern "C" {
    pub(crate) fn appledrm_subsys_dma_alloc(dev: *mut c_void, size: usize, dva_out: *mut u64) -> *mut u8;
    pub(crate) fn appledrm_subsys_dma_free(dev: *mut c_void, size: usize, cpu_ptr: *mut u8, dva: u64);
    pub(crate) fn appledrm_subsys_rtkit_map_iova(dev: *mut c_void, iova: u64, size: usize) -> *mut u8;
    pub(crate) fn appledrm_subsys_rtkit_unmap_iova(cpu_ptr: *mut u8);
    pub(crate) fn appledrm_subsys_get_piodma_dev(dev: *mut c_void) -> *mut c_void;
    pub(crate) fn appledrm_subsys_piodma_map(
        piodma_dev: *mut c_void,
        dcp_dev: *mut c_void,
        cpu_ptr: *mut u8,
        dva: u64,
        size: usize,
        iova_out: *mut u64,
        mapped_out: *mut bool,
    ) -> c_int;
    pub(crate) fn appledrm_subsys_piodma_unmap(
        piodma_dev: *mut c_void,
        dcp_dev: *mut c_void,
        iova: u64,
        size: usize,
    );

    pub(crate) fn appledrm_subsys_mapping_context_init(dev: *mut c_void) -> c_int;
    pub(crate) fn appledrm_subsys_pm_attach(
        dev: *mut c_void,
        piodma_dev: *mut c_void,
        out: *mut PmHandles,
    ) -> c_int;
    pub(crate) fn appledrm_subsys_pm_power(pd_dev: *mut c_void, on: bool) -> c_int;
    pub(crate) fn appledrm_subsys_pmp_set(pmp_dev: *mut c_void, active: bool) -> c_int;
    pub(crate) fn appledrm_subsys_shared_pmgr_set(pm: *const PmHandles, active: bool) -> c_int;
    pub(crate) fn appledrm_subsys_shared_pmgr_read(
        pm: *const PmHandles,
        c028_out: *mut u32,
        r4000_out: *mut u32,
        r9c14_out: *mut u32,
        c020_out: *mut u32,
        c024_out: *mut u32,
    ) -> c_int;
    pub(crate) fn appledrm_subsys_dart_retained_streams(
        dcp_dev: *mut c_void,
        piodma_dev: *mut c_void,
        enable: bool,
    ) -> c_int;
    pub(crate) fn appledrm_subsys_dev_rpm_power(dev: *mut c_void, on: bool) -> c_int;

    pub(crate) fn appledrm_subsys_count_available_of(
        matches: *const kernel::bindings::of_device_id,
    ) -> u32;
    pub(crate) fn appledrm_subsys_dev_of_node(dev: *mut c_void) -> *mut c_void;
    pub(crate) fn appledrm_subsys_of_engine_has_oled_panel(dev: *mut c_void) -> bool;
    pub(crate) fn appledrm_subsys_discover_ports(
        engine_nps: *const *mut c_void,
        num_engines: u32,
        out: *mut OfPort,
        max_ports: u32,
    ) -> u32;
    pub(crate) fn appledrm_subsys_of_read_u32(
        np: *mut c_void,
        prop: *const c_char,
        out: *mut u32,
    ) -> c_int;
    pub(crate) fn appledrm_subsys_of_read_prop(
        dev: *mut c_void,
        name: *const c_char,
        out_buf: *mut u8,
        max_len: usize,
    ) -> c_int;
    pub(crate) fn appledrm_subsys_of_get_bw_scratch(
        dev: *mut c_void,
        res_start_out: *mut u64,
        res_size_out: *mut u64,
        disp_idx_out: *mut u32,
        offset_out: *mut u32,
    ) -> c_int;
    pub(crate) fn appledrm_subsys_of_get_bw_doorbell(
        dev: *mut c_void,
        res_start_out: *mut u64,
        res_size_out: *mut u64,
        disp_idx_out: *mut u32,
    ) -> c_int;
    pub(crate) fn appledrm_subsys_cntvct() -> u64;
    pub(crate) fn appledrm_subsys_fw_clock_snapshot(
        ktime_ns_out: *mut u64,
        fw_ticks_out: *mut u64,
    );

    pub(crate) fn appledrm_subsys_of_phy_get(
        dev: *mut c_void,
        np: *mut c_void,
        name: *const c_char,
        optional: bool,
        out: *mut *mut c_void,
    ) -> c_int;
    pub(crate) fn appledrm_subsys_phy_power(phy: *mut c_void, on: bool) -> c_int;
    pub(crate) fn appledrm_subsys_phy_set_mode(phy: *mut c_void, dp_mode: bool, submode: c_int) -> c_int;
    pub(crate) fn appledrm_subsys_phy_dp_configure(
        phy: *mut c_void,
        link_rate_mbps: u32,
        lanes: u32,
        set_rate: bool,
        set_lanes: bool,
    ) -> c_int;
    pub(crate) fn appledrm_subsys_phy_dp_caps(
        phy: *mut c_void,
        max_rate_mbps: *mut u32,
        max_lanes: *mut u32,
    ) -> c_int;

    pub(crate) fn appledrm_subsys_of_mux_get(
        dev: *mut c_void,
        xbar_np: *mut c_void,
        out: *mut *mut c_void,
    ) -> c_int;
    pub(crate) fn appledrm_subsys_mux_select(mux: *mut c_void, state: u32) -> c_int;
    pub(crate) fn appledrm_subsys_mux_deselect(mux: *mut c_void);

    pub(crate) fn appledrm_subsys_of_gpio_get_optional(
        dev: *mut c_void,
        np: *mut c_void,
        con_id: *const c_char,
        output: bool,
        init_high: bool,
        out: *mut *mut c_void,
    ) -> c_int;
    pub(crate) fn appledrm_subsys_of_regulator_enable_optional(
        dev: *mut c_void,
        np: *mut c_void,
        supply: *const c_char,
        enabled_out: *mut bool,
    ) -> c_int;
    pub(crate) fn appledrm_subsys_gpio_get_val(desc: *mut c_void) -> c_int;
    pub(crate) fn appledrm_subsys_gpio_set_val(desc: *mut c_void, high: bool);
    pub(crate) fn appledrm_subsys_gpio_request_irq(
        dev: *mut c_void,
        desc: *mut c_void,
        cb: HpdCallback,
        ctx: *mut c_void,
        initial_delay_ms: u32,
    ) -> c_int;

    pub(crate) fn appledrm_subsys_of_typec_mux_register(
        dev: *mut c_void,
        fwnode_np: *mut c_void,
        cb: TypecCallback,
        ctx: *mut c_void,
    ) -> *mut c_void;
    pub(crate) fn appledrm_subsys_typec_mux_unregister(mux: *mut c_void);

    pub(crate) fn appledrm_subsys_backlight_register(
        dev: *mut c_void,
        name: *const c_char,
        max_brightness: u32,
        initial_brightness: u32,
        set_cb: BlSetCallback,
        get_cb: BlGetCallback,
        flush_cb: BlFlushCallback,
        ctx: *mut c_void,
    ) -> *mut c_void;
    pub(crate) fn appledrm_subsys_backlight_unregister(bd: *mut c_void);

    pub(crate) fn appledrm_kms_register(
        parent: *mut c_void,
        topo: *const KmsTopology,
        out: *mut *mut c_void,
    ) -> c_int;
    pub(crate) fn appledrm_kms_client_setup(kms: *mut c_void);
    pub(crate) fn appledrm_kms_get(kms: *mut c_void);
    pub(crate) fn appledrm_kms_put(kms: *mut c_void);
    pub(crate) fn appledrm_kms_unregister(kms: *mut c_void);
    pub(crate) fn appledrm_kms_hotplug_event(kms: *mut c_void, port_id: u32);
    pub(crate) fn appledrm_kms_vrr_caps_changed(kms: *mut c_void);
    pub(crate) fn appledrm_kms_update_timing(
        kms: *mut c_void,
        crtc_idx: u32,
        lead_nclks: u64,
        period_nclks: u64,
    );
    pub(crate) fn appledrm_kms_trace_swap_submit(
        kms: *mut c_void,
        crtc_idx: u32,
        swap_id: u32,
        start_ticks: u64,
        submit_ticks: u64,
        ack_ticks: u64,
    );
    pub(crate) fn appledrm_kms_deliver_vblank(
        kms: *mut c_void,
        crtc_idx: u32,
        swap_id: u32,
        present_ktime_ns: u64,
        from_hw_ts: bool,
        counter_ticks: u64,
        clock0_ticks: u64,
        clock2_ticks: u64,
    );
    pub(crate) fn appledrm_kms_crtc_abort_flip(kms: *mut c_void, crtc_idx: u32);
    pub(crate) fn appledrm_kms_commit_crtc(kms: *mut c_void, crtc_idx: u32) -> c_int;
    pub(crate) fn appledrm_kms_suspend(kms: *mut c_void) -> c_int;
    pub(crate) fn appledrm_kms_resume(kms: *mut c_void) -> c_int;

    #[cfg(CONFIG_DRM_APPLE_AUDIO)]
    pub(crate) fn appledrm_audio_register() -> c_int;
    #[cfg(CONFIG_DRM_APPLE_AUDIO)]
    pub(crate) fn appledrm_audio_unregister();
    #[cfg(CONFIG_DRM_APPLE_AUDIO)]
    pub(crate) fn appledrm_audio_notify_plug(dcp_of_node: *const c_void, connected: bool);

    pub(crate) fn appledrm_bics_register(ctx: *mut c_void, ops: *const BicsOps) -> *mut c_void;
    pub(crate) fn appledrm_bics_unregister(bdev: *mut c_void);

    pub(crate) fn appledrm_neo_pmgr_order_init(dcp_dev: *mut c_void) -> c_int;
    pub(crate) fn appledrm_neo_display_transport_init(dcp_dev: *mut c_void) -> c_int;
}

/// FFI helper for `shim/neo_display_host.c` encoding protected second-host
/// queue-publish words via `kernel::soc::apple::second_host`.
#[no_mangle]
pub(crate) unsafe extern "C" fn appledrm_rs_second_host_encode_queue(
    is_rx: bool,
    dva: u64,
    vm_base: u64,
    word_out: *mut u64,
) -> c_int {
    use kernel::soc::apple::second_host::{ProtectedMessage, QueuePublishKind};

    if word_out.is_null() {
        return -22;
    }
    let kind = if is_rx {
        QueuePublishKind::Rx
    } else {
        QueuePublishKind::Tx
    };
    match ProtectedMessage::encode_queue_publish(kind, dva, vm_base) {
        Ok(word) => {
            // SAFETY: `word_out` is non-null and valid for a `u64` write.
            unsafe { *word_out = word };
            0
        }
        Err(e) => e.to_errno(),
    }
}
