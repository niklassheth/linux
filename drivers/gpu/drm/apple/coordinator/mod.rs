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
use core::sync::atomic::{AtomicU32, Ordering};

use kernel::{
    c_str,
    debugfs,
    device::Core,
    of,
    platform,
    prelude::*,
    sync::{Arc, Mutex},
    time::msecs_to_jiffies,
    uaccess::UserSliceReader,
    workqueue::{self, impl_has_delayed_work, new_delayed_work, DelayedWork, WorkItem},
};

use crate::engine::{
    lifecycle::{EngineUsability, FailKind},
    DcpEngine,
};
use crate::kms;
use crate::port::{
    edp::EdpPanelPort, hdmi::FixedHdmiPort, typec_dp::TypecDpPort, OutputPort, PortId, PortKind,
};
use crate::shim::{self, KmsPortInfo, KmsTopology, MAX_PORTS};
use crate::transport::dptx::DptxPhyOps;
use crate::xbar::{DisplayXbar, EngineId, XbarEdge};

static NEXT_ENGINE_ID: AtomicU32 = AtomicU32::new(0);
static NEXT_PORT_ID: AtomicU32 = AtomicU32::new(0);

/// Reserves a deterministic DT `apple,dcp-index` [`EngineId`] (`0=dcp, 1=dcpext0, 2=dcpext1`).
pub(crate) fn reserve_engine_id(idx: u32) -> EngineId {
    let next = idx.saturating_add(1);
    let mut cur = NEXT_ENGINE_ID.load(Ordering::Relaxed);
    while cur < next {
        match NEXT_ENGINE_ID.compare_exchange_weak(
            cur,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
    EngineId(idx)
}

/// Allocates the next monotonic [`EngineId`] (maps 1:1 to DRM CRTC index).
pub(crate) fn alloc_engine_id() -> EngineId {
    EngineId(NEXT_ENGINE_ID.fetch_add(1, Ordering::Relaxed))
}

/// Allocates the next monotonic [`PortId`] (maps 1:1 to DRM connector index).
pub(crate) fn alloc_port_id() -> PortId {
    PortId(NEXT_PORT_ID.fetch_add(1, Ordering::Relaxed))
}

struct RegisteredPort {
    port: Arc<dyn OutputPort>,
    phy: Option<Arc<dyn DptxPhyOps>>,
    /// Optional explicit DT routing edges: `(engine_of_phandle, ufp_mux_index)`.
    targets: KVec<(u32, u32)>,
    /// Last active Type-C DP lane/mode count reported to the routed engine.
    active_dp_mode: u32,
}

fn edge_for(engine: &DcpEngine, rp: &RegisteredPort) -> Option<XbarEdge> {
    let eng_phandle = engine.of_phandle();
    if eng_phandle == 0 {
        return None;
    }
    for &(target_phandle, mux_idx) in rp.targets.iter() {
        if target_phandle == eng_phandle {
            return Some(XbarEdge {
                engine: engine.id,
                port: rp.port.id(),
                ufp_index: mux_idx,
            });
        }
    }
    None
}

/// Owned `/sys/kernel/debug/appledrm/{status,port_hpd,engine_ctl}` handles.
struct FabricDebugfs {
    _status: Pin<KBox<debugfs::File<()>>>,
    #[cfg(CONFIG_DRM_APPLE_DEBUG)]
    _port_hpd: Pin<KBox<debugfs::File<()>>>,
    #[cfg(CONFIG_DRM_APPLE_DEBUG)]
    _engine_ctl: Pin<KBox<debugfs::File<()>>>,
    _dir: debugfs::Dir,
}

/// Refcounted handle to the registered DRM KMS card (`drm_dev_get`/`put`).
///
/// Always acquired under `DisplayFabric::state` before dropping that lock, so
/// the underlying `drm_device` stays alive until the caller finishes (and every
/// C entrypoint is additionally fenced with `drm_dev_enter`/`drm_dev_exit`).
struct KmsRef(*mut c_void);

// SAFETY: `KmsRef` holds a `drm_dev_get()` reference to a thread-safe DRM card.
unsafe impl Send for KmsRef {}

impl KmsRef {
    fn from_state(st: &FabricState) -> Option<Self> {
        if st.kms_handle.is_null() {
            None
        } else {
            // SAFETY: `st.kms_handle` is live while non-null under `FabricState`.
            unsafe { shim::appledrm_kms_get(st.kms_handle) };
            Some(Self(st.kms_handle))
        }
    }

    #[inline]
    fn as_ptr(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for KmsRef {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: balances the `appledrm_kms_get` taken in `from_state`.
            unsafe { shim::appledrm_kms_put(self.0) };
        }
    }
}

/// Global display fabric state protected by [`FABRIC_LOCK`].
struct FabricState {
    engines: KVec<Arc<DcpEngine>>,
    ports: KVec<RegisteredPort>,
    pending_hpd: KVec<(PortId, u32)>,
    xbar: Option<Arc<DisplayXbar>>,
    kms_handle: *mut c_void,
    parent_dev: *mut c_void,
    debugfs: Option<FabricDebugfs>,
}

// SAFETY: `kms_handle` and `parent_dev` are synchronized under `FABRIC`.
unsafe impl Send for FabricState {}

/// Singleton coordinator handle initialized at module load.
#[pin_data]
pub(crate) struct DisplayFabric {
    #[pin]
    state: Mutex<FabricState>,
    /// Serializes everything that changes or relies on the engine <-> port
    /// routing: hotplug handling, boot retirement, port and engine removal,
    /// and the KMS enable / disable / flush paths. Taken before `state` and
    /// before any engine lock; DRM modeset locks are taken before it.
    #[pin]
    route_lock: Mutex<()>,
    /// Post-boot delayed work item retiring any unrouted idle engines.
    #[pin]
    boot_retire_work: DelayedWork<DisplayFabric>,
}

impl_has_delayed_work! {
    impl HasDelayedWork<Self> for DisplayFabric { self.boot_retire_work }
}

impl WorkItem for DisplayFabric {
    type Pointer = Arc<Self>;

    fn run(this: Arc<Self>) {
        // Skip if module exit already cleared the global fabric.
        if fabric().is_none() {
            return;
        }
        retire_idle_engines(&this);
    }
}

/// Proof that the fabric's routing is held stable.
pub(crate) struct RouteGuard<'a> {
    _guard: kernel::sync::MutexGuard<'a, ()>,
}

/// The fabric together with its routing lock, for the KMS paths.
pub(crate) struct RoutedFabric(Arc<DisplayFabric>);

impl RoutedFabric {
    /// Blocks routing changes until the guard is dropped.
    pub(crate) fn lock(&self) -> RouteGuard<'_> {
        RouteGuard {
            _guard: self.0.route_lock.lock(),
        }
    }
}

