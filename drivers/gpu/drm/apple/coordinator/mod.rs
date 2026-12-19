// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer 3: [`DisplayFabric`] coordinator binding floating [`DcpEngine`]s,
//! physical [`OutputPort`]s, and the [`DisplayXbar`] crossbar into a single
//! DRM KMS card.
//!
//! Satisfies all five core rewrite goals:
//! 1. **Engine / Port / Crossbar decoupling** — engines & ports register
//!    independently and are paired dynamically on hotplug.
//! 2. **Dynamic `dcpext` pool** — idle engines stay parked (`ColdOff`/`Parked`)
//!    until a port asserts HPD and `DisplayXbar::claim_route` selects one.
//! 3. **Headless boot without `/vram`** — DRM card registers cleanly with zero
//!    connected displays and no mandatory `/reserved-memory/framebuffer`.
//! 4. **Clean multi-platform drivers** — `DisplayPortDriver` (Layer-2 ports)
//!    and `DisplayFabricDriver` (`apple,display-subsystem`) register cleanly
//!    alongside `DcpEngineDriver` in one `appledrm.ko` module.

use core::ffi::c_void;
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

use kernel::{
    c_str,
    device::Core,
    of,
    platform,
    prelude::*,
    sync::{Arc, Mutex},
};

use crate::engine::DcpEngine;
use crate::kms;
use crate::port::{
    edp::EdpPanelPort, hdmi::FixedHdmiPort, typec_dp::TypecDpPort, OutputPort, PortId, PortKind,
};
use crate::shim::{self, KmsPortInfo, KmsTopology, MAX_PORTS};
use crate::transport::dptx::DptxPhyOps;
use crate::xbar::{DisplayXbar, EngineId, XbarEdge};

static NEXT_ENGINE_ID: AtomicU32 = AtomicU32::new(0);
static NEXT_PORT_ID: AtomicU32 = AtomicU32::new(0);

/// Allocates the next monotonic [`EngineId`] (maps 1:1 to DRM CRTC index).
pub fn alloc_engine_id() -> EngineId {
    EngineId(NEXT_ENGINE_ID.fetch_add(1, Ordering::Relaxed))
}

/// Allocates the next monotonic [`PortId`] (maps 1:1 to DRM connector index).
pub fn alloc_port_id() -> PortId {
    PortId(NEXT_PORT_ID.fetch_add(1, Ordering::Relaxed))
}

struct RegisteredPort {
    port: Arc<dyn OutputPort>,
    phy: Option<Arc<dyn DptxPhyOps>>,
}

/// Global display fabric state protected by [`FABRIC_LOCK`].
struct FabricState {
    engines: KVec<Arc<DcpEngine>>,
    ports: KVec<RegisteredPort>,
    xbar: Option<Arc<DisplayXbar>>,
    kms_handle: *mut c_void,
    parent_dev: *mut c_void,
}

// SAFETY: `kms_handle` and `parent_dev` are synchronized under `FABRIC`.
unsafe impl Send for FabricState {}

/// Singleton coordinator handle initialized at module load.
#[pin_data]
pub struct DisplayFabric {
    #[pin]
    state: Mutex<FabricState>,
}

static GLOBAL_FABRIC: AtomicPtr<DisplayFabric> = AtomicPtr::new(core::ptr::null_mut());

/// Initializes the global [`DisplayFabric`] singleton during `appledrm` module init.
pub fn init_fabric() -> Result<()> {
    let xbar = DisplayXbar::new()?;
    let fabric = Arc::pin_init(
        try_pin_init!(DisplayFabric {
            state <- kernel::new_mutex!(
                FabricState {
                    engines: KVec::new(),
                    ports: KVec::new(),
                    xbar: Some(xbar),
                    kms_handle: core::ptr::null_mut(),
                    parent_dev: core::ptr::null_mut(),
                },
                "dcp_fabric"
            ),
        }),
        GFP_KERNEL,
    )?;
    let raw = Arc::into_raw(fabric) as *mut DisplayFabric;
    GLOBAL_FABRIC.store(raw, Ordering::Release);
    Ok(())
}

