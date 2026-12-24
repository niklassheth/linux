// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer 3: [`DisplayFabric`] coordinator binding floating [`DcpEngine`]s,
//! physical [`OutputPort`]s, and the [`DisplayXbar`] crossbar into a single
//! DRM KMS card.
//!
//! Design goals:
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
    sync::{Arc, Mutex, SpinLockIrq},
    time::msecs_to_jiffies,
    uaccess::UserSliceReader,
    workqueue::{
        self, impl_has_delayed_work, impl_has_work, new_delayed_work, new_work, DelayedWork, Work,
        WorkItem,
    },
};

use crate::config::PlaneCaps;
use crate::engine::{lifecycle::FailKind, DcpEngine};
use crate::kms;
use crate::port::{
    edp::EdpPanelPort, hdmi::FixedHdmiPort, typec_dp::TypecDpPort, OutputPort, PortId, PortKind,
};
use crate::shim::{self, KmsPortInfo, KmsTopology, MAX_CRTCS, MAX_PORTS};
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

/// Typed Layer-2 physical port hotplug / link event.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum PortEvent {
    /// Physical sink connected with optional Type-C max lane count (`0` for non-Type-C).
    Plug { max_lanes: u32 },
    /// Physical sink disconnected.
    Unplug,
    /// Short HPD IRQ pulse on an already-connected sink.
    HpdIrq,
    /// Type-C DP lane configuration changed on a connected sink.
    LaneConfigChanged { max_lanes: u32 },
}

/// Per-port serialization mutex so hotplug/modeset on one port never stalls
/// concurrent flips or hotplugs on other ports.
#[pin_data]
pub(crate) struct PortLock {
    #[pin]
    mutex: Mutex<()>,
}

impl PortLock {
    fn new() -> Result<Arc<Self>> {
        Arc::pin_init(
            try_pin_init!(Self {
                mutex <- kernel::new_mutex!((), "dcp_port_lock"),
            }),
            GFP_KERNEL,
        )
    }

    pub(crate) fn lock(&self) -> kernel::sync::MutexGuard<'_, ()> {
        self.mutex.lock()
    }
}

struct RegisteredPort {
    port: Arc<dyn OutputPort>,
    phy: Option<Arc<dyn DptxPhyOps>>,
    lock: Arc<PortLock>,
    /// Optional explicit DT routing edges: `(engine_of_phandle, ufp_mux_index)`.
    targets: KVec<(u32, u32)>,
    /// Last active Type-C DP max lane count reported to the routed engine.
    active_max_lanes: u32,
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
/// Always acquired under `DisplayFabric::fast` before dropping that lock, so
/// the underlying `drm_device` stays alive until the caller finishes (and every
/// C entrypoint is additionally fenced with `drm_dev_enter`/`drm_dev_exit`).
struct KmsRef(*mut c_void);

// SAFETY: `KmsRef` holds a `drm_dev_get()` reference to a thread-safe DRM card.
unsafe impl Send for KmsRef {}

impl KmsRef {
    fn from_ptr(ptr: *mut c_void) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            // SAFETY: `ptr` is live while non-null under `DisplayFabric::fast`,
            // and `appledrm_kms_get` is an atomic `kref_get`.
            unsafe { shim::appledrm_kms_get(ptr) };
            Some(Self(ptr))
        }
    }

    fn from_fabric(f: &DisplayFabric) -> Option<Self> {
        let fast = f.fast.lock();
        Self::from_ptr(fast.kms_handle)
    }

    #[inline]
    fn as_ptr(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for KmsRef {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: balances the `appledrm_kms_get` taken in `from_ptr`.
            unsafe { shim::appledrm_kms_put(self.0) };
        }
    }
}

/// Active route-scoped CRTC <-> `(PortId, OutputPort, DcpEngine)` lease.
///
/// Created in `crtc_enable` only after `enable_output()` succeeds, and revoked
/// before teardown or in `crtc_disable`. Both `crtc_flush` and `swap_complete`
/// resolve exclusively through this lease under `DisplayFabric::fast`.
struct CrtcLease {
    port_id: PortId,
    port: Arc<dyn OutputPort>,
    engine: Arc<DcpEngine>,
}

/// Fast-path routing state protected by the leaf IRQ-safe spinlock
/// [`DisplayFabric::fast`].
///
/// Never drop `CrtcLease` (`Arc<DcpEngine>` / `Arc<dyn OutputPort>`) or
/// `KmsRef` while holding `DisplayFabric::fast`.
struct FastState {
    leases: [Option<CrtcLease>; MAX_CRTCS],
    kms_handle: *mut c_void,
}

// SAFETY: `kms_handle` is synchronized under `DisplayFabric::fast` and kept
// alive until cleared before `appledrm_kms_unregister`.
unsafe impl Send for FastState {}

/// Global display fabric state protected by [`DisplayFabric::state`].
struct FabricState {
    engines: KVec<Arc<DcpEngine>>,
    ports: KVec<RegisteredPort>,
    pending_hpd: KVec<(PortId, u32)>,
    pending_crash_engines: KVec<EngineId>,
    xbar: DisplayXbar,
    max_active_displays: u32,
    kms_bound: bool,
    parent_dev: *mut c_void,
    debugfs: Option<FabricDebugfs>,
}

// SAFETY: `parent_dev` is synchronized under `DisplayFabric::state`.
unsafe impl Send for FabricState {}

/// Singleton coordinator handle initialized at module load.
///
/// Lock order: DRM modeset locks -> `PortLock` -> `DcpEngine::power_lock` ->
/// `DisplayFabric::state`.
/// `DisplayFabric::fast` is a strict IRQ-safe leaf spinlock (never nested
/// inside `DisplayFabric::state` and never nesting any other lock).
/// `DisplayFabric::state` is never held across firmware I/O or `power_lock`.
#[pin_data]
pub(crate) struct DisplayFabric {
    #[pin]
    state: Mutex<FabricState>,
    /// Route-scoped CRTC<->engine leases and KMS card pointer for mutex-free
    /// per-frame `crtc_flush` / `swap_complete` / timing paths.
    #[pin]
    fast: SpinLockIrq<FastState>,
    /// Number of virtual CRTCs advertised to DRM (`N = max_displays`).
    nr_crtcs: AtomicU32,
    /// Post-boot delayed work item retiring any unrouted idle engines.
    #[pin]
    boot_retire_work: DelayedWork<DisplayFabric>,
    /// Asynchronous coordinator-owned crash teardown work item.
    #[pin]
    crash_recovery_work: Work<DisplayFabric, 1>,
}

impl_has_delayed_work! {
    impl HasDelayedWork<Self> for DisplayFabric { self.boot_retire_work }
}