/// Returns the handle used to hold the routing stable across a KMS operation.
pub(crate) fn routed_fabric() -> Option<RoutedFabric> {
    fabric().map(RoutedFabric)
}

kernel::sync::global_lock! {
    // SAFETY: Initialized once in `init_fabric()` during module init before any driver binds.
    unsafe(uninit) static GLOBAL_FABRIC: SpinLock<Option<Arc<DisplayFabric>>> = None;
}

/// Initializes the global [`DisplayFabric`] singleton during `appledrm` module init.
pub(crate) fn init_fabric() -> Result<()> {
    // SAFETY: Called exactly once in `AppleDrmModule::init` before any driver registers.
    unsafe { GLOBAL_FABRIC.init() };
    let xbar = DisplayXbar::new()?;
    let fabric = Arc::pin_init(
        try_pin_init!(DisplayFabric {
            state <- kernel::new_mutex!(
                FabricState {
                    engines: KVec::new(),
                    ports: KVec::new(),
                    pending_hpd: KVec::new(),
                    xbar: Some(xbar),
                    kms_handle: core::ptr::null_mut(),
                    parent_dev: core::ptr::null_mut(),
                    debugfs: None,
                },
                "dcp_fabric"
            ),
            route_lock <- kernel::new_mutex!((), "dcp_fabric_route"),
            boot_retire_work <- new_delayed_work!("dcp_boot_retire"),
        }),
        GFP_KERNEL,
    )?;
    *GLOBAL_FABRIC.lock() = Some(fabric);
    Ok(())
}

/// Tears down the global [`DisplayFabric`] singleton during module exit.
pub(crate) fn exit_fabric() {
    let fabric = GLOBAL_FABRIC.lock().take();
    if let Some(fabric) = fabric {
        // Cancel any pending boot-retire delayed work before dropping the card
        // or unloading the module text.
        // SAFETY: `boot_retire_work` is initialized in-place inside `DisplayFabric`.
        unsafe {
            let work = <DisplayFabric as kernel::workqueue::HasWork<DisplayFabric>>::raw_get_work(
                &*fabric as *const DisplayFabric as *mut DisplayFabric,
            );
            kernel::bindings::cancel_delayed_work_sync(
                work.cast::<kernel::bindings::delayed_work>(),
            );
        }
        let (debugfs, kms_handle, engines, ports) = {
            let mut st = fabric.state.lock();
            let dbg = st.debugfs.take();
            let kms = core::mem::replace(&mut st.kms_handle, core::ptr::null_mut());
            let engs = core::mem::take(&mut st.engines);
            let prts = core::mem::take(&mut st.ports);
            (dbg, kms, engs, prts)
        };
        drop(debugfs);
        if !kms_handle.is_null() {
            // SAFETY: unregisters our DRM KMS card once outside `fabric.state` lock.
            unsafe { shim::appledrm_kms_unregister(kms_handle) };
        }
        for p in ports.iter() {
            p.port.revoke();
        }
        // Drop ports and engines after releasing `fabric.state` so any worker
        // teardown that acquires fabric locks cannot self-deadlock.
        drop(ports);
        drop(engines);
    }
}

fn fabric() -> Option<Arc<DisplayFabric>> {
    GLOBAL_FABRIC.lock().clone()
}

/// Registers a Layer-1 [`DcpEngine`] with the global fabric.
pub(crate) fn register_engine(engine: Arc<DcpEngine>) -> Result<()> {
    let Some(f) = fabric() else {
        return Err(ENODEV);
    };
    let mut st = f.state.lock();
    if st.engines.iter().any(|e| e.id == engine.id) {
        return Err(EEXIST);
    }
    st.engines.push(engine.clone(), GFP_KERNEL)?;
    st.engines.as_mut_slice().sort_unstable_by_key(|e| e.id.0);

    // Wire crossbar edges to all already-registered ports matching DT routing constraints.
    if let Some(xbar) = st.xbar.as_ref().cloned() {
        for p in st.ports.iter() {
            if let Some(edge) = edge_for(&engine, p) {
                let _ = xbar.add_edge(edge);
            }
        }
    }
    drop(st);
    try_bind_kms();
    Ok(())
}

/// Unregisters a Layer-1 [`DcpEngine`] on driver remove.
///
/// Returns once no routing or KMS operation uses the engine any more; its
/// route, if any, is given up.
pub(crate) fn unregister_engine(id: EngineId) {
    if let Some(f) = fabric() {
        let _route = f.route_lock.lock();
        let mut st = f.state.lock();
        if let Some(xbar) = st.xbar.as_ref() {
            if let Some(pid) = xbar.port_for_engine(id) {
                let _ = xbar.release_route(pid);
            }
        }
        if let Some(idx) = st.engines.iter().position(|e| e.id == id) {
            let _ = st.engines.remove(idx);
        }
    }
}

/// Registers a Layer-2 physical [`OutputPort`] with the global fabric.
pub(crate) fn register_port(
    port: Arc<dyn OutputPort>,
    phy: Option<Arc<dyn DptxPhyOps>>,
    targets: KVec<(u32, u32)>,
) -> Result<()> {
    let Some(f) = fabric() else {
        return Err(ENODEV);
    };
    let mut st = f.state.lock();
    st.ports.push(
        RegisteredPort {
            port,
            phy,
            targets,
            active_dp_mode: 0,
        },
        GFP_KERNEL,
    )?;
    let rp_idx = st.ports.len() - 1;

    if let Some(xbar) = st.xbar.as_ref().cloned() {
        for e in st.engines.iter() {
            if let Some(edge) = edge_for(e, &st.ports[rp_idx]) {
                let _ = xbar.add_edge(edge);
            }
        }
    }
    drop(st);
    try_bind_kms();
    Ok(())
}