/// Tears down the global [`DisplayFabric`] singleton during module exit.
pub fn exit_fabric() {
    let raw = GLOBAL_FABRIC.swap(core::ptr::null_mut(), Ordering::AcqRel);
    if !raw.is_null() {
        // SAFETY: `raw` was produced once by `Arc::into_raw` in `init_fabric`.
        let fabric = unsafe { Arc::from_raw(raw) };
        let mut st = fabric.state.lock();
        if !st.kms_handle.is_null() {
            // SAFETY: unregisters our DRM KMS card once.
            unsafe { shim::appledrm_kms_unregister(st.kms_handle) };
            st.kms_handle = core::ptr::null_mut();
        }
        st.engines.clear();
        st.ports.clear();
    }
}

fn fabric() -> Option<Arc<DisplayFabric>> {
    let raw = GLOBAL_FABRIC.load(Ordering::Acquire);
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` remains valid until `exit_fabric()` runs after all drivers
    // have unregistered; increment refcount before returning an owned `Arc`.
    unsafe {
        let tmp = Arc::from_raw(raw);
        let cloned = tmp.clone();
        let _ = Arc::into_raw(tmp);
        Some(cloned)
    }
}

/// Registers a Layer-1 [`DcpEngine`] with the global fabric.
pub fn register_engine(engine: Arc<DcpEngine>) -> Result<()> {
    let Some(f) = fabric() else {
        return Err(ENODEV);
    };
    let mut st = f.state.lock();
    let eid = engine.id;
    st.engines.push(engine, GFP_KERNEL)?;

    // Wire crossbar edges to all already-registered ports (Stage 1 full mesh for
    // external engines, 1:1 for panel engines; OF-graph overrides in Stage 2).
    if let Some(xbar) = st.xbar.as_ref().cloned() {
        for p in st.ports.iter() {
            let _ = xbar.add_edge(XbarEdge {
                engine: eid,
                port: p.port.id(),
                ufp_index: eid.0,
            });
        }
    }
    drop(st);
    try_bind_kms();
    Ok(())
}

/// Unregisters a Layer-1 [`DcpEngine`] on driver remove.
pub fn unregister_engine(id: EngineId) {
    if let Some(f) = fabric() {
        let mut st = f.state.lock();
        if let Some(idx) = st.engines.iter().position(|e| e.id == id) {
            let _ = st.engines.swap_remove(idx);
        }
    }
}

/// Registers a Layer-2 physical [`OutputPort`] with the global fabric.
pub fn register_port(
    port: Arc<dyn OutputPort>,
    phy: Option<Arc<dyn DptxPhyOps>>,
) -> Result<()> {
    let Some(f) = fabric() else {
        return Err(ENODEV);
    };
    let mut st = f.state.lock();
    let pid = port.id();
    st.ports.push(RegisteredPort { port, phy }, GFP_KERNEL)?;

    if let Some(xbar) = st.xbar.as_ref().cloned() {
        for e in st.engines.iter() {
            let _ = xbar.add_edge(XbarEdge {
                engine: e.id,
                port: pid,
                ufp_index: e.id.0,
            });
        }
    }
    drop(st);
    try_bind_kms();
    Ok(())
}

/// Unregisters a Layer-2 physical [`OutputPort`].
pub fn unregister_port(id: PortId) {
    if let Some(f) = fabric() {
        let mut st = f.state.lock();
        if let Some(xbar) = st.xbar.as_ref() {
            let _ = xbar.release_route(id);
        }
        if let Some(idx) = st.ports.iter().position(|p| p.port.id() == id) {
            let _ = st.ports.swap_remove(idx);
        }
    }
}

/// Looks up a registered [`DcpEngine`] by its CRTC index / [`EngineId`].
pub fn get_engine(id: EngineId) -> Option<Arc<DcpEngine>> {
    let f = fabric()?;
    let st = f.state.lock();
    st.engines.iter().find(|e| e.id == id).cloned()
}

/// Looks up a registered [`OutputPort`] by its [`PortId`].
pub fn get_port(id: PortId) -> Option<Arc<dyn OutputPort>> {
    let f = fabric()?;
    let st = f.state.lock();
    st.ports
        .iter()
        .find(|p| p.port.id() == id)
        .map(|p| p.port.clone())
}

/// Looks up the engine currently routed to `port_id`, if any.
pub fn engine_for_port(port_id: PortId) -> Option<Arc<DcpEngine>> {
    let f = fabric()?;
    let st = f.state.lock();
    let eid = st.xbar.as_ref()?.engine_for_port(port_id)?;
    st.engines.iter().find(|e| e.id == eid).cloned()
}

/// Handles a live hotplug or HPD-IRQ event reported by a Layer-2 physical port.
pub fn notify_port_event(port_id: PortId, hpd: bool, irq: bool, _dp_mode: u32) {
    let Some(f) = fabric() else {
        return;
    };
    let (port, phy, xbar, kms_handle, preferred_engine) = {
        let st = f.state.lock();
        let rp = st.ports.iter().find(|p| p.port.id() == port_id);
        let port = rp.map(|p| p.port.clone());
        let phy = rp.and_then(|p| p.phy.clone());
        let pref = st
            .engines
            .iter()
            .find(|e| e.was_iboot_active())
            .map(|e| e.id);
        (port, phy, st.xbar.clone(), st.kms_handle, pref)
    };
    let (Some(port), Some(xbar)) = (port, xbar) else {
        return;
    };

    if hpd {
        if let Ok(route) = xbar.claim_route(port_id, preferred_engine) {
            let _ = port.select_xbar_mux(route.ufp_index);
            let _ = port.wake_phy();
            if let Some(eng) = get_engine(route.engine) {
                if let Err(e) = eng.wake_and_boot_with_phy(phy) {
                    pr_err!(
                        "appledrm: engine {} wake_and_boot_with_phy failed: {:?}\n",
                        route.engine.0,
                        e
                    );
                }
                if irq {
                    if let (Some(dptx), Some(ep)) = (
                        eng.dptx.as_ref(),
                        eng.afk_endpoint(eng.cfg.dptx_endpoint),
                    ) {
                        let _ = dptx.hpd_irq(ep);
                    }
                }
            }
        }
    } else if let Some(old_route) = xbar.release_route(port_id) {
        if let Some(eng) = get_engine(old_route.engine) {
            eng.disable_output();
            eng.detach_dptx_phy();
            eng.iomfb.mark_disconnected();
        }
        let _ = port.sleep_phy();
    }

    if !kms_handle.is_null() {
        // SAFETY: notifies DRM userspace of connector status change.
        unsafe { shim::appledrm_kms_hotplug_event(kms_handle) };
    }
}

/// Handles a firmware-side hotplug notification (`D575`) from a [`DcpEngine`].
pub fn notify_engine_hotplug(engine_id: EngineId, connected: bool) {
    pr_info!(
        "appledrm: engine {} IOMFB hotplug connected={}\n",
        engine_id.0,
        connected
    );
    let Some(f) = fabric() else {
        return;
    };
    let kms_handle = f.state.lock().kms_handle;
    if !kms_handle.is_null() {
        // SAFETY: triggers DRM hotplug uevent.
        unsafe { shim::appledrm_kms_hotplug_event(kms_handle) };
    }
}

/// Handles a hardware swap completion (`D590`/`D594`) carrying a 24 MHz `CNTVCT`
/// timestamp, converting it directly to `ktime_ns` and delivering DRM vblank +
/// page-flip completion with zero software vblank grid.
pub fn notify_engine_swap_complete(engine_id: EngineId, _swap_id: u32, hw_ts_ticks: u64) {
    let Some(f) = fabric() else {
        return;
    };
    let kms_handle = f.state.lock().kms_handle;
    if kms_handle.is_null() {
        return;
    }
    let hw_ktime_ns = kms::cntvct_to_ktime_ns(hw_ts_ticks);
    // SAFETY: delivers vblank + pending flip event to DRM CRTC `engine_id.0`.
    unsafe { shim::appledrm_kms_deliver_vblank(kms_handle, engine_id.0, hw_ktime_ns) };
}

/// Registers the DRM KMS card once `apple,display-subsystem` and at least one
/// `DcpEngine` have probed (succeeds even with zero connected displays!).
fn try_bind_kms() {
    let Some(f) = fabric() else {
        return;
    };
    let (parent_dev, topo, initial_hpd_ports) = {
        let st = f.state.lock();
        if !st.kms_handle.is_null() || st.parent_dev.is_null() || st.engines.is_empty() {
            return;
        }

        let mut topo = KmsTopology::default();
        topo.nr_crtcs = st.engines.len().min(shim::MAX_CRTCS) as u32;
        topo.planes_per_crtc = st
            .engines
            .first()
            .map(|e| e.cfg.plane_caps.max_planes as u32)
            .unwrap_or(4);

        let xbar = st.xbar.as_ref();
        let nports = st.ports.len().min(MAX_PORTS);
        topo.nr_ports = nports as u32;
        let mut initial_hpd_ports = KVec::new();
        for i in 0..nports {
            let p = &st.ports[i].port;
            let (w_mm, h_mm) = p.panel_size_mm().unwrap_or((0, 0));
            topo.ports[i] = KmsPortInfo {
                port_id: p.id().0,
                connector_type: p.connector_type() as u32,
                possible_crtcs: xbar.map(|x| x.possible_engines_mask(p.id())).unwrap_or(0),
                width_mm: w_mm,
                height_mm: h_mm,
            };
            if p.link_state().hpd {
                let _ = initial_hpd_ports.push(p.id(), GFP_KERNEL);
            }
        }
        (st.parent_dev, topo, initial_hpd_ports)
    };

    // Call `appledrm_kms_register` OUTSIDE `f.state` lock because `drm_client_setup`
    // immediately invokes `connector_detect` / `get_modes` callbacks into Rust.
    // SAFETY: `parent_dev` is the bound `apple,display-subsystem` platform device.
    let handle = unsafe { shim::appledrm_kms_register(parent_dev, &topo) };
    // Linux `IS_ERR_OR_NULL`: error pointers occupy `[usize::MAX - 4095, usize::MAX]`.
    if !handle.is_null() && (handle as usize) < (usize::MAX - 4095) {
        {
            let mut st = f.state.lock();
            st.kms_handle = handle;
        }
        pr_info!(
            "appledrm: registered Rust DCP DRM card ({} CRTCs, {} ports, headless-ready)\n",
            topo.nr_crtcs,
            topo.nr_ports
        );
    } else {
        pr_err!("appledrm: appledrm_kms_register failed: {:p}\n", handle);
    }

    for pid in initial_hpd_ports.iter() {
        notify_port_event(*pid, true, false, 0);
    }
}

// =========================================================================
// Layer-2 Platform Driver (`DisplayPortDriver`) for HDMI / Type-C DP / eDP
// =========================================================================

kernel::of_device_table!(
    DISPLAY_PORT_OF_TABLE,
    <DisplayPortDriver as platform::Driver>::IdInfo,
    [
        (of::DeviceId::new(c_str!("apple,display-port-hdmi")), PortKind::FixedHdmi),
        (of::DeviceId::new(c_str!("apple,display-port-typec")), PortKind::TypecDp),
        (of::DeviceId::new(c_str!("apple,display-port-edp")), PortKind::EdpPanel),
        (of::DeviceId::new(c_str!("apple,display-port-oled")), PortKind::EdpPanel),
    ]
);

/// Platform driver probing decoupled Layer-2 physical output port DT nodes.
pub struct DisplayPortDriver {
    port_id: PortId,
}

unsafe impl Send for DisplayPortDriver {}

impl platform::Driver for DisplayPortDriver {
    type IdInfo = PortKind;
    type Data<'bound> = DisplayPortDriver;

    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&DISPLAY_PORT_OF_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<Self::Data<'bound>, Error> + 'bound {
        let kind = *info.ok_or(ENODEV)?;
        let dev_raw = pdev.as_ref().as_raw().cast::<c_void>();
        let port_id = alloc_port_id();

        let mut dptx_phy_buf = [0u8; 4];
        // SAFETY: reads optional `apple,dptx-phy` property from port DT node.
        let dptx_atc = if unsafe {
            shim::appledrm_subsys_of_read_prop(
                dev_raw,
                c"apple,dptx-phy".as_char_ptr(),
                dptx_phy_buf.as_mut_ptr(),
                4,
            )
        } == 4
        {
            u32::from_be_bytes(dptx_phy_buf) as u8
        } else {
            port_id.0 as u8
        };

        let (port, phy): (Arc<dyn OutputPort>, Option<Arc<dyn DptxPhyOps>>) = match kind {
            PortKind::FixedHdmi => {
                let p = FixedHdmiPort::from_device(port_id, dev_raw, (0, dptx_atc))?;
                let phy: Arc<dyn DptxPhyOps> = p.clone();
                (p, Some(phy))
            }
            PortKind::TypecDp => {
                let p = TypecDpPort::from_device(port_id, dev_raw, (0, dptx_atc))?;
                let phy: Arc<dyn DptxPhyOps> = p.clone();
                (p, Some(phy))
            }
            PortKind::EdpPanel | PortKind::Usb4DpIn => {
                (EdpPanelPort::new(port_id, dev_raw, 0, 0, 0, 500, false)?, None)
            }
        };

        pr_info!(
            "appledrm: probed Layer-2 port {} ({}, kind={:?})\n",
            port_id.0,
            port.name(),
            kind
        );
        register_port(port, phy)?;
        Ok(DisplayPortDriver { port_id })
    }
}

impl Drop for DisplayPortDriver {
    fn drop(&mut self) {
        unregister_port(self.port_id);
    }
}

// =========================================================================
// Layer-3 Top-level DRM Subsystem Driver (`apple,display-subsystem`)
// =========================================================================

kernel::of_device_table!(
    DISPLAY_FABRIC_OF_TABLE,
    <DisplayFabricDriver as platform::Driver>::IdInfo,
    [
        (of::DeviceId::new(c_str!("apple,display-subsystem")), ()),
        (of::DeviceId::new(c_str!("apple,t8132-display-subsystem")), ()),
        (of::DeviceId::new(c_str!("apple,t6040-display-subsystem")), ()),
        (of::DeviceId::new(c_str!("apple,t6041-display-subsystem")), ()),
        (of::DeviceId::new(c_str!("apple,t8142-display-subsystem")), ()),
        (of::DeviceId::new(c_str!("apple,t6050-display-subsystem")), ()),
    ]
);

/// Top-level DRM card driver binding the [`DisplayFabric`] to DRM KMS.
pub struct DisplayFabricDriver;

unsafe impl Send for DisplayFabricDriver {}

impl platform::Driver for DisplayFabricDriver {
    type IdInfo = ();
    type Data<'bound> = DisplayFabricDriver;

    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&DISPLAY_FABRIC_OF_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<Self::Data<'bound>, Error> + 'bound {
        let mut expected_engines = 0u32;
        let mut expected_ports = 0u32;
        // SAFETY: counts available DT engine and port nodes.
        unsafe {
            shim::appledrm_subsys_expected_counts(&mut expected_engines, &mut expected_ports);
        }
        if let Some(f) = fabric() {
            let st = f.state.lock();
            if (st.engines.len() as u32) < expected_engines
                || (st.ports.len() as u32) < expected_ports
            {
                return Err(EPROBE_DEFER);
            }
        }
        let dev_raw = pdev.as_ref().as_raw().cast::<c_void>();
        if let Some(f) = fabric() {
            f.state.lock().parent_dev = dev_raw;
        }
        try_bind_kms();
        Ok(DisplayFabricDriver)
    }
}

impl Drop for DisplayFabricDriver {
    fn drop(&mut self) {
        if let Some(f) = fabric() {
            let mut st = f.state.lock();
            if !st.kms_handle.is_null() {
                // SAFETY: unregisters the DRM card on subsystem remove.
                unsafe { shim::appledrm_kms_unregister(st.kms_handle) };
                st.kms_handle = core::ptr::null_mut();
            }
            st.parent_dev = core::ptr::null_mut();
        }
    }
}