impl_has_work! {
    impl HasWork<Self, 1> for DisplayFabric { self.crash_recovery_work }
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

impl WorkItem<1> for DisplayFabric {
    type Pointer = Arc<Self>;

    fn run(this: Arc<Self>) {
        if fabric().is_none() {
            return;
        }
        run_crash_recovery(&this);
    }
}

kernel::sync::global_lock! {
    // SAFETY: Initialized once in `init_fabric()` during module init before any driver binds.
    unsafe(uninit) static GLOBAL_FABRIC: SpinLockIrq<Option<Arc<DisplayFabric>>> = None;
}

/// Initializes the global [`DisplayFabric`] singleton during `appledrm` module init.
pub(crate) fn init_fabric() -> Result<()> {
    // SAFETY: Called exactly once in `AppleDrmModule::init` before any driver registers.
    unsafe { GLOBAL_FABRIC.init() };
    let fabric = Arc::pin_init(
        try_pin_init!(DisplayFabric {
            state <- kernel::new_mutex!(
                FabricState {
                    engines: KVec::new(),
                    ports: KVec::new(),
                    pending_hpd: KVec::new(),
                    pending_crash_engines: KVec::new(),
                    xbar: DisplayXbar::new(),
                    max_active_displays: 0,
                    kms_bound: false,
                    parent_dev: core::ptr::null_mut(),
                    debugfs: None,
                },
                "dcp_fabric"
            ),
            fast <- kernel::new_spinlock_irq!(
                FastState {
                    leases: core::array::from_fn(|_| None),
                    kms_handle: core::ptr::null_mut(),
                },
                "dcp_fast"
            ),
            nr_crtcs: AtomicU32::new(0),
            boot_retire_work <- new_delayed_work!("dcp_boot_retire"),
            crash_recovery_work <- new_work!("dcp_crash_recovery"),
        }),
        GFP_KERNEL,
    )?;
    let old = GLOBAL_FABRIC.lock().replace(fabric);
    drop(old);
    Ok(())
}

fn cancel_fabric_works(f: &DisplayFabric) {
    // SAFETY: both works are initialized in-place inside `DisplayFabric`.
    unsafe {
        let boot_work = <DisplayFabric as kernel::workqueue::HasWork<DisplayFabric>>::raw_get_work(
            f as *const DisplayFabric as *mut DisplayFabric,
        );
        kernel::bindings::cancel_delayed_work_sync(
            boot_work.cast::<kernel::bindings::delayed_work>(),
        );
        let crash_work =
            <DisplayFabric as kernel::workqueue::HasWork<DisplayFabric, 1>>::raw_get_work(
                f as *const DisplayFabric as *mut DisplayFabric,
            );
        kernel::bindings::cancel_work_sync(crash_work.cast::<kernel::bindings::work_struct>());
    }
}

/// Tears down the global [`DisplayFabric`] singleton during module exit.
pub(crate) fn exit_fabric() {
    let fabric = GLOBAL_FABRIC.lock().take();
    if let Some(fabric) = fabric {
        // Cancel any pending fabric work items before dropping the card or
        // unloading the module text.
        cancel_fabric_works(&fabric);
        let kms_handle =
            core::mem::replace(&mut fabric.fast.lock().kms_handle, core::ptr::null_mut());
        let (debugfs, engines, ports) = {
            let mut st = fabric.state.lock();
            st.kms_bound = false;
            let dbg = st.debugfs.take();
            let engs = core::mem::take(&mut st.engines);
            let prts = core::mem::take(&mut st.ports);
            (dbg, engs, prts)
        };
        drop(debugfs);
        if !kms_handle.is_null() {
            // SAFETY: unregisters our DRM KMS card once outside fabric locks.
            unsafe { shim::appledrm_kms_unregister(kms_handle) };
        }
        revoke_all_leases(&fabric);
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
    {
        let FabricState { ports, xbar, .. } = &mut *st;
        for p in ports.iter() {
            if let Some(edge) = edge_for(&engine, p) {
                let _ = xbar.add_edge(edge);
            }
        }
    }
    drop(st);
    try_bind_kms();
    reconcile_waiting_ports(&f);
    Ok(())
}

/// Unregisters a Layer-1 [`DcpEngine`] on driver remove.
///
/// Acquires the routed port's `PortLock`, tears down and requeues the orphaned
/// route via `teardown_route()`, notifies DRM hotplug, and offers remaining
/// engines to waiting ports.
pub(crate) fn unregister_engine(id: EngineId) {
    if let Some(f) = fabric() {
        let (removed_eng, routed_port) = {
            let mut st = f.state.lock();
            let removed = st
                .engines
                .iter()
                .position(|e| e.id == id)
                .and_then(|idx| st.engines.remove(idx).ok());
            let routed = st.xbar.port_for_engine(id).and_then(|pid| {
                let lock = st
                    .ports
                    .iter()
                    .find(|p| p.port.id() == pid)
                    .map(|p| p.lock.clone())?;
                Some((pid, lock))
            });
            (removed, routed)
        };
        if let Some((pid, port_lock)) = routed_port {
            let tore_down = {
                let _guard = port_lock.lock();
                let snap = {
                    let st = f.state.lock();
                    if st.xbar.port_for_engine(id) == Some(pid) {
                        st.ports
                            .iter()
                            .find(|p| p.port.id() == pid)
                            .map(|rp| (rp.port.clone(), rp.active_max_lanes))
                    } else {
                        None
                    }
                };
                if let Some((port, lanes)) = snap {
                    let requeue = port.link_state().hpd || lanes != 0;
                    teardown_route(
                        &f,
                        pid,
                        &port,
                        removed_eng.as_ref(),
                        Some(id),
                        true,
                        requeue.then_some(lanes),
                    );
                    true
                } else {
                    false
                }
            };
            if tore_down {
                if let Some(kms) = KmsRef::from_fabric(&f) {
                    // SAFETY: `kms` holds a `drm_dev_get()` ref; schedules async hotplug work.
                    unsafe { shim::appledrm_kms_hotplug_event(kms.as_ptr(), pid.0) };
                }
            }
        }
        // Defensively revoke any lingering lease targeting this engine if it
        // was not routed when `unregister_engine` ran.
        let (revoked, n) = revoke_leases_matching(&f, None, Some(id));
        abort_flips_for_crtcs(&f, &revoked[..n]);
        drop(removed_eng);
        reconcile_waiting_ports(&f);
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
    let port_lock = PortLock::new()?;
    let mut st = f.state.lock();
    st.ports.push(
        RegisteredPort {
            port,
            phy,
            lock: port_lock,
            targets,
            active_max_lanes: 0,
        },
        GFP_KERNEL,
    )?;
    let rp_idx = st.ports.len() - 1;

    {
        let FabricState {
            engines,
            ports,
            xbar,
            ..
        } = &mut *st;
        let rp = &ports[rp_idx];
        for e in engines.iter() {
            if let Some(edge) = edge_for(e, rp) {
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
        dispatch_port_event(&f, id, PortEvent::Unplug);
        let removed = {
            let mut st = f.state.lock();
            if let Some(pos) = st.pending_hpd.iter().position(|(pid, _)| *pid == id) {
                let _ = st.pending_hpd.remove(pos);
            }
            st.ports
                .iter()
                .position(|p| p.port.id() == id)
                .and_then(|idx| st.ports.remove(idx).ok())
        };
        // Clear any lingering virtual CRTC lease referencing this port.
        let (revoked, n) = revoke_leases_matching(&f, Some(id), None);
        abort_flips_for_crtcs(&f, &revoked[..n]);
        // Revoke devm hardware handles and wait for port workers (backlight,
        // Type-C mux) outside fabric locks so they cannot deadlock or touch
        // freed devm resources if another Arc clone outlives unbind.
        if let Some(ref reg) = removed {
            reg.port.revoke();
        }
        drop(removed);
    }
}

/// Returns the number of virtual CRTCs advertised by the DRM card.
pub(crate) fn nr_crtcs() -> u32 {
    fabric()
        .map(|f| f.nr_crtcs.load(Ordering::Acquire))
        .unwrap_or(0)
}

/// Returns the conservative `PlaneCaps` shared by all registered engines.
pub(crate) fn default_plane_caps() -> Option<PlaneCaps> {
    let f = fabric()?;
    let st = f.state.lock();
    st.engines.first().map(|e| e.cfg.plane_caps)
}

/// Returns the per-port serialization lock for `id`.
pub(crate) fn port_lock_handle(id: PortId) -> Option<Arc<PortLock>> {
    let f = fabric()?;
    let st = f.state.lock();
    st.ports
        .iter()
        .find(|p| p.port.id() == id)
        .map(|p| p.lock.clone())
}

/// Installs the route-scoped CRTC <-> `(port, engine)` lease for `crtc_idx`
/// (called from `crtc_enable` ONLY after `enable_output()` succeeds).
///
/// Clears any prior slot targeting the same port or engine and drops all
/// replaced `Arc`s strictly outside the leaf spinlock.
pub(crate) fn bind_crtc_lease(
    crtc_idx: u32,
    port_id: PortId,
    port: Arc<dyn OutputPort>,
    engine: Arc<DcpEngine>,
) {
    let Some(f) = fabric() else {
        return;
    };
    let idx = crtc_idx as usize;
    if idx >= MAX_CRTCS {
        return;
    }
    let eid = engine.id;
    let mut evicted: [Option<CrtcLease>; MAX_CRTCS] = core::array::from_fn(|_| None);
    let mut evicted_len = 0usize;
    {
        let mut fast = f.fast.lock();
        for (i, slot) in fast.leases.iter_mut().enumerate() {
            let conflict = i == idx
                || slot
                    .as_ref()
                    .is_some_and(|l| l.port_id == port_id || l.engine.id == eid);
            if conflict {
                if let Some(old) = slot.take() {
                    evicted[evicted_len] = Some(old);
                    evicted_len += 1;
                }
            }
        }
        fast.leases[idx] = Some(CrtcLease {
            port_id,
            port,
            engine,
        });
    }
    drop(evicted);
}

/// Revokes the active CRTC lease at `crtc_idx` if it matches `port_id`
/// (called from `crtc_disable`), returning the leased `(engine, port)` so
/// callers can quiesce the engine and drop `Arc`s outside the spinlock.
pub(crate) fn revoke_crtc_lease(
    crtc_idx: u32,
    port_id: PortId,
) -> Option<(Arc<DcpEngine>, Arc<dyn OutputPort>)> {
    let f = fabric()?;
    let idx = crtc_idx as usize;
    if idx >= MAX_CRTCS {
        return None;
    }
    let taken = {
        let mut fast = f.fast.lock();
        if fast.leases[idx]
            .as_ref()
            .is_some_and(|l| l.port_id == port_id)
        {
            fast.leases[idx].take()
        } else {
            None
        }
    };
    taken.map(|l| (l.engine, l.port))
}

/// Resolves the active `(DcpEngine, OutputPort)` lease for `(crtc_idx, port_id)`
/// exclusively under the leaf spinlock (per-frame `crtc_flush` fast path).
pub(crate) fn lease_for_crtc(
    crtc_idx: u32,
    port_id: PortId,
) -> Option<(Arc<DcpEngine>, Arc<dyn OutputPort>)> {
    let f = fabric()?;
    let idx = crtc_idx as usize;
    if idx >= MAX_CRTCS {
        return None;
    }
    let fast = f.fast.lock();
    let lease = fast.leases[idx].as_ref()?;
    if lease.port_id != port_id {
        return None;
    }
    Some((lease.engine.clone(), lease.port.clone()))
}

/// Resolves the active leased `DcpEngine` for `port_id` under the leaf
/// spinlock (per-frame VRR interval lookup without `fabric.state`).
pub(crate) fn leased_engine_for_port(port_id: PortId) -> Option<Arc<DcpEngine>> {
    let f = fabric()?;
    let fast = f.fast.lock();
    fast.leases
        .iter()
        .find_map(|slot| {
            let l = slot.as_ref()?;
            if l.port_id == port_id {
                Some(l.engine.clone())
            } else {
                None
            }
        })
}

/// Revokes every CRTC lease matching `port_id` or `engine_id`, dropping all
/// revoked `Arc`s outside the leaf spinlock, and returns the revoked CRTC
/// indices.
fn revoke_leases_matching(
    f: &DisplayFabric,
    port_id: Option<PortId>,
    engine_id: Option<EngineId>,
) -> ([u32; MAX_CRTCS], usize) {
    let mut dropped: [Option<CrtcLease>; MAX_CRTCS] = core::array::from_fn(|_| None);
    let mut crtcs = [0u32; MAX_CRTCS];
    let mut count = 0usize;
    {
        let mut fast = f.fast.lock();
        for (i, slot) in fast.leases.iter_mut().enumerate() {
            let matches = slot.as_ref().is_some_and(|l| {
                port_id.is_some_and(|pid| l.port_id == pid)
                    || engine_id.is_some_and(|eid| l.engine.id == eid)
            });
            if matches {
                dropped[count] = slot.take();
                crtcs[count] = i as u32;
                count += 1;
            }
        }
    }
    drop(dropped);
    (crtcs, count)
}

/// Revokes all active CRTC leases during card/module teardown, dropping `Arc`s
/// outside the leaf spinlock.
fn revoke_all_leases(f: &DisplayFabric) {
    let mut dropped: [Option<CrtcLease>; MAX_CRTCS] = core::array::from_fn(|_| None);
    {
        let mut fast = f.fast.lock();
        for (dst, src) in dropped.iter_mut().zip(fast.leases.iter_mut()) {
            *dst = src.take();
        }
    }
    drop(dropped);
}

/// Drains/aborts any in-flight flip event on the given virtual CRTC indices.
fn abort_flips_for_crtcs(f: &DisplayFabric, crtcs: &[u32]) {
    if crtcs.is_empty() {
        return;
    }
    let Some(kms) = KmsRef::from_fabric(f) else {
        return;
    };
    for &cidx in crtcs {
        // SAFETY: `kms` holds a `drm_dev_get()` ref and C shim guards with `drm_dev_enter`.
        unsafe { shim::appledrm_kms_crtc_abort_flip(kms.as_ptr(), cidx) };
    }
}

/// Resolves the virtual CRTC index currently leasing `port_id`, if any.
fn crtc_for_port(f: &DisplayFabric, port_id: PortId) -> Option<u32> {
    let fast = f.fast.lock();
    fast.leases
        .iter()
        .position(|slot| slot.as_ref().is_some_and(|l| l.port_id == port_id))
        .map(|i| i as u32)
}

/// Resolves `engine_id -> (active virtual CRTC index, KmsRef)` under the single
/// leaf spinlock, avoiding `fabric.state` on the per-frame RX/trace paths.
fn crtc_and_kms_for_engine(f: &DisplayFabric, engine_id: EngineId) -> Option<(u32, KmsRef)> {
    let fast = f.fast.lock();
    let crtc_idx = fast
        .leases
        .iter()
        .position(|slot| slot.as_ref().is_some_and(|l| l.engine.id == engine_id))?
        as u32;
    let kms = KmsRef::from_ptr(fast.kms_handle)?;
    Some((crtc_idx, kms))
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
    let eid = st.xbar.engine_for_port(port_id)?;
    st.engines.iter().find(|e| e.id == eid).cloned()
}

/// Handles a live hotplug or HPD-IRQ event reported by a Layer-2 physical port.
pub(crate) fn notify_port_event(port_id: PortId, hpd: bool, irq: bool, dp_max_lanes: u32) {
    let Some(f) = fabric() else {
        return;
    };
    let event = if !hpd {
        PortEvent::Unplug
    } else if irq {
        PortEvent::HpdIrq
    } else {
        let already_routed_mode = {
            let st = f.state.lock();
            let routed = st.xbar.engine_for_port(port_id).is_some();
            let prev = st
                .ports
                .iter()
                .find(|p| p.port.id() == port_id)
                .map(|p| p.active_max_lanes)
                .unwrap_or(0);
            if routed && prev != 0 && dp_max_lanes != 0 && prev != dp_max_lanes {
                Some(dp_max_lanes)
            } else {
                None
            }
        };
        if let Some(lanes) = already_routed_mode {
            PortEvent::LaneConfigChanged { max_lanes: lanes }
        } else {
            PortEvent::Plug {
                max_lanes: dp_max_lanes,
            }
        }
    };
    dispatch_port_event(&f, port_id, event);
}

/// Returns `true` if `eid` currently has no active crossbar route.
fn is_engine_unrouted(f: &DisplayFabric, eid: EngineId) -> bool {
    f.state.lock().xbar.port_for_engine(eid).is_none()
}

/// Blanks `engine` (if given), aborts the in-flight flips of the `revoked`
/// CRTC(s) and disconnects the DPTX link, in that order. The caller holds the
/// `PortLock` and has already revoked the CRTC lease(s).
///
/// - The flips are aborted after blanking, because completing a flip lets KMS
///   unmap the previous framebuffer, which firmware must no longer scan out.
/// - They are aborted before the DPTX calls, because firmware can take seconds
///   to answer those and a commit that includes other CRTCs waits for the flip.
///
/// One abort is enough: `crtc_flush` publishes its event before it looks up the
/// lease, so a flush that still found the lease is covered here and a later one
/// completes its own event.
fn quiesce_engine_and_abort_flips(
    f: &DisplayFabric,
    engine: Option<&Arc<DcpEngine>>,
    revoked: &[u32],
) {
    if let Some(eng) = engine {
        eng.disable_output();
    }
    abort_flips_for_crtcs(f, revoked);
    if let Some(eng) = engine {
        eng.detach_dptx_phy();
        eng.iomfb.mark_disconnected();
    }
}

/// Tears down an active crossbar route for `port_id` while holding its
/// `PortLock`, in strict race-free order:
///
/// 1. Revoke any CRTC lease matching `port_id` or `engine_id` under the leaf
///    spinlock (blocks new `crtc_flush` calls and prevents dual-CRTC aliasing).
/// 2. Quiesce the engine via [`quiesce_engine_and_abort_flips`] while it still
///    has its route, so no other port can steal it mid-teardown.
/// 3. Disconnect the crossbar mux and power down the PHY. The firmware shuts
///    the link down in step 2 and needs both until it has answered.
/// 4. Release the crossbar route back to the free pool last (and optionally
///    requeue `(port_id, max_lanes)` on `pending_hpd`).
fn teardown_route(
    f: &DisplayFabric,
    port_id: PortId,
    port: &Arc<dyn OutputPort>,
    engine: Option<&Arc<DcpEngine>>,
    engine_id: Option<EngineId>,
    quiesce_engine: bool,
    requeue_lanes: Option<u32>,
) {
    let eid = engine.map(|e| e.id).or(engine_id);
    // 1. Revoke CRTC lease(s) under leaf spinlock.
    let (revoked, n) = revoke_leases_matching(f, Some(port_id), eid);

    // 2. Quiesce the engine while the link still has its crossbar and PHY.
    quiesce_engine_and_abort_flips(f, engine.filter(|_| quiesce_engine), &revoked[..n]);

    // 3. Only now cut the crossbar and the PHY.
    let _ = port.sleep_phy();

    // 4. Release the crossbar route last.
    {
        let mut st = f.state.lock();
        let _ = st.xbar.release_route(port_id);
        if let Some(rp) = st.ports.iter_mut().find(|p| p.port.id() == port_id) {
            rp.active_max_lanes = 0;
        }
        if let Some(max_lanes) = requeue_lanes {
            if st.ports.iter().any(|p| p.port.id() == port_id)
                && !st.pending_hpd.iter().any(|(pid, _)| *pid == port_id)
            {
                let _ = st.pending_hpd.push((port_id, max_lanes), GFP_KERNEL);
            }
        }
    }
}

/// Cleans up a failed plug route while holding `port_id`'s `PortLock`:
/// tears down via [`teardown_route`] and retires `engine` if unrouted.
fn fail_route(
    f: &DisplayFabric,
    port_id: PortId,
    port: &Arc<dyn OutputPort>,
    engine: Option<&Arc<DcpEngine>>,
    max_lanes: u32,
    requeue: bool,
) {
    teardown_route(
        f,
        port_id,
        port,
        engine,
        None,
        false,
        requeue.then_some(max_lanes),
    );
    if let Some(eng) = engine {
        let eid = eng.id;
        if let Err(e) = eng.retire_if(|| is_engine_unrouted(f, eid)) {
            // Retiring a dead engine tears it down and reports `EIO`.
            if eng.is_usable() {
                pr_warn!(
                    "appledrm: engine {} retire on failed route failed: {:?}\n",
                    eid.0,
                    e
                );
            }
        }
    }
}

/// Dispatches a typed [`PortEvent`] serialized strictly by that port's own
/// [`PortLock`], never blocking flips or hotplugs on other ports.
fn dispatch_port_event(f: &DisplayFabric, port_id: PortId, event: PortEvent) {
    let Some(port_lock) = port_lock_handle(port_id) else {
        return;
    };
    let _guard = port_lock.lock();
    match event {
        PortEvent::Plug { max_lanes } => {
            let should_reconcile = handle_port_plug(f, port_id, max_lanes);
            drop(_guard);
            if should_reconcile {
                reconcile_waiting_ports(f);
            }
        }
        PortEvent::Unplug => {
            let freed_engine = handle_port_unplug(f, port_id);
            drop(_guard);
            if let Some(eid) = freed_engine {
                if !reconcile_waiting_ports(f) {
                    if let Some(eng) = get_engine(eid) {
                        if let Err(e) = eng.retire_if(|| is_engine_unrouted(f, eid)) {
                            pr_warn!(
                                "appledrm: engine {} retire on unplug failed: {:?}\n",
                                eid.0,
                                e
                            );
                        }
                    }
                }
            }
        }
        PortEvent::HpdIrq => {
            let should_reconcile = handle_port_hpd_irq(f, port_id);
            drop(_guard);
            if should_reconcile {
                reconcile_waiting_ports(f);
            }
        }
        PortEvent::LaneConfigChanged { max_lanes } => {
            let should_reconcile = handle_port_lane_change(f, port_id, max_lanes);
            drop(_guard);
            if should_reconcile {
                reconcile_waiting_ports(f);
            }
        }
    }
}

/// Attempts to claim an engine, wake PHY, select xbar mux, and boot the engine
/// for `port_id` (caller holds `port_id`'s `PortLock`). Returns `true` if a
/// claimed route failed and was cleaned up via `fail_route()` (so the caller
/// may run `reconcile_waiting_ports()` after dropping `PortLock`).
fn handle_port_plug(f: &DisplayFabric, port_id: PortId, max_lanes: u32) -> bool {
    let claim = {
        let mut st = f.state.lock();
        if let Some(pos) = st.pending_hpd.iter().position(|(pid, _)| *pid == port_id) {
            let _ = st.pending_hpd.remove(pos);
        }
        let Some(rp) = st.ports.iter().find(|p| p.port.id() == port_id) else {
            return false;
        };
        let port = rp.port.clone();
        let phy = rp.phy.clone();
        if st.xbar.engine_for_port(port_id).is_some() {
            return false;
        }
        // Only prefer an iBoot-lit engine while it is still awaiting initial boot handoff.
        let preferred_engine = st
            .engines
            .iter()
            .find(|e| e.is_unadopted_iboot_active())
            .map(|e| e.id);
        let FabricState {
            engines,
            xbar,
            pending_hpd,
            ..
        } = &mut *st;
        match xbar.claim_route(port_id, preferred_engine, |eid| {
            engines
                .iter()
                .find(|e| e.id == eid)
                .map(|e| e.is_usable())
                .unwrap_or(false)
        }) {
            Ok(route) => {
                let eng = engines.iter().find(|e| e.id == route.engine).cloned();
                Ok((port, phy, route, eng))
            }
            Err(e) if e == EBUSY => {
                if !pending_hpd.iter().any(|(pid, _)| *pid == port_id) {
                    let _ = pending_hpd.push((port_id, max_lanes), GFP_KERNEL);
                }
                Err(EBUSY)
            }
            Err(e) => Err(e),
        }
    };

    match claim {
        Ok((port, phy, route, eng)) => {
            if let Err(e) = port.wake_phy() {
                pr_err!("appledrm: port {} wake_phy failed: {:?}\n", port_id.0, e);
                fail_route(f, port_id, &port, eng.as_ref(), max_lanes, true);
                return true;
            }
            if let Err(e) = port.select_xbar_mux(route.ufp_index) {
                pr_err!(
                    "appledrm: port {} select_xbar_mux({}) failed: {:?}\n",
                    port_id.0,
                    route.ufp_index,
                    e
                );
                fail_route(f, port_id, &port, eng.as_ref(), max_lanes, true);
                return true;
            }
            let Some(eng) = eng else {
                fail_route(f, port_id, &port, None, max_lanes, true);
                return true;
            };
            if let Err(e) = eng.wake_and_boot_with_phy(phy.map(|p| (p, route.ufp_index))) {
                pr_err!(
                    "appledrm: engine {} wake_and_boot_with_phy failed: {:?}\n",
                    route.engine.0,
                    e
                );
                fail_route(f, port_id, &port, Some(&eng), max_lanes, true);
                return true;
            }
            {
                let mut st = f.state.lock();
                if let Some(rp) = st.ports.iter_mut().find(|p| p.port.id() == port_id) {
                    rp.active_max_lanes = max_lanes;
                }
            }
            if let Some(kms) = KmsRef::from_fabric(f) {
                // SAFETY: `kms` holds a `drm_dev_get()` ref; `hotplug_event` only
                // schedules async work (never takes DRM modeset locks).
                unsafe { shim::appledrm_kms_hotplug_event(kms.as_ptr(), port_id.0) };
            }
            false
        }
        Err(e) if e == EBUSY => {
            pr_info!(
                "appledrm: port {} queued in pending-HPD wait list (all engines busy)\n",
                port_id.0
            );
            false
        }
        Err(e) => {
            pr_warn!(
                "appledrm: port {} claim_route failed: {:?}\n",
                port_id.0,
                e
            );
            false
        }
    }
}

fn handle_port_hpd_irq(f: &DisplayFabric, port_id: PortId) -> bool {
    let Some(eng) = engine_for_port(port_id) else {
        // Short pulse on an unrouted port: treat as plug attempt.
        let lanes = get_port(port_id)
            .map(|p| p.link_state().dp_max_lanes)
            .unwrap_or(0);
        return handle_port_plug(f, port_id, lanes);
    };
    if let (Some(dptx), Some(ep)) = (
        eng.dptx.as_ref(),
        eng.afk_endpoint(eng.cfg.dptx_endpoint),
    ) {
        if let Err(e) = dptx.hpd_irq(ep) {
            pr_warn!(
                "appledrm: port {} engine {} HPD_IRQ failed: {:?}\n",
                port_id.0,
                eng.id.0,
                e
            );
        }
    }
    false
}

fn handle_port_lane_change(f: &DisplayFabric, port_id: PortId, max_lanes: u32) -> bool {
    if let Some(eng) = engine_for_port(port_id) {
        pr_info!(
            "appledrm: port {} DP max lanes changed (-> {}), reconnecting engine {}\n",
            port_id.0,
            max_lanes,
            eng.id.0
        );
        // 1. Revoke CRTC lease(s) before blanking/reattaching so no flips hit
        //    the unconfigured engine until userspace re-modesets.
        let (revoked, n) = revoke_leases_matching(f, Some(port_id), Some(eng.id));
        // 2. Quiesce engine while keeping the crossbar route.
        quiesce_engine_and_abort_flips(f, Some(&eng), &revoked[..n]);
        let (phy, ufp) = {
            let st = f.state.lock();
            let phy = st
                .ports
                .iter()
                .find(|p| p.port.id() == port_id)
                .and_then(|p| p.phy.clone());
            // Keep existing route; re-attach PHY with same ufp_index.
            let ufp = st
                .ports
                .iter()
                .find(|p| p.port.id() == port_id)
                .and_then(|rp| edge_for(&eng, rp))
                .map(|e| e.ufp_index)
                .unwrap_or(0);
            (phy, ufp)
        };
        if let Some(p) = phy {
            if let Err(e) = eng.attach_dptx_phy(p, ufp) {
                pr_warn!(
                    "appledrm: port {} lane-change reattach failed: {:?}\n",
                    port_id.0,
                    e
                );
            }
        }
        {
            let mut st = f.state.lock();
            if let Some(rp) = st.ports.iter_mut().find(|p| p.port.id() == port_id) {
                rp.active_max_lanes = max_lanes;
            }
        }
        if let Some(kms) = KmsRef::from_fabric(f) {
            // SAFETY: `kms` holds a `drm_dev_get()` ref; schedules async hotplug work.
            unsafe { shim::appledrm_kms_hotplug_event(kms.as_ptr(), port_id.0) };
        }
        false
    } else {
        handle_port_plug(f, port_id, max_lanes)
    }
}

/// Tears down an active route on unplug and returns the freed `EngineId`, if any.
fn handle_port_unplug(f: &DisplayFabric, port_id: PortId) -> Option<EngineId> {
    let (port, old_eid, eng) = {
        let mut st = f.state.lock();
        if let Some(pos) = st.pending_hpd.iter().position(|(pid, _)| *pid == port_id) {
            let _ = st.pending_hpd.remove(pos);
        }
        if let Some(rp) = st.ports.iter_mut().find(|p| p.port.id() == port_id) {
            rp.active_max_lanes = 0;
        }
        let port = st
            .ports
            .iter()
            .find(|p| p.port.id() == port_id)
            .map(|p| p.port.clone());
        // Keep the crossbar route until teardown finishes quiescing the engine (M-6).
        let old_eid = st.xbar.engine_for_port(port_id);
        let eng = old_eid.and_then(|eid| st.engines.iter().find(|e| e.id == eid).cloned());
        (port, old_eid, eng)
    };
    let Some(port) = port else {
        return None;
    };

    if let Some(eid) = old_eid {
        teardown_route(f, port_id, &port, eng.as_ref(), Some(eid), true, None);
        if let Some(kms) = KmsRef::from_fabric(f) {
            // SAFETY: `kms` holds a `drm_dev_get()` ref; schedules async hotplug work.
            unsafe { shim::appledrm_kms_hotplug_event(kms.as_ptr(), port_id.0) };
        }
        return Some(eid);
    }

    // Even without an active route, defensively revoke any lingering lease.
    let (revoked, n) = revoke_leases_matching(f, Some(port_id), None);
    abort_flips_for_crtcs(f, &revoked[..n]);
    if let Some(kms) = KmsRef::from_fabric(f) {
        // SAFETY: `kms` holds a `drm_dev_get()` ref; schedules async hotplug work.
        unsafe { shim::appledrm_kms_hotplug_event(kms.as_ptr(), port_id.0) };
    }
    None
}

/// Offers any newly free/healthy engines to ports waiting in `pending_hpd`.
/// Runs iteratively (never recursively), attempts each waiting port at most
/// once per pass (preventing spin loops on persistently failing mux/PHY), and
/// acquires each waiting port's `PortLock` outside `f.state`. Returns `true`
/// if at least one port was promoted onto an engine.
fn reconcile_waiting_ports(f: &DisplayFabric) -> bool {
    let mut promoted_any = false;
    let mut attempted = [None::<PortId>; MAX_PORTS];
    let mut attempted_len = 0usize;
    loop {
        let candidate = {
            let mut st = f.state.lock();
            let FabricState {
                engines,
                pending_hpd,
                xbar,
                ..
            } = &mut *st;
            let mut found = None;
            let mut idx = 0usize;
            while idx < pending_hpd.len() {
                let (wpid, wlanes) = pending_hpd[idx];
                if attempted[..attempted_len].contains(&Some(wpid)) {
                    idx += 1;
                    continue;
                }
                let has_free_eng = engines.iter().any(|e| {
                    xbar.can_route(wpid, e.id)
                        && xbar.port_for_engine(e.id).is_none()
                        && e.is_usable()
                });
                if has_free_eng {
                    found = Some((wpid, wlanes));
                    let _ = pending_hpd.remove(idx);
                    break;
                }
                idx += 1;
            }
            found
        };
        let Some((wpid, wlanes)) = candidate else {
            break;
        };
        if attempted_len < MAX_PORTS {
            attempted[attempted_len] = Some(wpid);
            attempted_len += 1;
        }
        let Some(port_lock) = port_lock_handle(wpid) else {
            continue;
        };
        pr_info!("appledrm: promoting waiting port {}\n", wpid.0);
        let _guard = port_lock.lock();
        let failed = handle_port_plug(f, wpid, wlanes);
        if !failed {
            promoted_any = true;
        }
    }
    promoted_any
}

/// Delivers a staged panel brightness when no frame is being presented
/// (delayed backlight worker): commits the virtual CRTC currently driving `port_id`.
///
/// Returns `0` when delivered or already consumed by a compositor flip, or
/// `-EBUSY` if a non-blocking commit collided with an in-flight flip and the
/// brightness update is still pending.
pub(crate) fn flush_port_brightness(port_id: PortId) -> c_int {
    let Some(f) = fabric() else {
        return 0;
    };
    let Some((crtc_idx, port, kms)) = ({
        let fast = f.fast.lock();
        if fast.kms_handle.is_null() {
            None
        } else {
            fast.leases.iter().enumerate().find_map(|(i, slot)| {
                let l = slot.as_ref()?;
                if l.port_id == port_id {
                    let kms = KmsRef::from_ptr(fast.kms_handle)?;
                    Some((i as u32, l.port.clone(), kms))
                } else {
                    None
                }
            })
        }
    }) else {
        return 0;
    };
    if !port.has_pending_brightness() {
        return 0;
    }
    // SAFETY: `kms` holds a `drm_dev_get()` ref and `commit_crtc` is fenced by `drm_dev_enter`.
    let ret = unsafe { shim::appledrm_kms_commit_crtc(kms.as_ptr(), crtc_idx) };
    if ret == -(kernel::bindings::EBUSY as i32) {
        return if port.has_pending_brightness() { ret } else { 0 };
    }
    if ret < 0 && ret != -(kernel::bindings::ENOLINK as i32) {
        pr_warn!(
            "appledrm: port {} brightness commit failed: {}\n",
            port_id.0,
            ret
        );
    }
    0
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
    let port_id = f
        .state
        .lock()
        .xbar
        .port_for_engine(engine_id)
        .map(|p| p.0)
        .unwrap_or(u32::MAX);
    if let Some(kms) = KmsRef::from_fabric(&f) {
        // SAFETY: `kms` holds a `drm_dev_get()` ref; triggers async hotplug work.
        unsafe { shim::appledrm_kms_hotplug_event(kms.as_ptr(), port_id) };
    }
}

/// Reports that firmware published new timing modes or a new refresh range.
pub(crate) fn notify_vrr_caps_changed() {
    let Some(f) = fabric() else {
        return;
    };
    let Some(kms) = KmsRef::from_fabric(&f) else {
        return;
    };
    // SAFETY: `kms` holds a `drm_dev_get()` ref; only schedules work.
    unsafe { shim::appledrm_kms_vrr_caps_changed(kms.as_ptr()) };
}

/// Pushes firmware `M3TimingParameters` (`display-lead-time-nclks`,
/// `subframe-duration-nclks`) to the active virtual CRTC leasing `engine_id`.
pub(crate) fn notify_engine_timing_params(
    engine_id: EngineId,
    lead_nclks: u64,
    period_nclks: u64,
) {
    let Some(f) = fabric() else {
        return;
    };
    let Some((crtc_idx, kms)) = crtc_and_kms_for_engine(&f, engine_id) else {
        return;
    };
    // SAFETY: `kms` holds a `drm_dev_get()` ref and C shim guards with `drm_dev_enter`.
    unsafe {
        shim::appledrm_kms_update_timing(kms.as_ptr(), crtc_idx, lead_nclks, period_nclks);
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
    let Some((crtc_idx, kms)) = crtc_and_kms_for_engine(&f, engine_id) else {
        return;
    };
    // SAFETY: `kms` holds a `drm_dev_get()` ref and C shim guards with `drm_dev_enter`.
    unsafe {
        shim::appledrm_kms_trace_swap_submit(
            kms.as_ptr(),
            crtc_idx,
            swap_id,
            start_ticks,
            submit_ticks,
            ack_ticks,
        );
    }
}

/// Handles a hardware swap completion (`D590`/`D594`) carrying 24 MHz DCP
/// firmware receipt (`clock0`) and VBI presentation (`clock2`) timestamps,
/// delivering vblank/flip completion via the leaf-spinlock CRTC<->engine lease.
pub(crate) fn notify_engine_swap_complete(
    engine_id: EngineId,
    swap_id: u32,
    clock0_ticks: u64,
    clock2_ticks: u64,
) {
    let Some(f) = fabric() else {
        return;
    };
    let Some((crtc_idx, kms)) = crtc_and_kms_for_engine(&f, engine_id) else {
        return;
    };
    let (present_ns, from_hw_ts, counter_ticks) = kms::fw_ts_to_ktime_ns(clock2_ticks);
    // SAFETY: `kms` holds a `drm_dev_get()` ref and C shim guards with `drm_dev_enter`.
    unsafe {
        shim::appledrm_kms_deliver_vblank(
            kms.as_ptr(),
            crtc_idx,
            swap_id,
            present_ns,
            from_hw_ts,
            counter_ticks,
            clock0_ticks,
            clock2_ticks,
        );
    }
}

/// Escalates an IOMFB RPC timeout into engine `Dead(RpcTimeout)` state.
pub(crate) fn notify_engine_rpc_timeout(engine_id: EngineId) {
    if let Some(eng) = get_engine(engine_id) {
        eng.record_async_failure(FailKind::RpcTimeout);
    }
    notify_engine_crashed(engine_id);
}

/// Escalates a terminal AFK endpoint failure into engine `Dead(EndpointDead)` state.
pub(crate) fn notify_engine_endpoint_dead(engine_id: EngineId) {
    if let Some(eng) = get_engine(engine_id) {
        eng.record_async_failure(FailKind::EndpointDead);
    }
    notify_engine_crashed(engine_id);
}

/// Standard KMS containment on mid-scanout engine crash (safe to call from
/// `txn` / `power_lock` / `PortLock` / RTKit callback contexts):
/// 1. Immediately revoke any CRTC lease targeting `engine_id` and abort/drain
///    any stuck pending flip event (keeping the hrtimer free-running).
/// 2. Queue the asynchronous `crash_recovery_work` item on `DisplayFabric` to
///    acquire `PortLock`, quiesce and release the failed route, power down the
///    dead engine, and notify userspace via hotplug.
pub(crate) fn notify_engine_crashed(engine_id: EngineId) {
    let Some(f) = fabric() else {
        return;
    };
    let (revoked, n) = revoke_leases_matching(&f, None, Some(engine_id));
    abort_flips_for_crtcs(&f, &revoked[..n]);
    {
        let mut st = f.state.lock();
        if !st.pending_crash_engines.contains(&engine_id) {
            let _ = st.pending_crash_engines.push(engine_id, GFP_KERNEL);
        }
    }
    let _ = workqueue::system_dfl().enqueue::<_, 1>(f);
}

/// Asynchronous coordinator-owned dead-engine teardown worker.
///
/// Contains a crashed engine without trying to hot-failover live outputs:
/// tears down its crossbar route (if any), stops/powers down the dead engine so
/// Linux stays responsive, and emits a normal connector hotplug event so
/// userspace drops the dead output (a cable replug will route to a healthy
/// engine through normal hotplug).
fn run_crash_recovery(f: &DisplayFabric) {
    loop {
        let engine_id = {
            let mut st = f.state.lock();
            if st.pending_crash_engines.is_empty() {
                break;
            }
            match st.pending_crash_engines.remove(0) {
                Ok(eid) => eid,
                Err(_) => break,
            }
        };

        let (eng, port_info) = {
            let st = f.state.lock();
            let eng = st.engines.iter().find(|e| e.id == engine_id).cloned();
            let port_info = st.xbar.port_for_engine(engine_id).and_then(|pid| {
                let lock = st
                    .ports
                    .iter()
                    .find(|p| p.port.id() == pid)
                    .map(|p| p.lock.clone())?;
                Some((pid, lock))
            });
            (eng, port_info)
        };

        let mut notify_port: Option<(KmsRef, PortId)> = None;
        if let Some((pid, port_lock)) = port_info {
            let _guard = port_lock.lock();
            let port = {
                let st = f.state.lock();
                if st.xbar.port_for_engine(engine_id) != Some(pid) {
                    None
                } else {
                    st.ports
                        .iter()
                        .find(|p| p.port.id() == pid)
                        .map(|rp| rp.port.clone())
                }
            };
            if let Some(port) = port {
                teardown_route(f, pid, &port, eng.as_ref(), Some(engine_id), true, None);
                if let Some(kms) = KmsRef::from_fabric(f) {
                    notify_port = Some((kms, pid));
                }
            }
        }

        // Power down the dead engine cleanly now that its route has been released.
        if let Some(ref e) = eng {
            if let Err(err) = e.retire_if(|| is_engine_unrouted(f, engine_id)) {
                if err != EIO {
                    pr_warn!(
                        "appledrm: crashed engine {} teardown failed: {:?}\n",
                        engine_id.0,
                        err
                    );
                }
            }
        }

        if let Some((kms, pid)) = notify_port {
            pr_warn!(
                "appledrm: engine {} crashed on port {}; output detached\n",
                engine_id.0,
                pid.0
            );
            // SAFETY: notifies userspace that the dead engine's port is gone.
            unsafe { shim::appledrm_kms_hotplug_event(kms.as_ptr(), pid.0) };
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
        if st.kms_bound || st.parent_dev.is_null() || st.engines.is_empty() {
            return;
        }

        let mut topo = KmsTopology::default();
        let raw_crtcs = st.engines.len() as u32;
        let nr_crtcs = if st.max_active_displays > 0 {
            raw_crtcs.min(st.max_active_displays)
        } else {
            raw_crtcs
        }
        .min(MAX_CRTCS as u32)
        .max(1);
        topo.nr_crtcs = nr_crtcs;
        topo.planes_per_crtc = st
            .engines
            .iter()
            .map(|e| e.cfg.plane_caps.max_planes as u32)
            .min()
            .unwrap_or(4);

        let all_crtcs_mask = (1u32 << nr_crtcs) - 1;
        let has_internal = st.ports.iter().any(|p| p.port.has_fixed_sink());
        let ext_crtcs_mask = if has_internal && nr_crtcs > 1 {
            all_crtcs_mask & !1u32
        } else {
            all_crtcs_mask
        };

        let nports = st.ports.len().min(MAX_PORTS);
        topo.nr_ports = nports as u32;
        let mut initial_hpd_ports = KVec::new();
        for i in 0..nports {
            let p = &st.ports[i].port;
            let (w_mm, h_mm) = p.panel_size_mm().unwrap_or((0, 0));
            let possible_crtcs = if p.has_fixed_sink() {
                1u32 << 0
            } else {
                ext_crtcs_mask
            };
            topo.ports[i] = KmsPortInfo {
                port_id: p.id().0,
                connector_type: p.connector_type() as u32,
                possible_crtcs,
                width_mm: w_mm,
                height_mm: h_mm,
            };
            let ls = p.link_state();
            if ls.hpd {
                let _ = initial_hpd_ports
                    .push((p.id(), ls.dp_max_lanes, p.has_fixed_sink()), GFP_KERNEL);
            }
        }
        (st.parent_dev, topo, initial_hpd_ports)
    };

    f.nr_crtcs.store(topo.nr_crtcs, Ordering::Release);

    // Call `appledrm_kms_register` OUTSIDE `f.state` lock because userspace can
    // call into Rust (`connector_detect` / `get_modes`) as soon as it registers.
    // SAFETY: `parent_dev` is the bound `apple,display-subsystem` platform device.
    let mut handle = core::ptr::null_mut();
    let ret = unsafe { shim::appledrm_kms_register(parent_dev, &topo, &mut handle) };
    if ret == 0 && !handle.is_null() {
        let dbg = create_debugfs().ok();
        {
            let mut st = f.state.lock();
            st.kms_bound = true;
            st.debugfs = dbg;
        }
        f.fast.lock().kms_handle = handle;
        pr_info!(
            "appledrm: registered Rust DCP DRM card ({} virtual CRTCs, {} ports, headless-ready)\n",
            topo.nr_crtcs,
            topo.nr_ports
        );
    } else {
        pr_err!("appledrm: appledrm_kms_register failed: {}\n", ret);
        return;
    }

    // Start the engines of built-in panels before the in-kernel clients: those
    // enable the panel immediately, which needs a routed engine and its modes.
    // Other sinks can take seconds to train and reach the clients by hotplug.
    for &(pid, max_lanes, _) in initial_hpd_ports.iter().filter(|p| p.2) {
        notify_port_event(pid, true, false, max_lanes);
    }
    if let Some(kms) = KmsRef::from_fabric(&f) {
        // SAFETY: `kms` holds a `drm_dev_get()` ref and C shim guards with `drm_dev_enter`.
        unsafe { shim::appledrm_kms_client_setup(kms.as_ptr()) };
    }
    for &(pid, max_lanes, _) in initial_hpd_ports.iter().filter(|p| !p.2) {
        notify_port_event(pid, true, false, max_lanes);
    }

    // Schedule asynchronous post-boot retirement of any unrouted engines once
    // initial Type-C PD / HPD notifications settle (never blocks `do_initcalls()`).
    let _ = workqueue::system_dfl().enqueue_delayed(f, msecs_to_jiffies(1500));
}

/// Retires the engines left unrouted once the initial hotplug state has
/// settled, so that their power domains and votes are dropped.
fn retire_idle_engines(f: &DisplayFabric) {
    let mut idle_engines = {
        let st = f.state.lock();
        let mut v = KVec::new();
        for e in st.engines.iter() {
            if st.xbar.port_for_engine(e.id).is_none() {
                let _ = v.push(e.clone(), GFP_KERNEL);
            }
        }
        v
    };
    idle_engines
        .as_mut_slice()
        .sort_unstable_by_key(|e| (e.cfg.boot_retire_rank, e.id.0));
    for eng in idle_engines.iter() {
        let eid = eng.id;
        // Re-check atomically under `eng.power_lock` in case a hotplug claimed
        // this engine meanwhile.
        if let Err(e) = eng.retire_if(|| is_engine_unrouted(f, eid)) {
            pr_warn!(
                "appledrm: boot retirement of idle engine {} failed: {:?}\n",
                eid.0,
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
        let Some(kms) = KmsRef::from_fabric(&f) else {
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
        let Some(kms) = KmsRef::from_fabric(&f) else {
            return Ok(());
        };
        // SAFETY: `kms` holds a `drm_dev_get()` ref and C shim guards with `drm_dev_enter`.
        kernel::error::to_result(unsafe { shim::appledrm_kms_resume(kms.as_ptr()) })
    }

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<Self::Data<'bound>, Error> + 'bound {
        let eng_table = <crate::engine::DcpEngineDriver as platform::Driver>::OF_ID_TABLE
            .map_or(core::ptr::null(), |t| t.as_ptr());
        let port_table = <DisplayPortDriver as platform::Driver>::OF_ID_TABLE
            .map_or(core::ptr::null(), |t| t.as_ptr());
        // SAFETY: `OF_ID_TABLE` pointers are static, sentinel-terminated `of_device_id` tables.
        let (expected_engines, expected_ports) = unsafe {
            (
                shim::appledrm_subsys_count_available_of(eng_table),
                shim::appledrm_subsys_count_available_of(port_table),
            )
        };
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
                st.max_active_displays = cap;
                st.xbar.set_max_active_displays(cap);
            }
        }
        try_bind_kms();
        Ok(DisplayFabricDriver)
    }
}

impl Drop for DisplayFabricDriver {
    fn drop(&mut self) {
        if let Some(f) = fabric() {
            cancel_fabric_works(&f);
            let kms_handle =
                core::mem::replace(&mut f.fast.lock().kms_handle, core::ptr::null_mut());
            let debugfs = {
                let mut st = f.state.lock();
                st.kms_bound = false;
                st.parent_dev = core::ptr::null_mut();
                st.debugfs.take()
            };
            drop(debugfs);
            if !kms_handle.is_null() {
                // SAFETY: unregisters the DRM card outside fabric locks.
                unsafe { shim::appledrm_kms_unregister(kms_handle) };
            }
            revoke_all_leases(&f);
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
///
/// Snapshots engine/port `Arc`s and crossbar routes under `f.state` and drops
/// `f.state` before querying `pm_summary()` (`power_lock`) so debugfs never
/// stalls fabric lookups or inverts `power_lock -> f.state`.
fn format_debug_status(w: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    let Some(f) = fabric() else {
        return writeln!(w, "fabric: uninitialized");
    };
    let (engines_snap, ports_snap, pending_len) = {
        let st = f.state.lock();
        let mut engs = KVec::new();
        for e in st.engines.iter() {
            let _ = engs.push((e.clone(), st.xbar.port_for_engine(e.id)), GFP_KERNEL);
        }
        let mut prts = KVec::new();
        for rp in st.ports.iter() {
            let _ = prts.push(
                (rp.port.clone(), st.xbar.engine_for_port(rp.port.id())),
                GFP_KERNEL,
            );
        }
        (engs, prts, st.pending_hpd.len())
    };
    writeln!(
        w,
        "engines={} ports={} pending_hpd={}",
        engines_snap.len(),
        ports_snap.len(),
        pending_len
    )?;
    if let Some((c028, r4000, r9c14, c020, c024)) =
        engines_snap.iter().find_map(|(e, _)| e.shared_pmgr_regs())
    {
        writeln!(
            w,
            "shared_pmgr: c028={:#x} 4000={:#x} 9c14={:#x} c020={:#x} c024={:#x}",
            c028, r4000, r9c14, c020, c024
        )?;
    }
    for (e, routed_port) in engines_snap.iter() {
        let (state, fe, cpu, pmp, sh, dart_off) = e.pm_summary();
        writeln!(
            w,
            "engine[{}] ({}): state={:?} connected={} powered={} fe={} cpu={} pmp={} shared_pmgr={} dart_off={} port={:?}",
            e.id.0,
            e.cfg.name,
            state,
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
    for (p, routed_eng) in ports_snap.iter() {
        let ls = p.link_state();
        let active_crtc = crtc_for_port(&f, p.id());
        writeln!(
            w,
            "port[{}] ({}, {:?}): hpd={} max_lanes={} crtc={:?} engine={:?}",
            p.id().0,
            p.name(),
            p.kind(),
            u8::from(ls.hpd),
            ls.dp_max_lanes,
            active_crtc,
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
/// `<engine_id> <wake|park|fault>`.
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
        _ => Err(EINVAL),
    }
}