/// Unregisters a Layer-2 physical [`OutputPort`].
///
/// An engine still routed to the port is disconnected from it and retired
/// before the port goes away.
pub(crate) fn unregister_port(id: PortId) {
    if let Some(f) = fabric() {
        let removed = {
            let _route = f.route_lock.lock();
            port_event_locked(&f, id, false, false, 0);
            let mut st = f.state.lock();
            if let Some(pos) = st.pending_hpd.iter().position(|(pid, _)| *pid == id) {
                let _ = st.pending_hpd.remove(pos);
            }
            st.ports
                .iter()
                .position(|p| p.port.id() == id)
                .and_then(|idx| st.ports.remove(idx).ok())
        };
        // Revoke devm hardware handles and wait for port workers (backlight,
        // Type-C mux) outside fabric locks so they cannot deadlock or touch
        // freed devm resources if another Arc clone outlives unbind.
        if let Some(ref reg) = removed {
            reg.port.revoke();
        }
        drop(removed);
    }
}

/// Looks up a registered [`DcpEngine`] by its CRTC index / [`EngineId`].
pub(crate) fn get_engine(id: EngineId) -> Option<Arc<DcpEngine>> {
    let f = fabric()?;
    let st = f.state.lock();
    st.engines.iter().find(|e| e.id == id).cloned()
}

/// Looks up a registered [`OutputPort`] by its [`PortId`].
pub(crate) fn get_port(id: PortId) -> Option<Arc<dyn OutputPort>> {
    let f = fabric()?;
    let st = f.state.lock();
    st.ports
        .iter()
        .find(|p| p.port.id() == id)
        .map(|p| p.port.clone())
}

/// Looks up the engine currently routed to `port_id`, if any.
pub(crate) fn engine_for_port(port_id: PortId) -> Option<Arc<DcpEngine>> {
    let f = fabric()?;
    let st = f.state.lock();
    let eid = st.xbar.as_ref()?.engine_for_port(port_id)?;
    st.engines.iter().find(|e| e.id == eid).cloned()
}

/// Handles a live hotplug or HPD-IRQ event reported by a Layer-2 physical port.
pub(crate) fn notify_port_event(port_id: PortId, hpd: bool, irq: bool, dp_mode: u32) {
    let Some(f) = fabric() else {
        return;
    };
    let _route = f.route_lock.lock();
    port_event_locked(&f, port_id, hpd, irq, dp_mode);
}

/// [`notify_port_event`] with `route_lock` held.
fn port_event_locked(f: &DisplayFabric, port_id: PortId, hpd: bool, irq: bool, dp_mode: u32) {
    let (port, phy, xbar, kms_ref, preferred_engine, prev_dp_mode) = {
        let mut st = f.state.lock();
        if let Some(pos) = st.pending_hpd.iter().position(|(pid, _)| *pid == port_id) {
            let _ = st.pending_hpd.remove(pos);
        }
        let rp = st.ports.iter().find(|p| p.port.id() == port_id);
        let port = rp.map(|p| p.port.clone());
        let phy = rp.and_then(|p| p.phy.clone());
        let prev_mode = rp.map(|p| p.active_dp_mode).unwrap_or(0);
        let pref = st
            .engines
            .iter()
            .find(|e| e.was_iboot_active())
            .map(|e| e.id);
        (
            port,
            phy,
            st.xbar.clone(),
            KmsRef::from_state(&st),
            pref,
            prev_mode,
        )
    };
    let (Some(port), Some(xbar)) = (port, xbar) else {
        return;
    };

    if hpd {
        let already_routed = xbar.engine_for_port(port_id);
        let mode_changed = prev_dp_mode != 0 && dp_mode != 0 && prev_dp_mode != dp_mode;
        if let Some(cur_eid) = already_routed {
            if !mode_changed {
                // Already routed with unchanged DP lane mode: forward short HPD IRQ only.
                if irq {
                    if let Some(eng) = get_engine(cur_eid) {
                        if let (Some(dptx), Some(ep)) = (
                            eng.dptx.as_ref(),
                            eng.afk_endpoint(eng.cfg.dptx_endpoint),
                        ) {
                            let _ = dptx.hpd_irq(ep);
                        }
                    }
                }
                return;
            }
            if let Some(eng) = get_engine(cur_eid) {
                pr_info!(
                    "appledrm: port {} DP lane mode changed ({} -> {}), reconnecting engine {}\n",
                    port_id.0,
                    prev_dp_mode,
                    dp_mode,
                    cur_eid.0
                );
                eng.disable_output();
                eng.detach_dptx_phy();
                eng.iomfb.mark_disconnected();
            }
        }

        match xbar.claim_route(port_id, preferred_engine, |eid| {
            get_engine(eid)
                .map(|e| e.usability())
                .unwrap_or(EngineUsability::Dead)
        }) {
            Ok(route) => {
                if let Err(e) = port.wake_phy() {
                    pr_err!(
                        "appledrm: port {} wake_phy failed: {:?}\n",
                        port_id.0,
                        e
                    );
                }
                // Select `dpxbar` UFP source before waking engine & starting DPTX link training.
                if let Err(e) = port.select_xbar_mux(route.ufp_index) {
                    pr_err!(
                        "appledrm: port {} select_xbar_mux({}) failed: {:?}\n",
                        port_id.0,
                        route.ufp_index,
                        e
                    );
                }
                if let Some(eng) = get_engine(route.engine) {
                    if let Err(e) = eng.wake_and_boot_with_phy(phy.map(|p| (p, route.ufp_index))) {
                        pr_err!(
                            "appledrm: engine {} wake_and_boot_with_phy failed: {:?}\n",
                            route.engine.0,
                            e
                        );
                        let _ = xbar.release_route(port_id);
                        let _ = port.sleep_phy();
                        return;
                    }
                    if irq {
                        if let (Some(dptx), Some(ep)) = (
                            eng.dptx.as_ref(),
                            eng.afk_endpoint(eng.cfg.dptx_endpoint),
                        ) {
                            let _ = dptx.hpd_irq(ep);
                        }
                    }
                    // Internal eDP/OLED panels can emit `D575` connected=true before
                    // `TimingElements` finishes during `run_startup`; fire a hotplug
                    // event once startup completes so DRM/fbdev sees the published modes.
                    if let Some(ref kms) = kms_ref {
                        if eng.iomfb.is_connected() {
                            // SAFETY: `kms` holds a `drm_dev_get()` ref; `hotplug_event` only
                            // schedules async work (never takes DRM modeset locks).
                            unsafe { shim::appledrm_kms_hotplug_event(kms.as_ptr(), port_id.0) };
                        }
                    }
                } else {
                    let _ = xbar.release_route(port_id);
                    let _ = port.sleep_phy();
                    return;
                }
                let mut st = f.state.lock();
                if let Some(rp) = st.ports.iter_mut().find(|p| p.port.id() == port_id) {
                    rp.active_dp_mode = dp_mode;
                }
            }
            Err(e) => {
                if e == EBUSY {
                    let mut st = f.state.lock();
                    if !st.pending_hpd.iter().any(|(pid, _)| *pid == port_id) {
                        let _ = st.pending_hpd.push((port_id, dp_mode), GFP_KERNEL);
                    }
                    pr_info!(
                        "appledrm: port {} queued in pending-HPD wait list (all engines busy)\n",
                        port_id.0
                    );
                } else {
                    pr_warn!(
                        "appledrm: port {} claim_route failed: {:?}\n",
                        port_id.0,
                        e
                    );
                }
            }
        }
    } else {
        {
            let mut st = f.state.lock();
            if let Some(rp) = st.ports.iter_mut().find(|p| p.port.id() == port_id) {
                rp.active_dp_mode = 0;
            }
        }
        if let Some(old_route) = xbar.release_route(port_id) {
            // Deselect `dpxbar` BEFORE disabling output / retiring engine (HV step 1).
            let _ = port.sleep_phy();
            if let Some(eng) = get_engine(old_route.engine) {
                eng.disable_output();
                eng.detach_dptx_phy();
                eng.iomfb.mark_disconnected();
            }

            if let Some(ref kms) = kms_ref {
                // SAFETY: `kms` holds a `drm_dev_get()` ref; schedules async hotplug work.
                unsafe { shim::appledrm_kms_hotplug_event(kms.as_ptr(), port_id.0) };
            }

            // Promote the earliest waiting HPD port that can route onto `old_route.engine`;
            // otherwise retire the newly idle engine to retained `Parked` sleep!
            let promoted = {
                let mut st = f.state.lock();
                let mut found: Option<(PortId, u32)> = None;
                let mut idx = 0usize;
                while idx < st.pending_hpd.len() {
                    let (wpid, wmode) = st.pending_hpd[idx];
                    if (xbar.possible_engines_mask(wpid) & (1u32 << old_route.engine.0)) != 0 {
                        found = Some((wpid, wmode));
                        let _ = st.pending_hpd.remove(idx);
                        break;
                    }
                    idx += 1;
                }
                found
            };

            if let Some((wpid, wmode)) = promoted {
                pr_info!(
                    "appledrm: promoting waiting port {} after engine {} release\n",
                    wpid.0,
                    old_route.engine.0
                );
                port_event_locked(f, wpid, true, false, wmode);
                return;
            }

            if let Some(eng) = get_engine(old_route.engine) {
                if let Err(e) = eng.retire() {
                    pr_warn!(
                        "appledrm: engine {} retire on unplug failed: {:?}\n",
                        old_route.engine.0,
                        e
                    );
                }
            }
            return;
        }
    }

    if let Some(ref kms) = kms_ref {
        // SAFETY: `kms` holds a `drm_dev_get()` ref; schedules async hotplug work.
        unsafe { shim::appledrm_kms_hotplug_event(kms.as_ptr(), port_id.0) };
    }
}

/// Delivers a staged panel brightness when no frame is being presented
/// (backlight worker): commits the routed CRTC once, so that the value rides
/// on a swap of the planes' current framebuffers. With the output off it
/// stays staged for the next enable.
pub(crate) fn flush_port_brightness(port_id: PortId) {
    let Some(f) = fabric() else {
        return;
    };
    let (kms_ref, eid) = {
        let st = f.state.lock();
        let eid = st.xbar.as_ref().and_then(|x| x.engine_for_port(port_id));
        (KmsRef::from_state(&st), eid)
    };
    let (Some(kms), Some(eid)) = (kms_ref, eid) else {
        return;
    };
    // SAFETY: `kms` holds a `drm_dev_get()` ref and `commit_crtc` is fenced by `drm_dev_enter`.
    let ret = unsafe { shim::appledrm_kms_commit_crtc(kms.as_ptr(), eid.0) };
    if ret < 0 && ret != -(kernel::bindings::ENOLINK as i32) {
        pr_warn!(
            "appledrm: port {} brightness commit failed: {}\n",
            port_id.0,
            ret
        );
    }
}

/// Handles an AV audio service announce/teardown event from a [`DcpEngine`].
pub(crate) fn notify_engine_audio_plug(engine_id: EngineId, connected: bool) {
    #[cfg(CONFIG_DRM_APPLE_AUDIO)]
    if let Some(eng) = get_engine(engine_id) {
        let np = eng.of_node();
        if !np.is_null() {
            // SAFETY: notifies `audio_shim.c` asynchronously via workqueue.
            unsafe { shim::appledrm_audio_notify_plug(np, connected) };
        }
    }
    #[cfg(not(CONFIG_DRM_APPLE_AUDIO))]
    let _ = (engine_id, connected);
}

#[cfg(CONFIG_DRM_APPLE_AUDIO)]
fn engine_by_of_node(dcp_of_node: *const c_void) -> Option<Arc<DcpEngine>> {
    if dcp_of_node.is_null() {
        return None;
    }
    let f = fabric()?;
    let st = f.state.lock();
    st.engines.iter().find(|e| e.of_node() == dcp_of_node).cloned()
}

#[cfg(CONFIG_DRM_APPLE_AUDIO)]
#[no_mangle]
unsafe extern "C" fn appledrm_rs_audio_open(dcp_of_node: *const c_void) -> core::ffi::c_int {
    let Some(eng) = engine_by_of_node(dcp_of_node) else {
        return ENODEV.to_errno();
    };
    match eng.audio_open() {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

#[cfg(CONFIG_DRM_APPLE_AUDIO)]
#[no_mangle]
unsafe extern "C" fn appledrm_rs_audio_close(dcp_of_node: *const c_void) -> core::ffi::c_int {
    let Some(eng) = engine_by_of_node(dcp_of_node) else {
        return ENODEV.to_errno();
    };
    match eng.audio_close() {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

#[cfg(CONFIG_DRM_APPLE_AUDIO)]
#[no_mangle]
unsafe extern "C" fn appledrm_rs_audio_prepare(
    dcp_of_node: *const c_void,
    cookie24: *const u8,
) -> core::ffi::c_int {
    if cookie24.is_null() {
        return EINVAL.to_errno();
    }
    let Some(eng) = engine_by_of_node(dcp_of_node) else {
        return ENODEV.to_errno();
    };
    // SAFETY: caller passes a 24-byte sound cookie.
    let cookie: &[u8; 24] = unsafe { &*(cookie24 as *const [u8; 24]) };
    match eng.audio_prepare(cookie) {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

#[cfg(CONFIG_DRM_APPLE_AUDIO)]
#[no_mangle]
unsafe extern "C" fn appledrm_rs_audio_start_link(
    dcp_of_node: *const c_void,
    cookie24: *const u8,
) -> core::ffi::c_int {
    if cookie24.is_null() {
        return EINVAL.to_errno();
    }
    let Some(eng) = engine_by_of_node(dcp_of_node) else {
        return ENODEV.to_errno();
    };
    // SAFETY: caller passes a 24-byte sound cookie.
    let cookie: &[u8; 24] = unsafe { &*(cookie24 as *const [u8; 24]) };
    match eng.audio_start_link(cookie) {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

#[cfg(CONFIG_DRM_APPLE_AUDIO)]
#[no_mangle]
unsafe extern "C" fn appledrm_rs_audio_stop_link(dcp_of_node: *const c_void) -> core::ffi::c_int {
    let Some(eng) = engine_by_of_node(dcp_of_node) else {
        return ENODEV.to_errno();
    };
    match eng.audio_stop_link() {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

#[cfg(CONFIG_DRM_APPLE_AUDIO)]
#[no_mangle]
unsafe extern "C" fn appledrm_rs_audio_unprepare(dcp_of_node: *const c_void) -> core::ffi::c_int {
    let Some(eng) = engine_by_of_node(dcp_of_node) else {
        return ENODEV.to_errno();
    };
    match eng.audio_unprepare() {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

#[cfg(CONFIG_DRM_APPLE_AUDIO)]
#[no_mangle]
unsafe extern "C" fn appledrm_rs_audio_get_elements(
    dcp_of_node: *const c_void,
    out_buf: *mut u8,
    max_len: usize,
) -> core::ffi::c_int {
    if out_buf.is_null() || max_len == 0 {
        return EINVAL.to_errno();
    }
    let Some(eng) = engine_by_of_node(dcp_of_node) else {
        return ENODEV.to_errno();
    };
    let blob = match eng.audio_get_elements(max_len) {
        Ok(b) => b,
        Err(e) => return e.to_errno(),
    };
    // SAFETY: `out_buf` is writable for `max_len >= blob.len()` bytes.
    let dst = unsafe { core::slice::from_raw_parts_mut(out_buf, blob.len()) };
    dst.copy_from_slice(&blob);
    blob.len() as core::ffi::c_int
}

#[cfg(CONFIG_DRM_APPLE_AUDIO)]
#[no_mangle]
unsafe extern "C" fn appledrm_rs_audio_get_product_attrs(
    dcp_of_node: *const c_void,
    out_buf: *mut u8,
    max_len: usize,
) -> core::ffi::c_int {
    if out_buf.is_null() || max_len == 0 {
        return EINVAL.to_errno();
    }
    let Some(eng) = engine_by_of_node(dcp_of_node) else {
        return ENODEV.to_errno();
    };
    let blob = match eng.audio_get_product_attrs(max_len) {
        Ok(b) => b,
        Err(e) => return e.to_errno(),
    };
    // SAFETY: `out_buf` is writable for `max_len >= blob.len()` bytes.
    let dst = unsafe { core::slice::from_raw_parts_mut(out_buf, blob.len()) };
    dst.copy_from_slice(&blob);
    blob.len() as core::ffi::c_int
}

#[cfg(CONFIG_DRM_APPLE_AUDIO)]
#[no_mangle]
unsafe extern "C" fn appledrm_rs_audio_consult_elements(
    blob: *const u8,
    len: usize,
    sieve: *const crate::engine::os_parser::SoundFormatMask,
    hits: *mut crate::engine::os_parser::SoundFormatMask,
) -> core::ffi::c_int {
    if blob.is_null() || sieve.is_null() || hits.is_null() || len < 4 {
        return EINVAL.to_errno();
    }
    // SAFETY: caller provides a valid `len`-byte buffer and pointers.
    let slice = unsafe { core::slice::from_raw_parts(blob, len) };
    let sieve_ref = unsafe { &*sieve };
    match crate::engine::os_parser::parse_sound_constraints(slice, sieve_ref) {
        Ok(res) => {
            // SAFETY: `hits` is a valid writable pointer.
            unsafe { *hits = res };
            0
        }
        Err(e) => e.to_errno(),
    }
}

#[cfg(CONFIG_DRM_APPLE_AUDIO)]
#[no_mangle]
unsafe extern "C" fn appledrm_rs_audio_select_cookie(
    blob: *const u8,
    len: usize,
    sieve: *const crate::engine::os_parser::SoundFormatMask,
    chmap_out: *mut crate::engine::os_parser::SoundChmap,
    cookie24_out: *mut u8,
) -> core::ffi::c_int {
    if blob.is_null() || sieve.is_null() || chmap_out.is_null() || cookie24_out.is_null() || len < 4
    {
        return EINVAL.to_errno();
    }
    // SAFETY: caller provides valid slices and output pointers.
    let slice = unsafe { core::slice::from_raw_parts(blob, len) };
    let sieve_ref = unsafe { &*sieve };
    match crate::engine::os_parser::parse_sound_mode(slice, sieve_ref) {
        Ok(Some((chmap, cookie))) => {
            // SAFETY: `chmap_out` and `cookie24_out` are valid writable pointers.
            unsafe {
                *chmap_out = chmap;
                core::ptr::copy_nonoverlapping(cookie.as_ptr(), cookie24_out, 24);
            }
            1
        }
        Ok(None) => 0,
        Err(e) => e.to_errno(),
    }
}

/// Handles a firmware-side hotplug notification (`D575`) from a [`DcpEngine`].
pub(crate) fn notify_engine_hotplug(engine_id: EngineId, connected: bool) {
    pr_info!(
        "appledrm: engine {} IOMFB hotplug connected={}\n",
        engine_id.0,
        connected
    );
    let Some(f) = fabric() else {
        return;
    };
    let (kms_ref, port_id) = {
        let st = f.state.lock();
        let pid = st
            .xbar
            .as_ref()
            .and_then(|x| x.port_for_engine(engine_id))
            .map(|p| p.0)
            .unwrap_or(u32::MAX);
        (KmsRef::from_state(&st), pid)
    };
    if let Some(kms) = kms_ref {
        // SAFETY: `kms` holds a `drm_dev_get()` ref; triggers async hotplug work.
        unsafe { shim::appledrm_kms_hotplug_event(kms.as_ptr(), port_id) };
    }
}

/// Pushes firmware `M3TimingParameters` (`display-lead-time-nclks`,
/// `subframe-duration-nclks`) to the CRTC vblank grid.
pub(crate) fn notify_engine_timing_params(
    engine_id: EngineId,
    lead_nclks: u64,
    period_nclks: u64,
) {
    let Some(f) = fabric() else {
        return;
    };
    let Some(kms) = KmsRef::from_state(&f.state.lock()) else {
        return;
    };
    // SAFETY: `kms` holds a `drm_dev_get()` ref and C shim guards with `drm_dev_enter`.
    unsafe {
        shim::appledrm_kms_update_timing(kms.as_ptr(), engine_id.0, lead_nclks, period_nclks);
    }
}

/// Emits the `appledrm_swap_submit` tracepoint with 24 MHz hardware ticks around
/// `swap_start` and `swap_submit`.
pub(crate) fn notify_engine_swap_submitted(
    engine_id: EngineId,
    swap_id: u32,
    start_ticks: u64,
    submit_ticks: u64,
    ack_ticks: u64,
) {
    let Some(f) = fabric() else {
        return;
    };
    let Some(kms) = KmsRef::from_state(&f.state.lock()) else {
        return;
    };
    // SAFETY: `kms` holds a `drm_dev_get()` ref and C shim guards with `drm_dev_enter`.
    unsafe {
        shim::appledrm_kms_trace_swap_submit(
            kms.as_ptr(),
            engine_id.0,
            swap_id,
            start_ticks,
            submit_ticks,
            ack_ticks,
        );
    }
}

/// Handles a hardware swap completion (`D590`/`D594`) carrying 24 MHz DCP
/// firmware receipt (`clock0`) and VBI presentation (`clock2`) timestamps,
/// converting `clock2` via an IRQ-disabled paired clock snapshot and anchoring
/// the CRTC's vblank grid directly.
pub(crate) fn notify_engine_swap_complete(
    engine_id: EngineId,
    swap_id: u32,
    clock0_ticks: u64,
    clock2_ticks: u64,
) {
    let Some(f) = fabric() else {
        return;
    };
    let Some(kms) = KmsRef::from_state(&f.state.lock()) else {
        return;
    };
    let (present_ns, from_hw_ts, counter_ticks) = kms::fw_ts_to_ktime_ns(clock2_ticks);
    // SAFETY: `kms` holds a `drm_dev_get()` ref and C shim guards with `drm_dev_enter`.
    unsafe {
        shim::appledrm_kms_deliver_vblank(
            kms.as_ptr(),
            engine_id.0,
            swap_id,
            present_ns,
            from_hw_ts,
            counter_ticks,
            clock0_ticks,
            clock2_ticks,
        );
    }
}

/// Escalates an IOMFB RPC timeout into engine `Failed(RpcTimeout)` state.
pub(crate) fn notify_engine_rpc_timeout(engine_id: EngineId) {
    if let Some(eng) = get_engine(engine_id) {
        eng.record_async_failure(FailKind::RpcTimeout);
    }
    notify_engine_crashed(engine_id);
}

/// Drains any pending DRM CRTC page-flip event and notifies hotplug on RTKit crash.
pub(crate) fn notify_engine_crashed(engine_id: EngineId) {
    let Some(f) = fabric() else {
        return;
    };
    let (kms_ref, port_id) = {
        let st = f.state.lock();
        let pid = st
            .xbar
            .as_ref()
            .and_then(|x| x.port_for_engine(engine_id))
            .map(|p| p.0)
            .unwrap_or(u32::MAX);
        (KmsRef::from_state(&st), pid)
    };
    if let Some(kms) = kms_ref {
        // SAFETY: `kms` holds a `drm_dev_get()` ref and C shim guards with `drm_dev_enter`.
        unsafe { shim::appledrm_kms_crtc_crashed(kms.as_ptr(), engine_id.0) };
        if port_id != u32::MAX {
            // SAFETY: schedules async per-connector DRM hotplug uevent after crash.
            unsafe { shim::appledrm_kms_hotplug_event(kms.as_ptr(), port_id) };
        }
    }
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
        let max_eid_plus_one = st
            .engines
            .iter()
            .map(|e| e.id.0.saturating_add(1))
            .max()
            .unwrap_or(st.engines.len() as u32);
        topo.nr_crtcs = max_eid_plus_one.min(shim::MAX_CRTCS as u32);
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
            let ls = p.link_state();
            if ls.hpd {
                let _ = initial_hpd_ports.push((p.id(), ls.dp_max_lanes), GFP_KERNEL);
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
        let dbg = create_debugfs().ok();
        {
            let mut st = f.state.lock();
            st.kms_handle = handle;
            st.debugfs = dbg;
        }
        pr_info!(
            "appledrm: registered Rust DCP DRM card ({} CRTCs, {} ports, headless-ready)\n",
            topo.nr_crtcs,
            topo.nr_ports
        );
    } else {
        pr_err!("appledrm: appledrm_kms_register failed: {:p}\n", handle);
    }

    for &(pid, dp_mode) in initial_hpd_ports.iter() {
        notify_port_event(pid, true, false, dp_mode);
    }

    // Schedule asynchronous post-boot retirement of any unrouted engines once
    // initial Type-C PD / HPD notifications settle (never blocks `do_initcalls()`).
    let _ = workqueue::system_dfl().enqueue_delayed(f, msecs_to_jiffies(1500));
}

/// Retires the engines left unrouted once the initial hotplug state has
/// settled, so that their power domains and votes are dropped. The order
/// follows the captured headless retirement: external engines by index, the
/// primary engine last ([`crate::config::ChipConfig::boot_retire_rank`]).
fn retire_idle_engines(f: &DisplayFabric) {
    let _route = f.route_lock.lock();
    let mut idle_engines = {
        let st = f.state.lock();
        let mut v = KVec::new();
        if let Some(xbar) = st.xbar.as_ref() {
            for e in st.engines.iter() {
                if xbar.port_for_engine(e.id).is_none() {
                    let _ = v.push(e.clone(), GFP_KERNEL);
                }
            }
        }
        v
    };
    idle_engines
        .as_mut_slice()
        .sort_unstable_by_key(|e| (e.cfg.boot_retire_rank, e.id.0));
    for eng in idle_engines.iter() {
        if let Err(e) = eng.retire() {
            pr_warn!(
                "appledrm: boot retirement of idle engine {} failed: {:?}\n",
                eng.id.0,
                e
            );
        }
    }
}

// =========================================================================
// Layer-2 Platform Driver (`DisplayPortDriver`) for HDMI / Type-C DP / eDP
// =========================================================================

kernel::of_device_table!(
    DISPLAY_PORT_OF_TABLE,
    <DisplayPortDriver as platform::Driver>::IdInfo,
    [
        (of::DeviceId::new(c_str!("apple,display-port-hdmi")), (PortKind::FixedHdmi, false)),
        (of::DeviceId::new(c_str!("apple,display-port-typec")), (PortKind::TypecDp, false)),
        (of::DeviceId::new(c_str!("apple,display-port-edp")), (PortKind::EdpPanel, false)),
        (of::DeviceId::new(c_str!("apple,display-port-oled")), (PortKind::EdpPanel, true)),
    ]
);

/// Reads explicit 3-layer DT engine targets `(engine_of_phandle, mux_index)`
/// from `apple,display-routes = <&engine ufp_mux_id>, ...;`.
fn parse_port_targets(pdev: &platform::Device<Core<'_>>) -> Result<KVec<(u32, u32)>> {
    let mut targets = KVec::new();
    let Some(np) = pdev.as_ref().of_node() else {
        return Ok(targets);
    };
    let Ok(cells) = np.get_property::<KVec<u32>>(c"apple,display-routes") else {
        return Ok(targets);
    };
    let mut i = 0usize;
    while i + 1 < cells.len() && targets.len() < 8 {
        let phandle = cells[i];
        let mux_idx = cells[i + 1];
        if phandle != 0 {
            targets.push((phandle, mux_idx), GFP_KERNEL)?;
        }
        i += 2;
    }
    Ok(targets)
}

/// Platform driver probing decoupled Layer-2 physical output port DT nodes.
pub(crate) struct DisplayPortDriver {
    port_id: PortId,
}

unsafe impl Send for DisplayPortDriver {}

impl platform::Driver for DisplayPortDriver {
    type IdInfo = (PortKind, bool);
    type Data<'bound> = DisplayPortDriver;

    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&DISPLAY_PORT_OF_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<Self::Data<'bound>, Error> + 'bound {
        let (kind, is_oled) = *info.ok_or(ENODEV)?;
        let dev_raw = pdev.as_ref().as_raw().cast::<c_void>();
        let port_id = alloc_port_id();

        let (primary_prop, fallback_prop) = if kind == PortKind::TypecDp {
            (c"apple,atc-index", c"apple,dptx-phy")
        } else {
            (c"apple,dptx-phy", c"apple,atc-index")
        };
        let dptx_atc = pdev
            .as_ref()
            .of_node()
            .and_then(|np| {
                np.get_property::<u32>(primary_prop)
                    .ok()
                    .or_else(|| np.get_property::<u32>(fallback_prop).ok())
            })
            .map(|v| v as u8)
            .unwrap_or(port_id.0 as u8);

        let targets = parse_port_targets(pdev)?;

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
            PortKind::EdpPanel => {
                (EdpPanelPort::from_device(port_id, pdev, targets.as_slice(), is_oled)?, None)
            }
        };

        pr_info!(
            "appledrm: probed Layer-2 port {} ({}, kind={:?}, atc={}, targets={})\n",
            port_id.0,
            port.name(),
            kind,
            dptx_atc,
            targets.len()
        );
        register_port(port, phy, targets)?;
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
pub(crate) struct DisplayFabricDriver;

unsafe impl Send for DisplayFabricDriver {}

impl platform::Driver for DisplayFabricDriver {
    type IdInfo = ();
    type Data<'bound> = DisplayFabricDriver;

    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&DISPLAY_FABRIC_OF_TABLE);

    #[cfg(CONFIG_PM_SLEEP)]
    const HAS_PM: bool = true;

    /// System sleep turns every output off through DRM; panel engines park
    /// with their CRTC and the saved state is restored on resume.
    #[cfg(CONFIG_PM_SLEEP)]
    fn suspend<'bound>(
        _pdev: &'bound platform::Device<Core<'_>>,
        _this: Pin<&Self::Data<'bound>>,
    ) -> Result {
        let Some(f) = fabric() else {
            return Ok(());
        };
        let Some(kms) = KmsRef::from_state(&f.state.lock()) else {
            return Ok(());
        };
        // SAFETY: `kms` holds a `drm_dev_get()` ref and C shim guards with `drm_dev_enter`.
        kernel::error::to_result(unsafe { shim::appledrm_kms_suspend(kms.as_ptr()) })
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn resume<'bound>(
        _pdev: &'bound platform::Device<Core<'_>>,
        _this: Pin<&Self::Data<'bound>>,
    ) -> Result {
        let Some(f) = fabric() else {
            return Ok(());
        };
        let Some(kms) = KmsRef::from_state(&f.state.lock()) else {
            return Ok(());
        };
        // SAFETY: `kms` holds a `drm_dev_get()` ref and C shim guards with `drm_dev_enter`.
        kernel::error::to_result(unsafe { shim::appledrm_kms_resume(kms.as_ptr()) })
    }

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
        // SAFETY: initializes display-subsystem runtime PM in suspended state so
        // apple-dart does not pin retired display DARTs active on driver bind.
        let _ = unsafe { shim::appledrm_subsys_mapping_context_init(dev_raw) };

        let max_active = pdev
            .as_ref()
            .of_node()
            .and_then(|np| np.get_property::<u32>(c"apple,max-active-displays").ok());

        if let Some(f) = fabric() {
            let mut st = f.state.lock();
            st.parent_dev = dev_raw;
            if let Some(cap) = max_active {
                if let Some(xbar) = st.xbar.as_ref() {
                    xbar.set_max_active_displays(cap);
                }
            }
        }
        try_bind_kms();
        Ok(DisplayFabricDriver)
    }
}

impl Drop for DisplayFabricDriver {
    fn drop(&mut self) {
        if let Some(f) = fabric() {
            // SAFETY: `boot_retire_work` is initialized in-place inside `DisplayFabric`.
            unsafe {
                let work =
                    <DisplayFabric as kernel::workqueue::HasWork<DisplayFabric>>::raw_get_work(
                        &*f as *const DisplayFabric as *mut DisplayFabric,
                    );
                kernel::bindings::cancel_delayed_work_sync(
                    work.cast::<kernel::bindings::delayed_work>(),
                );
            }
            let (debugfs, kms_handle) = {
                let mut st = f.state.lock();
                let dbg = st.debugfs.take();
                let kms = core::mem::replace(&mut st.kms_handle, core::ptr::null_mut());
                st.parent_dev = core::ptr::null_mut();
                (dbg, kms)
            };
            drop(debugfs);
            if !kms_handle.is_null() {
                // SAFETY: unregisters the DRM card outside `f.state` lock.
                unsafe { shim::appledrm_kms_unregister(kms_handle) };
            }
        }
    }
}

fn create_debugfs() -> Result<FabricDebugfs> {
    let dir = debugfs::Dir::new(c"appledrm");
    let status = KBox::pin_init(
        dir.read_callback_file(c"status", (), &|_, f| format_debug_status(f)),
        GFP_KERNEL,
    )?;
    #[cfg(CONFIG_DRM_APPLE_DEBUG)]
    let port_hpd = KBox::pin_init(
        dir.write_callback_file(c"port_hpd", (), &|_, reader| handle_debug_port_hpd(reader)),
        GFP_KERNEL,
    )?;
    #[cfg(CONFIG_DRM_APPLE_DEBUG)]
    let engine_ctl = KBox::pin_init(
        dir.write_callback_file(c"engine_ctl", (), &|_, reader| {
            handle_debug_engine_ctl(reader)
        }),
        GFP_KERNEL,
    )?;
    Ok(FabricDebugfs {
        _status: status,
        #[cfg(CONFIG_DRM_APPLE_DEBUG)]
        _port_hpd: port_hpd,
        #[cfg(CONFIG_DRM_APPLE_DEBUG)]
        _engine_ctl: engine_ctl,
        _dir: dir,
    })
}

/// Formats fabric engine/port/crossbar status directly into `seq_file` for
/// `/sys/kernel/debug/appledrm/status`.
fn format_debug_status(w: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    let Some(f) = fabric() else {
        return writeln!(w, "fabric: uninitialized");
    };
    let st = f.state.lock();
    let xbar = st.xbar.as_ref();
    writeln!(
        w,
        "engines={} ports={} pending_hpd={}",
        st.engines.len(),
        st.ports.len(),
        st.pending_hpd.len()
    )?;
    if let Some((c028, r4000, r9c14, c020, c024)) =
        st.engines.iter().find_map(|e| e.shared_pmgr_regs())
    {
        writeln!(
            w,
            "shared_pmgr: c028={:#x} 4000={:#x} 9c14={:#x} c020={:#x} c024={:#x}",
            c028, r4000, r9c14, c020, c024
        )?;
    }
    for e in st.engines.iter() {
        let (fe, cpu, pmp, sh, dart_off) = e.pm_summary();
        let routed_port = xbar.and_then(|x| x.port_for_engine(e.id));
        writeln!(
            w,
            "engine[{}] ({}): state={:?} connected={} powered={} fe={} cpu={} pmp={} shared_pmgr={} dart_off={} port={:?}",
            e.id.0,
            e.cfg.name,
            e.state(),
            e.iomfb.is_connected(),
            e.iomfb.is_powered_on(),
            u8::from(fe),
            u8::from(cpu),
            u8::from(pmp),
            u8::from(sh),
            u8::from(dart_off),
            routed_port.map(|p| p.0)
        )?;
    }
    for rp in st.ports.iter() {
        let p = &rp.port;
        let ls = p.link_state();
        let mask = xbar.map(|x| x.possible_engines_mask(p.id())).unwrap_or(0);
        let routed_eng = xbar.and_then(|x| x.engine_for_port(p.id()));
        writeln!(
            w,
            "port[{}] ({}, {:?}): hpd={} dp_mode={} possible_crtcs={:#x} engine={:?}",
            p.id().0,
            p.name(),
            p.kind(),
            u8::from(ls.hpd),
            ls.dp_max_lanes,
            mask,
            routed_eng.map(|e| e.0)
        )?;
    }
    Ok(())
}

/// Software hotplug trigger (`/sys/kernel/debug/appledrm/port_hpd`: `<port_id> <0|1>`)
/// for exercising full engine retire -> retained wake cycles without physical cable pulls.
#[cfg(CONFIG_DRM_APPLE_DEBUG)]
fn handle_debug_port_hpd(reader: &mut UserSliceReader) -> Result {
    let mut kbuf = [0u8; 32];
    let n = reader.len().min(kbuf.len());
    reader.read_slice(&mut kbuf[..n])?;
    let s = core::str::from_utf8(&kbuf[..n]).map_err(|_| EINVAL)?;
    let mut parts = s.split_whitespace();
    let port_id: u32 = parts.next().ok_or(EINVAL)?.parse().map_err(|_| EINVAL)?;
    let hpd_val: u32 = parts.next().ok_or(EINVAL)?.parse().map_err(|_| EINVAL)?;
    let hpd = hpd_val != 0;

    let pid = PortId(port_id);
    let port = get_port(pid).ok_or(ENODEV)?;
    let dp_mode = if hpd {
        let ls = port.link_state();
        if ls.dp_max_lanes != 0 {
            ls.dp_max_lanes
        } else {
            4
        }
    } else {
        0
    };
    notify_port_event(pid, hpd, false, dp_mode);
    Ok(())
}

/// Engine lifecycle/fault-injection control (`/sys/kernel/debug/appledrm/engine_ctl`):
/// `<engine_id> <wake|park|fault|recover>`.
#[cfg(CONFIG_DRM_APPLE_DEBUG)]
fn handle_debug_engine_ctl(reader: &mut UserSliceReader) -> Result {
    let mut kbuf = [0u8; 32];
    let n = reader.len().min(kbuf.len());
    reader.read_slice(&mut kbuf[..n])?;
    let s = core::str::from_utf8(&kbuf[..n]).map_err(|_| EINVAL)?;
    let mut parts = s.split_whitespace();
    let eid: u32 = parts.next().ok_or(EINVAL)?.parse().map_err(|_| EINVAL)?;
    let cmd = parts.next().ok_or(EINVAL)?;
    let eng = get_engine(EngineId(eid)).ok_or(ENODEV)?;
    match cmd {
        "wake" => eng.wake_and_boot(),
        "park" => eng.retire(),
        "fault" => eng.force_fault_for_test(),
        "recover" => eng.recover(),
        _ => Err(EINVAL),
    }
}
