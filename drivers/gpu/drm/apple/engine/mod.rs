// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer 1: Self-contained `DcpEngine` platform driver.
//!
//! Each `DcpEngine` owns strictly its own coprocessor hardware:
//! - `coproc` (ASC) MMIO + `disp-*` MMIO physical register allowlist
//! - `dcp_dart` coherent DMA + optional `piodma` IOMMU device
//! - DT-driven `power-domains` (`"fe"`, `"cpu"`), `apple,pmp-report`, and `apple,display-shared-pmgr`
//! - `RtKit<DcpRtkitOps>` + `AfkEndpoint`s (`0x20..0x37`) + `IomfbCore`
//!
//! A `DcpEngine` has ZERO hardcoded ownership of HDMI, Type-C, or eDP physical
//! ports; the Layer-3 [`DisplayFabric`] coordinator dynamically routes ports
//! onto idle engines on hotplug and retires engines when disconnected.

pub(crate) mod iomfb;
pub(crate) mod lifecycle;
pub(crate) mod os_parser;

use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicU32, AtomicU8, Ordering};

use kernel::{
    c_str,
    clk::OptionalClk,
    device::{Core, Device},
    dma::{Device as DmaDevice, DmaMask},
    io::{mem::DevresExclusiveIoMem, Io, IoSysMap, Region, SysMem},
    of,
    platform,
    prelude::*,
    soc::apple::rtkit,
    sync::{aref::ARef, Arc, ArcBorrow, Mutex, SpinLock},
    time::{delay::fsleep, Delta},
};

use crate::common::mem::PhysRange;
use crate::config::ChipConfig;
use crate::coordinator;
use crate::engine::iomfb::{IomfbCore, SwapSubmission};
use crate::engine::lifecycle::{
    EnginePower, EngineState, EngineUsability, FailKind, MAX_RECOVERY_ATTEMPTS,
};
use crate::iface::ModeSelection;
use crate::shim::{self, PmHandles};
use crate::transport::{
    afk::{AfkEndpoint, AfkRingBuffer},
    av::{AvServiceHandler, DpavServHandler},
    dptx::{DptxPhyOps, DptxService},
    endpoints::{
        AV as AV_ENDPOINT, DCP_EXPERT as EXPERT_ENDPOINT, DISP0 as DISP0_ENDPOINT,
        DPAVCTRL as DPAVCTRL_ENDPOINT, DPAVSERV as DPAVSERV_ENDPOINT, DPDEV as DPDEV_ENDPOINT,
        DPSAC as DPSAC_ENDPOINT, EPIC25 as EPIC25_ENDPOINT, EPIC2C as EPIC2C_ENDPOINT,
        HDCP as HDCP_ENDPOINT, IOMFB as IOMFB_ENDPOINT, REMOTE_ALLOC as REMOTEALLOC_ENDPOINT,
        SYSTEM as SYSTEM_ENDPOINT,
    },
    system::{AuxEndpointHandler, IbootEndpointHandler, SystemEndpointHandler},
};
use crate::xbar::EngineId;

/// Coherent DMA or WC-remapped RTKit buffer implementing `rtkit::Buffer` for
/// RTKit system endpoints (crashlog, syslog, oslog, ioreport).
pub(crate) struct DcpRtkitBuf {
    dev_raw: *mut c_void,
    cpu_ptr: *mut u8,
    dva: u64,
    size: usize,
    is_mapped: bool,
}

// SAFETY: `DcpRtkitBuf` owns a unique coherent DMA or WC-remapped region freed on Drop.
unsafe impl Send for DcpRtkitBuf {}

impl rtkit::Buffer for DcpRtkitBuf {
    fn iova(&self) -> Result<usize> {
        Ok(self.dva as usize)
    }

    fn buf(&mut self) -> Result<IoSysMap<'_, Region>> {
        let region = Region::ptr_try_from_raw_parts_mut(self.cpu_ptr, self.size)?;
        // SAFETY: `cpu_ptr` is a valid coherent DMA or WC-remapped region of `self.size` bytes.
        Ok(IoSysMap::Sys(unsafe { SysMem::new(region) }))
    }
}

impl Drop for DcpRtkitBuf {
    fn drop(&mut self) {
        if !self.cpu_ptr.is_null() && self.size > 0 {
            if self.is_mapped {
                // SAFETY: unmaps WC region created by `appledrm_subsys_rtkit_map_iova`.
                unsafe { shim::appledrm_subsys_rtkit_unmap_iova(self.cpu_ptr) };
            } else {
                // SAFETY: frees coherent DMA buffer allocated via `dma_alloc`.
                unsafe {
                    shim::appledrm_subsys_dma_free(self.dev_raw, self.size, self.cpu_ptr, self.dva);
                }
            }
        }
    }
}

/// RTKit callback adapter binding `apple_rtkit` to one [`DcpEngine`].
pub(crate) struct DcpRtkitOps;

#[vtable]
impl rtkit::Operations for DcpRtkitOps {
    const QUIRKS: rtkit::Quirks = rtkit::Quirks::OSLOG_ACK;
    type Data = Arc<DcpEngine>;
    type Buffer = DcpRtkitBuf;

    fn crashed(data: ArcBorrow<'_, DcpEngine>, _crashlog: Option<&[u8]>) {
        pr_err!(
            "appledrm: engine {} ({}) RTKit crashed!\n",
            data.id.0,
            data.cfg.name
        );
        data.record_async_failure(FailKind::RtkitCrash);
        coordinator::notify_engine_crashed(data.id);
    }

    fn recv_message(data: ArcBorrow<'_, DcpEngine>, endpoint: u8, message: u64) {
        data.dispatch_rtkit_message(endpoint, message);
    }

    fn shmem_alloc(data: ArcBorrow<'_, DcpEngine>, size: usize) -> Result<DcpRtkitBuf> {
        let mut dva = 0u64;
        // SAFETY: `data.dev_raw` is valid for the lifetime of `DcpEngine`.
        let cpu_ptr = unsafe { shim::appledrm_subsys_dma_alloc(data.dev_raw, size, &mut dva) };
        if cpu_ptr.is_null() {
            return Err(ENOMEM);
        }
        Ok(DcpRtkitBuf {
            dev_raw: data.dev_raw,
            cpu_ptr,
            dva,
            size,
            is_mapped: false,
        })
    }

    fn shmem_map(data: ArcBorrow<'_, DcpEngine>, iova: usize, size: usize) -> Result<DcpRtkitBuf> {
        // SAFETY: `data.dev_raw` is valid for the lifetime of `DcpEngine`.
        let cpu_ptr =
            unsafe { shim::appledrm_subsys_rtkit_map_iova(data.dev_raw, iova as u64, size) };
        if cpu_ptr.is_null() {
            return Err(EINVAL);
        }
        Ok(DcpRtkitBuf {
            dev_raw: data.dev_raw,
            cpu_ptr,
            dva: iova as u64,
            size,
            is_mapped: true,
        })
    }
}

/// How long firmware gets to announce its sink after output power-on.
const SINK_ANNOUNCE_TIMEOUT_MS: u32 = 2000;

/// Send-side handle to the engine's RTKit client: null whenever no client
/// exists (before probe finishes and from shutdown on).
struct RtkitTxPtr(*const rtkit::RtKit<DcpRtkitOps>);

// SAFETY: the pointer is only dereferenced under `EngineTransportBridge::rtkit_tx`,
// and `RtKit` message sends are safe from any thread.
unsafe impl Send for RtkitTxPtr {}

/// Thin bridge giving `AfkEndpoint` and `IomfbCore` access to `DcpEngine`
/// without cyclic ownership loops.
#[pin_data]
pub(crate) struct EngineTransportBridge {
    engine_id: EngineId,
    dev_raw: *mut c_void,
    piodma_raw: *mut c_void,
    bw_scratch: Option<(u64, u32)>,
    clk_hz: u64,
    /// Every send holds this lock, and shutdown clears the pointer under it
    /// before destroying the client, so a sender never sees a dead client.
    #[pin]
    rtkit_tx: SpinLock<RtkitTxPtr>,
}

// SAFETY: `dev_raw` and `piodma_raw` remain valid while the owning `DcpEngine`
// platform device is bound.
unsafe impl Send for EngineTransportBridge {}
unsafe impl Sync for EngineTransportBridge {}

impl EngineTransportBridge {
    pub(crate) fn engine_id(&self) -> EngineId {
        self.engine_id
    }

    pub(crate) fn on_rpc_timeout(&self) {
        coordinator::notify_engine_rpc_timeout(self.engine_id);
    }

    pub(crate) fn on_endpoint_dead(&self) {
        coordinator::notify_engine_endpoint_dead(self.engine_id);
    }

    pub(crate) fn send_rtkit(&self, ep: u8, msg: u64) -> Result<()> {
        let tx = self.rtkit_tx.lock();
        if tx.0.is_null() {
            return Err(ENODEV);
        }
        // SAFETY: a non-null pointer names the live pinned client; it cannot be
        // destroyed while `rtkit_tx` is held (see `DcpEngine::shutdown`).
        let rtk = unsafe { &*tx.0 };
        rtk.send_message_shared(ep, msg, true)
    }

    fn set_rtkit(&self, rtk: *const rtkit::RtKit<DcpRtkitOps>) {
        self.rtkit_tx.lock().0 = rtk;
    }

    pub(crate) fn send(&self, ep: u8, msg: u64) -> Result<()> {
        self.send_rtkit(ep, msg)
    }

    pub(crate) fn alloc_ring(&self, size: usize) -> Result<AfkRingBuffer> {
        let mut dva = 0u64;
        // SAFETY: `self.dev_raw` is a valid bound platform `struct device *`.
        let cpu_ptr = unsafe { shim::appledrm_subsys_dma_alloc(self.dev_raw, size, &mut dva) };
        if cpu_ptr.is_null() {
            return Err(ENOMEM);
        }
        Ok(AfkRingBuffer {
            cpu_ptr,
            iova: dva,
            size,
            dev_raw: self.dev_raw,
        })
    }

    pub(crate) fn free_ring(&self, buf: AfkRingBuffer) {
        if !buf.cpu_ptr.is_null() && buf.size > 0 {
            // SAFETY: frees coherent DMA buffer allocated by `alloc_ring`.
            unsafe {
                shim::appledrm_subsys_dma_free(buf.dev_raw, buf.size, buf.cpu_ptr, buf.iova);
            }
        }
    }

    pub(crate) fn rtkit_send(&self, ep: u8, msg: u64) -> Result<()> {
        self.send_rtkit(ep, msg)
    }

    pub(crate) fn dma_alloc_dcp(&self, size: usize) -> Result<(*mut u8, u64)> {
        let mut dva = 0u64;
        // SAFETY: `self.dev_raw` is a valid bound platform `struct device *`.
        let cpu = unsafe { shim::appledrm_subsys_dma_alloc(self.dev_raw, size, &mut dva) };
        if cpu.is_null() {
            Err(ENOMEM)
        } else {
            Ok((cpu, dva))
        }
    }

    pub(crate) fn dma_free_dcp(&self, cpu_ptr: *mut u8, dva: u64, size: usize) {
        // SAFETY: frees coherent DMA buffer allocated by `dma_alloc_dcp`.
        unsafe { shim::appledrm_subsys_dma_free(self.dev_raw, size, cpu_ptr, dva) };
    }

    pub(crate) fn piodma_map(&self, cpu_ptr: *mut u8, dva: u64, size: usize) -> Result<(u64, bool)> {
        let mut iova = 0u64;
        let mut mapped = false;
        // SAFETY: `piodma_raw` (optional), `dev_raw`, and `cpu_ptr` are valid pointers.
        let ret = unsafe {
            shim::appledrm_subsys_piodma_map(
                self.piodma_raw,
                self.dev_raw,
                cpu_ptr,
                dva,
                size,
                &mut iova,
                &mut mapped,
            )
        };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok((iova, mapped))
        }
    }

    pub(crate) fn piodma_unmap(&self, dva: u64, size: usize) {
        // SAFETY: unmaps a buffer previously mapped via `piodma_map` into a distinct PIODMA domain.
        unsafe { shim::appledrm_subsys_piodma_unmap(self.piodma_raw, self.dev_raw, dva, size) };
    }

    pub(crate) fn bw_scratch_paddr(&self) -> Option<(u64, u32)> {
        self.bw_scratch
    }

    pub(crate) fn display_clock_hz(&self) -> u64 {
        self.clk_hz
    }

    pub(crate) fn read_dt_prop(&self, name: &str, out: &mut [u8]) -> Result<usize> {
        let mut cname = [0u8; 65];
        let n = name.len().min(64);
        cname[..n].copy_from_slice(&name.as_bytes()[..n]);
        cname[n] = 0;
        // SAFETY: `cname` is NUL-terminated and `out` is writable for `out.len()` bytes.
        let ret = unsafe {
            shim::appledrm_subsys_of_read_prop(
                self.dev_raw,
                cname.as_ptr().cast(),
                out.as_mut_ptr(),
                out.len(),
            )
        };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(ret as usize)
        }
    }

    pub(crate) fn cntvct_ticks(&self) -> u64 {
        // SAFETY: reads Apple's 24 MHz DCP firmware clock (`S3_4_C15_C10_6`).
        unsafe { shim::appledrm_subsys_cntvct() }
    }

    pub(crate) fn on_hotplug(&self, connected: bool) {
        coordinator::notify_engine_hotplug(self.engine_id, connected);
    }

    pub(crate) fn on_timing_params(&self, lead_nclks: u64, period_nclks: u64) {
        coordinator::notify_engine_timing_params(self.engine_id, lead_nclks, period_nclks);
    }

    pub(crate) fn on_swap_submitted(
        &self,
        swap_id: u32,
        start_ticks: u64,
        submit_ticks: u64,
        ack_ticks: u64,
    ) {
        coordinator::notify_engine_swap_submitted(
            self.engine_id,
            swap_id,
            start_ticks,
            submit_ticks,
            ack_ticks,
        );
    }

    pub(crate) fn on_swap_complete(&self, swap_id: u32, clock0_ticks: u64, clock2_ticks: u64) {
        coordinator::notify_engine_swap_complete(
            self.engine_id,
            swap_id,
            clock0_ticks,
            clock2_ticks,
        );
    }
}

/// Coprocessor ASC CPU control register offset (`RUN` = bit 4).
const ASC_CPU_CONTROL: usize = 0x44;
const ASC_CPU_CONTROL_RUN: u32 = 1 << 4;
const ASC_MMIO_SIZE: usize = 0x48;

/// Complete Layer-1 DCP display coprocessor engine instance.
#[pin_data(PinnedDrop)]
pub(crate) struct DcpEngine {
    /// Stable fabric engine ID (maps 1:1 to DRM CRTC index).
    pub(crate) id: EngineId,
    /// Declarative per-SoC / per-engine hardware configuration.
    pub(crate) cfg: &'static ChipConfig,
    /// DT phandle of this engine node (`0` if absent), used for `apple,display-routes`.
    of_phandle: u32,
    /// Refcounted platform `struct device` for RTKit recreation during cold recovery.
    dev: ARef<Device>,
    /// Bound `struct device *` for DMA/OF/PM shims.
    dev_raw: *mut c_void,
    /// Power domain & PMP report handles.
    pm: PmHandles,
    /// Single authoritative engine power/lifecycle state and domain hold flags.
    #[pin]
    power_lock: Mutex<EnginePower>,
    /// Leaf shadow of `EnginePower::state` for lock-free/non-blocking readers.
    #[pin]
    state_shadow: SpinLock<EngineState>,
    /// Sticky pending asynchronous failure (`0` = none, `FailKind::to_u8()`),
    /// written by `record_async_failure` and consumed only by `sync_async_failure`
    /// so `publish_state` can never overwrite a concurrent crash.
    pending_async_fail: AtomicU8,
    /// Shadow of `EnginePower::recovery_attempts` for non-blocking xbar checks.
    recovery_attempts_shadow: AtomicU32,
    /// Coprocessor ASC MMIO mapping (`ASC_CPU_CONTROL` at `+0x44`), devm-revoked on unbind.
    asc_mmio: DevresExclusiveIoMem<ASC_MMIO_SIZE>,
    /// Shared transport bridge used by `AfkEndpoint`s and `IomfbCore`.
    bridge: Arc<EngineTransportBridge>,
    /// IOMFB protocol core (`0x37`).
    pub(crate) iomfb: Arc<IomfbCore>,
    /// DPTX service handler (`0x2a` or `0x2c`, if external engine).
    pub(crate) dptx: Option<Arc<DptxService>>,
    /// System endpoint handler (`0x20`).
    pub(crate) system_ep: Arc<SystemEndpointHandler>,
    /// iBoot endpoint handler (`0x23`).
    pub(crate) iboot_ep: Arc<IbootEndpointHandler>,
    /// EDID / DPAV service handler (`0x24`).
    pub(crate) dpavserv: Arc<DpavServHandler>,
    /// Audio / CEC service handler (`0x29`).
    pub(crate) av: Option<Arc<AvServiceHandler>>,
    /// All active AFK endpoints indexed by `(ep_num, Arc<AfkEndpoint>)`.
    afk_eps: KVec<(u8, Arc<AfkEndpoint>)>,
    /// Protected RTKit client handle.
    #[pin]
    rtkit: Mutex<Option<Pin<KBox<rtkit::RtKit<DcpRtkitOps>>>>>,
    /// Whether iBoot left this engine running at probe time (immutable after probe).
    iboot_active: bool,
}

// SAFETY: raw device/MMIO pointers belong exclusively to this bound platform
// device and are synchronized via `rtkit` / `lifecycle` mutexes.
unsafe impl Send for DcpEngine {}
unsafe impl Sync for DcpEngine {}

impl DcpEngine {
    /// Returns the DT `phandle` identity for this engine (`0` if absent).
    pub(crate) fn of_phandle(&self) -> u32 {
        self.of_phandle
    }

    /// Returns the opaque DT `struct device_node *` identity for this engine.
    pub(crate) fn of_node(&self) -> *const c_void {
        if self.dev_raw.is_null() {
            return core::ptr::null();
        }
        // SAFETY: `self.dev_raw` is a valid bound `struct device *` for the lifetime of `DcpEngine`.
        unsafe { (*self.dev_raw.cast::<kernel::bindings::device>()).of_node.cast::<c_void>() }
    }

    /// Returns whether this engine was already lit by iBoot at kernel probe.
    pub(crate) fn was_iboot_active(&self) -> bool {
        self.iboot_active
    }

    /// Returns current lifecycle state snapshot without blocking on `power_lock`.
    pub(crate) fn state(&self) -> EngineState {
        if let Some(kind) = FailKind::from_u8(self.pending_async_fail.load(Ordering::Acquire)) {
            return EngineState::Failed(kind);
        }
        *self.state_shadow.lock()
    }

    /// Returns whether this engine is healthy, recoverable, or dead for xbar routing.
    pub(crate) fn usability(&self) -> EngineUsability {
        match self.state() {
            EngineState::Failed(_) => {
                if self.recovery_attempts_shadow.load(Ordering::Acquire) < MAX_RECOVERY_ATTEMPTS {
                    EngineUsability::Recoverable
                } else {
                    EngineUsability::Dead
                }
            }
            _ => EngineUsability::Healthy,
        }
    }

    /// Records an asynchronous failure (RTKit crash, IOMFB RPC timeout, or dead AFK
    /// endpoint) without taking `power_lock`, and immediately wakes all IOMFB and
    /// AFK waiters. Stored in its own sticky atomic so `publish_state` cannot lose it.
    pub(crate) fn record_async_failure(&self, kind: FailKind) {
        let _ = self.pending_async_fail.compare_exchange(
            0,
            kind.to_u8(),
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
        self.iomfb.mark_crashed();
        for (_, afk) in self.afk_eps.iter() {
            afk.mark_dead();
        }
    }

    /// Consumes any sticky asynchronous failure into `pwr` under `power_lock`.
    fn sync_async_failure(&self, pwr: &mut EnginePower) {
        let raw = self.pending_async_fail.swap(0, Ordering::AcqRel);
        if let Some(kind) = FailKind::from_u8(raw) {
            if !matches!(pwr.state, EngineState::Failed(_)) {
                pwr.mark_failed(kind);
                self.publish_state(pwr);
            }
        }
    }

    /// Publishes `pwr`'s authoritative state and recovery count to the leaf shadows.
    fn publish_state(&self, pwr: &EnginePower) {
        self.recovery_attempts_shadow
            .store(pwr.recovery_attempts, Ordering::Release);
        *self.state_shadow.lock() = pwr.state;
    }

    /// Returns `(fe_held, cpu_held, pmp_held, shared_pmgr_held, dart_disabled)` for debugfs.
    pub(crate) fn pm_summary(&self) -> (bool, bool, bool, bool, bool) {
        let pwr = self.power_lock.lock();
        (
            pwr.fe_pm_held,
            pwr.cpu_pm_held,
            pwr.pmp_pm_held,
            pwr.shared_pmgr_held,
            pwr.dart_streams_disabled,
        )
    }

    /// Reads the live hardware `PMGR-DISP-SHARED` registers `(0xc028, 0x4000, 0x9c14, 0xc020, 0xc024)`.
    pub(crate) fn shared_pmgr_regs(&self) -> Option<(u32, u32, u32, u32, u32)> {
        if !self.pm.has_shared_pmgr {
            return None;
        }
        let mut c028 = 0u32;
        let mut r4000 = 0u32;
        let mut r9c14 = 0u32;
        let mut c020 = 0u32;
        let mut c024 = 0u32;
        // SAFETY: `self.pm` holds a valid syscon regmap when `has_shared_pmgr` is true.
        let ret = unsafe {
            shim::appledrm_subsys_shared_pmgr_read(
                &self.pm,
                &mut c028,
                &mut r4000,
                &mut r9c14,
                &mut c020,
                &mut c024,
            )
        };
        if ret < 0 {
            None
        } else {
            Some((c028, r4000, r9c14, c020, c024))
        }
    }

    /// Fetches the connected sink's raw EDID blob via `dcpav-service-epic`.
    pub(crate) fn copy_edid(&self) -> Result<KVec<u8>> {
        if !self.dpavserv.is_ready() {
            return Err(ENODEV);
        }
        let ep = self.afk_endpoint(DPAVSERV_ENDPOINT).ok_or(ENODEV)?;
        self.dpavserv.copy_edid(ep)
    }

    pub(crate) fn audio_open(&self) -> Result<()> {
        let av = self.av.as_ref().ok_or(ENODEV)?;
        let ep = self.afk_endpoint(AV_ENDPOINT).ok_or(ENODEV)?;
        av.open(ep)
    }

    pub(crate) fn audio_close(&self) -> Result<()> {
        let av = self.av.as_ref().ok_or(ENODEV)?;
        let ep = self.afk_endpoint(AV_ENDPOINT).ok_or(ENODEV)?;
        av.close(ep)
    }

    pub(crate) fn audio_prepare(&self, cookie: &[u8; 24]) -> Result<()> {
        let av = self.av.as_ref().ok_or(ENODEV)?;
        let ep = self.afk_endpoint(AV_ENDPOINT).ok_or(ENODEV)?;
        av.prepare(ep, cookie)
    }

    pub(crate) fn audio_start_link(&self, cookie: &[u8; 24]) -> Result<()> {
        let av = self.av.as_ref().ok_or(ENODEV)?;
        let ep = self.afk_endpoint(AV_ENDPOINT).ok_or(ENODEV)?;
        av.start_link(ep, cookie)
    }

    pub(crate) fn audio_stop_link(&self) -> Result<()> {
        let av = self.av.as_ref().ok_or(ENODEV)?;
        let ep = self.afk_endpoint(AV_ENDPOINT).ok_or(ENODEV)?;
        av.stop_link(ep)
    }

    pub(crate) fn audio_unprepare(&self) -> Result<()> {
        let av = self.av.as_ref().ok_or(ENODEV)?;
        let ep = self.afk_endpoint(AV_ENDPOINT).ok_or(ENODEV)?;
        av.unprepare(ep)
    }

    pub(crate) fn audio_get_elements(&self, max_size: usize) -> Result<KVec<u8>> {
        let av = self.av.as_ref().ok_or(ENODEV)?;
        let ep = self.afk_endpoint(AV_ENDPOINT).ok_or(ENODEV)?;
        av.get_elements(ep, max_size)
    }

    pub(crate) fn audio_get_product_attrs(&self, max_size: usize) -> Result<KVec<u8>> {
        let av = self.av.as_ref().ok_or(ENODEV)?;
        let ep = self.afk_endpoint(AV_ENDPOINT).ok_or(ENODEV)?;
        av.get_product_attrs(ep, max_size)
    }

    /// Finds the AFK endpoint registered for `ep`.
    pub(crate) fn afk_endpoint(&self, ep: u8) -> Option<&Arc<AfkEndpoint>> {
        self.afk_eps.iter().find(|(num, _)| *num == ep).map(|(_, e)| e)
    }

    /// Dispatches an incoming 64-bit RTKit message to `IomfbCore` or the matching `AfkEndpoint`.
    pub(crate) fn dispatch_rtkit_message(&self, endpoint: u8, message: u64) {
        if endpoint == IOMFB_ENDPOINT {
            if let Err(e) = self.iomfb.handle_rtkit_msg(message) {
                pr_warn!(
                    "appledrm: engine {} IOMFB msg err {:?} (raw={:#x})\n",
                    self.id.0,
                    e,
                    message
                );
            }
            return;
        }
        if let Some(afk) = self.afk_endpoint(endpoint) {
            if let Err(e) = afk.handle_rtkit_msg(message) {
                pr_warn!(
                    "engine {} AFK ep {:#x} err {:?} (raw={:#x})\n",
                    self.id.0,
                    endpoint,
                    e,
                    message
                );
            }
        }
    }

    /// Wakes the engine from `Unadopted` / `ColdOff` / `Parked` / recoverable `Failed`:
    /// - From `Parked`: runs the retained resume order (`fe` on -> `dev_rpm` ->
    ///   `cpu` on -> PMP vote on -> shared display PMGR set -> DART retained
    ///   streams on -> `rearm_retained` -> ASC CPU run -> `boot_retained` ->
    ///   ascending AFK `retained_resume` -> DPTX connect).
    /// - From `Failed(_)`: if within the recovery retry budget, forces ASC stop,
    ///   resets IOMFB/AFK, drops power votes (`ColdOff`), reinitializes RTKit,
    ///   and performs a clean cold boot.
    /// - From `Unadopted` / `ColdOff`: powers domains + PMP + shared PMGR,
    ///   wakes RTKit, starts IOMFB & AFK endpoints, optionally attaches `phy`
    ///   before `SET_SHMEM`, and runs IOMFB startup.
    pub(crate) fn wake_and_boot_with_phy(
        self: &Arc<Self>,
        phy: Option<(Arc<dyn DptxPhyOps>, u32)>,
    ) -> Result<()> {
        let mut pwr = self.power_lock.lock();
        self.wake_and_boot_locked(&mut pwr, phy)
    }

    /// Forces a fault on this engine for hardware crash-recovery testing: stops
    /// the ASC CPU, marks IOMFB crashed and AFK endpoints dead, transitions to
    /// `Failed(RtkitCrash)`, and escalates through `coordinator::notify_engine_crashed`.
    pub(crate) fn force_fault_for_test(&self) -> Result<()> {
        {
            let mut pwr = self.power_lock.lock();
            self.sync_async_failure(&mut pwr);
            pr_warn!(
                "appledrm: engine {} ({}) injecting test fault from {:?}\n",
                self.id.0,
                self.cfg.name,
                pwr.state
            );
            self.record_async_failure(FailKind::RtkitCrash);
            // Only write coproc MMIO if FE/CPU are currently powered; if already
            // parked/cold-off, ASC is already stopped.
            if pwr.fe_pm_held && pwr.cpu_pm_held {
                let _ = self.set_asc_cpu_run(false);
            }
            self.sync_async_failure(&mut pwr);
            pwr.mark_failed(FailKind::RtkitCrash);
            self.publish_state(&pwr);
        }
        coordinator::notify_engine_crashed(self.id);
        Ok(())
    }

    /// Explicitly recovers a `Failed` engine back to `ColdOff` (if within retry budget).
    pub(crate) fn recover(&self) -> Result<()> {
        let mut pwr = self.power_lock.lock();
        self.sync_async_failure(&mut pwr);
        if !matches!(pwr.state, EngineState::Failed(_)) {
            return Ok(());
        }
        self.recover_to_cold_off_locked(&mut pwr)
    }

    fn wake_and_boot_locked(
        self: &Arc<Self>,
        pwr: &mut EnginePower,
        phy: Option<(Arc<dyn DptxPhyOps>, u32)>,
    ) -> Result<()> {
        self.sync_async_failure(pwr);

        match pwr.state {
            EngineState::Running => {
                if let Some((p, ufp)) = phy {
                    self.attach_dptx_phy(p, ufp)?;
                }
                return Ok(());
            }
            EngineState::Failed(kind) => {
                if !pwr.can_recover() {
                    pr_err!(
                        "appledrm: engine {} ({}) in {:?} has exhausted recovery budget ({}/{})\n",
                        self.id.0,
                        self.cfg.name,
                        kind,
                        pwr.recovery_attempts,
                        MAX_RECOVERY_ATTEMPTS
                    );
                    return Err(EIO);
                }
                pr_warn!(
                    "appledrm: engine {} ({}) recovering from {:?} (attempt {}/{})\n",
                    self.id.0,
                    self.cfg.name,
                    kind,
                    pwr.recovery_attempts + 1,
                    MAX_RECOVERY_ATTEMPTS
                );
                self.recover_to_cold_off_locked(pwr)?;
            }
            _ => {}
        }

        let from_parked = pwr.state == EngineState::Parked;
        let res = if from_parked {
            pwr.begin_resume()?;
            self.publish_state(pwr);
            self.resume_retained_locked(pwr)
        } else {
            pwr.begin_boot()?;
            self.publish_state(pwr);
            self.cold_boot_locked(pwr, phy.clone())
        };

        if let Err(e) = res {
            let kind = if from_parked {
                FailKind::ResumeFailed
            } else {
                FailKind::BootFailed
            };
            pr_err!(
                "appledrm: engine {} ({}) failed to start ({:?}): {:?}\n",
                self.id.0,
                self.cfg.name,
                kind,
                e
            );
            self.iomfb.set_offline();
            for (_, afk) in self.afk_eps.iter() {
                afk.mark_dead();
            }
            pwr.mark_failed(kind);
            self.publish_state(pwr);
            return Err(e);
        }

        self.iomfb.set_online();
        pwr.finish_running()?;
        self.publish_state(pwr);

        if from_parked {
            pr_info!(
                "appledrm: engine {} ({}) resumed from retained Parked state\n",
                self.id.0,
                self.cfg.name
            );
            if let Some((p, ufp)) = phy {
                self.attach_dptx_phy(p, ufp)?;
            }
        }
        Ok(())
    }

    /// Powers on FE, device runtime-PM, CPU (mailbox), PMP vote, shared display
    /// PMGR, and DART retained streams around teardown operations (ASC stop,
    /// RTKit/mbox shutdown, AFK/IOMFB DMA/PIODMA unmap), then drops all votes
    /// and domains cleanly. Prevents SErrors from accessing coproc/mailbox MMIO
    /// or unmapping DART pages while the fabric is power-gated.
    fn with_teardown_power(&self, pwr: &mut EnginePower, f: impl FnOnce()) {
        let _ = self.power_fe(pwr, true);
        let _ = self.dev_rpm_power(pwr, true);
        let _ = self.power_cpu(pwr, true);
        let _ = self.pmp_report(pwr, true);
        let _ = self.shared_pmgr(pwr, true);
        let _ = self.dart_retained_streams(pwr, true);

        f();

        let _ = self.dart_retained_streams(pwr, false);
        let _ = self.shared_pmgr_write(pwr, false);
        let _ = self.pmp_report(pwr, false);
        let _ = self.power_cpu(pwr, false);
        let _ = self.dev_rpm_power(pwr, false);
        let _ = self.power_fe(pwr, false);
    }

    fn recover_to_cold_off_locked(&self, pwr: &mut EnginePower) -> Result<()> {
        if !pwr.can_recover() {
            return Err(EIO);
        }
        pwr.recovery_attempts += 1;
        // Stop ASC first under teardown power before tearing down RTKit (so
        // apple_mbox releases its pm_runtime ref on disp*_fe) and before
        // resetting IOMFB/AFK/DPTX and freeing firmware DMA buffers.
        self.with_teardown_power(pwr, || {
            self.iomfb.set_offline();
            for (_, afk) in self.afk_eps.iter() {
                afk.mark_dead();
            }
            let _ = self.set_asc_cpu_run(false);
            self.bridge.set_rtkit(ptr::null());
            let rtk = self.rtkit.lock().take();
            drop(rtk);

            self.detach_dptx_phy();
            if let Some(dptx) = self.dptx.as_ref() {
                dptx.reset_for_cold_boot();
            }
            self.iomfb.reset_for_cold_boot();
            for (_, afk) in self.afk_eps.iter() {
                afk.reset_for_cold_boot();
            }
        });
        pwr.finish_cold_off()?;
        self.publish_state(pwr);
        pr_info!(
            "appledrm: engine {} ({}) recovered to ColdOff (attempt {}/{})\n",
            self.id.0,
            self.cfg.name,
            pwr.recovery_attempts,
            MAX_RECOVERY_ATTEMPTS
        );
        Ok(())
    }

    fn resume_retained_locked(&self, pwr: &mut EnginePower) -> Result<()> {
        self.power_fe(pwr, true)?;
        self.dev_rpm_power(pwr, true)?;
        self.power_cpu(pwr, true)?;
        self.pmp_report(pwr, true)?;
        self.shared_pmgr(pwr, true)?;
        self.dart_retained_streams(pwr, true)?;

        {
            let mut rtk_guard = self.rtkit.lock();
            let rtk = (*rtk_guard).as_mut().ok_or(ENODEV)?;
            rtk.as_mut().rearm_retained()?;
        }

        self.set_asc_cpu_run(true)?;

        {
            let mut rtk_guard = self.rtkit.lock();
            let rtk = (*rtk_guard).as_mut().ok_or(ENODEV)?;
            rtk.as_mut().boot_retained()?;
        }

        // Reconnect started AFK rings in ascending endpoint order.
        for (_, afk) in self.afk_eps.iter() {
            afk.retained_resume()?;
        }
        Ok(())
    }

    fn cold_boot_locked(
        self: &Arc<Self>,
        pwr: &mut EnginePower,
        phy: Option<(Arc<dyn DptxPhyOps>, u32)>,
    ) -> Result<()> {
        self.power_fe(pwr, true)?;
        self.dev_rpm_power(pwr, true)?;
        self.power_cpu(pwr, true)?;
        self.pmp_report(pwr, true)?;
        self.shared_pmgr(pwr, true)?;
        self.dart_retained_streams(pwr, true)?;

        // Recreate RTKit client if recovery tore it down to release apple_mbox's
        // pm_runtime hold on disp*_fe.
        if self.rtkit.lock().is_none() {
            let rtk = KBox::pin(
                rtkit::RtKit::<DcpRtkitOps>::new(&self.dev, None, 0, self.clone())?,
                GFP_KERNEL,
            )?;
            let rtk_raw: *const rtkit::RtKit<DcpRtkitOps> = &*rtk;
            *self.rtkit.lock() = Some(rtk);
            self.bridge.set_rtkit(rtk_raw);
        }

        self.set_asc_cpu_run(true)?;

        {
            let mut rtk_guard = self.rtkit.lock();
            let rtk = (*rtk_guard).as_mut().ok_or(ENODEV)?;
            rtk.as_mut().wake()?;
            if !rtk.has_endpoint(IOMFB_ENDPOINT) {
                return Err(ENODEV);
            }
            rtk.as_mut().start_endpoint(IOMFB_ENDPOINT)?;
        }

        for (ep, afk) in self.afk_eps.iter() {
            let mut rtk_guard = self.rtkit.lock();
            let Some(rtk) = (*rtk_guard).as_mut() else {
                return Err(ENODEV);
            };
            if !rtk.has_endpoint(*ep) {
                continue;
            }
            let started = rtk.as_mut().start_endpoint(*ep);
            drop(rtk_guard);
            if let Err(e) = started.and_then(|()| afk.start()) {
                pr_warn!(
                    "appledrm: engine {} AFK ep {:#x} did not start: {:?}\n",
                    self.id.0,
                    ep,
                    e
                );
            }
        }

        for (ep, afk) in self.afk_eps.iter() {
            let present = {
                let rtk_guard = self.rtkit.lock();
                (*rtk_guard)
                    .as_ref()
                    .map(|r| r.has_endpoint(*ep))
                    .unwrap_or(false)
            };
            if present {
                if let Err(e) = afk.wait_ready(1000) {
                    pr_warn!(
                        "appledrm: engine {} AFK ep {:#x} not ready: {:?}\n",
                        self.id.0,
                        ep,
                        e
                    );
                }
            }
        }

        if let Some((p, ufp)) = phy {
            if let Err(e) = self.attach_dptx_phy(p, ufp) {
                pr_warn!(
                    "appledrm: engine {} initial attach_dptx_phy err: {:?}\n",
                    self.id.0,
                    e
                );
            }
        }

        self.iomfb.set_online();
        self.iomfb.start_shmem()?;
        self.iomfb.run_startup()?;
        Ok(())
    }

    /// Wakes the engine from `ColdOff` / `Parked` without attaching a new PHY.
    pub(crate) fn wake_and_boot(self: &Arc<Self>) -> Result<()> {
        self.wake_and_boot_with_phy(None)
    }

    /// Attaches a physical output port's DPTX PHY with its crossbar `ufp_index`,
    /// waits for `dcpdptx-port-epic` announcement (starting deferred compact port 0),
    /// and connects the port.
    pub(crate) fn attach_dptx_phy(&self, phy: Arc<dyn DptxPhyOps>, ufp_index: u32) -> Result<()> {
        let Some(dptx) = self.dptx.as_ref() else {
            return Ok(());
        };
        let (core, atc) = phy.dptx_target();
        let managed = phy.is_typec_managed();
        dptx.attach_phy(phy, ufp_index);
        if let Some(ep) = self.afk_endpoint(self.cfg.dptx_endpoint) {
            dptx.wait_and_start_port0(ep, self.cfg.num_dptx_ports, 2000)?;
            dptx.connect_port(ep, core, atc, 0, managed)?;
        }
        Ok(())
    }

    /// Detaches any currently attached physical port PHY and releases DPTX link.
    pub(crate) fn detach_dptx_phy(&self) {
        if let Some(dptx) = self.dptx.as_ref() {
            if let Some(ep) = self.afk_endpoint(self.cfg.dptx_endpoint) {
                let _ = dptx.disconnect_port(ep);
            }
            dptx.detach_phy();
        }
    }

    /// Retires an unrouted engine after its sink went away: the cached sink
    /// state is dropped and the coprocessor is parked (see [`Self::park`]).
    pub(crate) fn retire(self: &Arc<Self>) -> Result<()> {
        let mut pwr = self.power_lock.lock();
        self.park_locked(&mut pwr, false)
    }

    /// Atomically checks `should_retire` under `self.power_lock` and retires
    /// the engine only if the predicate holds (e.g. still unrouted in the
    /// crossbar), closing the race between retirement and a concurrent claim.
    pub(crate) fn retire_if(self: &Arc<Self>, should_retire: impl FnOnce() -> bool) -> Result<()> {
        let mut pwr = self.power_lock.lock();
        if !should_retire() {
            return Ok(());
        }
        self.park_locked(&mut pwr, false)
    }

    /// Parks the engine while its sink stays attached (panel blanking): the
    /// connection state and mode catalog are kept for the following wake.
    pub(crate) fn park(self: &Arc<Self>) -> Result<()> {
        let mut pwr = self.power_lock.lock();
        self.park_locked(&mut pwr, true)
    }

    /// Powers the engine down in the captured order.
    fn park_locked(self: &Arc<Self>, pwr: &mut EnginePower, keep_sink: bool) -> Result<()> {
        self.sync_async_failure(pwr);

        match pwr.state {
            EngineState::Unadopted { asc_running: true } => {
                pr_info!(
                    "appledrm: engine {} ({}) starting firmware left running at boot to park it\n",
                    self.id.0,
                    self.cfg.name
                );
                self.wake_and_boot_locked(pwr, None)?;
                // Let the initial AFK service announcements drain before parking.
                fsleep(Delta::from_millis(100));
            }
            EngineState::Unadopted { asc_running: false } => {
                let res = self.power_down_cold_locked(pwr);
                if res.is_err() {
                    pwr.mark_failed(FailKind::ParkFailed);
                } else {
                    let _ = pwr.finish_cold_off();
                    pr_info!(
                        "appledrm: engine {} ({}) powered down cold-unused engine\n",
                        self.id.0,
                        self.cfg.name
                    );
                }
                self.publish_state(pwr);
                return res;
            }
            EngineState::Parked => return Ok(()),
            EngineState::ColdOff => {
                if pwr.any_power_held() {
                    let _ = self.power_down_cold_locked(pwr);
                }
                return Ok(());
            }
            EngineState::Failed(_) => {
                if pwr.can_recover() {
                    return self.recover_to_cold_off_locked(pwr);
                }
                if pwr.any_power_held() {
                    // Tear down ASC, RTKit/mbox, and DMA under the teardown power
                    // bracket so the dead engine drops all power domains cleanly
                    // without raising an SError.
                    self.with_teardown_power(pwr, || {
                        self.iomfb.set_offline();
                        for (_, afk) in self.afk_eps.iter() {
                            afk.mark_dead();
                        }
                        let _ = self.set_asc_cpu_run(false);
                        self.bridge.set_rtkit(ptr::null());
                        let rtk = self.rtkit.lock().take();
                        drop(rtk);

                        self.detach_dptx_phy();
                        if let Some(dptx) = self.dptx.as_ref() {
                            dptx.reset_for_cold_boot();
                        }
                        self.iomfb.reset_for_cold_boot();
                        for (_, afk) in self.afk_eps.iter() {
                            afk.reset_for_cold_boot();
                        }
                    });
                }
                return Err(EIO);
            }
            EngineState::Running => {}
            EngineState::Booting | EngineState::Parking | EngineState::Resuming => {
                return Err(EINVAL);
            }
        }

        pwr.begin_park()?;
        self.publish_state(pwr);

        self.disable_output();
        self.detach_dptx_phy();
        if !keep_sink {
            self.iomfb.mark_disconnected();
        }

        if let Err(e) = self.park_running_locked(pwr) {
            pr_err!(
                "appledrm: engine {} ({}) failed to park: {:?}\n",
                self.id.0,
                self.cfg.name,
                e
            );
            self.iomfb.set_offline();
            for (_, afk) in self.afk_eps.iter() {
                afk.mark_dead();
            }
            pwr.mark_failed(FailKind::ParkFailed);
            self.publish_state(pwr);
            return Err(e);
        }
        pwr.finish_parked()?;
        self.publish_state(pwr);
        pr_info!(
            "appledrm: engine {} ({}) retired to retained Parked state\n",
            self.id.0,
            self.cfg.name
        );
        Ok(())
    }

    fn power_down_cold_locked(&self, pwr: &mut EnginePower) -> Result<()> {
        self.iomfb.set_offline();
        self.set_asc_cpu_run(false)?;
        self.dart_retained_streams(pwr, false)?;
        self.pmp_report(pwr, false)?;
        // The boot state may carry this engine's shared bits without Linux
        // having set them, so clear them unconditionally.
        self.shared_pmgr_write(pwr, false)?;
        self.power_cpu(pwr, false)?;
        self.dev_rpm_power(pwr, false)?;
        self.power_fe(pwr, false)
    }

    fn park_running_locked(&self, pwr: &mut EnginePower) -> Result<()> {
        // Also stops further IOMFB calls, whatever the outcome.
        self.iomfb.prepare_retained_sleep()?;

        // Walk AFK rings in descending endpoint order.
        for (_, afk) in self.afk_eps.iter().rev() {
            afk.retained_idle()?;
        }

        {
            let mut rtk_guard = self.rtkit.lock();
            let rtk = (*rtk_guard).as_mut().ok_or(ENODEV)?;
            if let Err(e) = rtk.as_mut().idle_ap() {
                pr_warn!(
                    "appledrm: engine {} rtkit idle_ap failed: {:?}\n",
                    self.id.0,
                    e
                );
                return Err(e);
            }
            if let Err(e) = rtk.as_mut().idle_iop() {
                pr_warn!(
                    "appledrm: engine {} rtkit idle_iop failed: {:?}\n",
                    self.id.0,
                    e
                );
                return Err(e);
            }
            if let Err(e) = rtk.as_mut().park() {
                pr_warn!(
                    "appledrm: engine {} rtkit park failed: {:?}\n",
                    self.id.0,
                    e
                );
                return Err(e);
            }
        }

        self.set_asc_cpu_run(false)?;
        self.dart_retained_streams(pwr, false)?;
        self.pmp_report(pwr, false)?;
        self.shared_pmgr(pwr, false)?;
        self.power_cpu(pwr, false)?;
        self.dev_rpm_power(pwr, false)?;
        self.power_fe(pwr, false)
    }

    /// Stops the engine for driver unbind: no further calls or messages are
    /// sent, the coprocessor is parked or stopped cleanly, all votes/domains
    /// are dropped, and the RTKit client is destroyed.
    pub(crate) fn shutdown(self: &Arc<Self>) {
        let mut pwr = self.power_lock.lock();
        self.sync_async_failure(&mut pwr);
        match pwr.state {
            EngineState::Running => {
                if self.park_locked(&mut pwr, false).is_err() {
                    let _ = self.power_down_cold_locked(&mut pwr);
                }
            }
            EngineState::Parked | EngineState::ColdOff => {
                if pwr.any_power_held() {
                    let _ = self.power_down_cold_locked(&mut pwr);
                }
            }
            EngineState::Unadopted { .. }
            | EngineState::Failed(_)
            | EngineState::Booting
            | EngineState::Parking
            | EngineState::Resuming => {
                let _ = self.power_down_cold_locked(&mut pwr);
            }
        }
        self.iomfb.set_offline();
        for (_, afk) in self.afk_eps.iter() {
            afk.mark_dead();
        }
        self.bridge.set_rtkit(ptr::null());

        self.with_teardown_power(&mut pwr, || {
            // Callbacks still queued are flushed by the client's destructor; they
            // find the send side closed. Drop it outside the `rtkit` lock.
            let rtk = self.rtkit.lock().take();
            drop(rtk);

            for (_, afk) in self.afk_eps.iter() {
                afk.reset_for_cold_boot();
            }
            self.iomfb.free_all_dma();
        });
    }

    /// Programs display mode & enables display power on this engine.
    pub(crate) fn enable_output(self: &Arc<Self>, sel: ModeSelection) -> Result<()> {
        self.wake_and_boot()?;
        self.iomfb.set_power_state(true)?;
        // A mode can only be set on a sink the firmware has announced.
        if !self.iomfb.wait_sink(SINK_ANNOUNCE_TIMEOUT_MS) {
            return Err(ENOLINK);
        }
        self.iomfb.set_mode(sel)
    }

    /// Clears active scanout surfaces, aborts swaps and powers off display output.
    pub(crate) fn disable_output(&self) {
        self.iomfb.blank();
    }

    /// Submits an atomic multi-plane swap frame to firmware.
    pub(crate) fn submit_swap(&self, sub: &SwapSubmission) -> Result<u32> {
        self.iomfb.submit_swap(sub)
    }

    fn power_fe(&self, pwr: &mut EnginePower, on: bool) -> Result<()> {
        if self.pm.fe_dev.is_null() || on == pwr.fe_pm_held {
            return Ok(());
        }
        // SAFETY: `pm.fe_dev` is an attached PM domain device.
        let ret = unsafe { shim::appledrm_subsys_pm_power(self.pm.fe_dev, on) };
        // A failed power-off has still given up this engine's reference.
        if ret >= 0 || !on {
            pwr.fe_pm_held = on;
        }
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(())
        }
    }

    fn power_cpu(&self, pwr: &mut EnginePower, on: bool) -> Result<()> {
        if self.pm.cpu_dev.is_null() || on == pwr.cpu_pm_held {
            return Ok(());
        }
        // SAFETY: `pm.cpu_dev` is populated strictly from DT `"cpu"` power-domain presence.
        let ret = unsafe { shim::appledrm_subsys_pm_power(self.pm.cpu_dev, on) };
        // A failed power-off has still given up this engine's reference.
        if ret >= 0 || !on {
            pwr.cpu_pm_held = on;
        }
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(())
        }
    }

    fn pmp_report(&self, pwr: &mut EnginePower, active: bool) -> Result<()> {
        if self.pm.pmp_dev.is_null() || active == pwr.pmp_pm_held {
            return Ok(());
        }
        // SAFETY: `pm.pmp_dev` is a devm-managed PMP vote consumer device.
        let ret = unsafe { shim::appledrm_subsys_pmp_set(self.pm.pmp_dev, active) };
        // A failed vote drop has still given up this engine's reference.
        if ret >= 0 || !active {
            pwr.pmp_pm_held = active;
        }
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(())
        }
    }

    fn shared_pmgr(&self, pwr: &mut EnginePower, active: bool) -> Result<()> {
        if !self.pm.has_shared_pmgr || active == pwr.shared_pmgr_held {
            return Ok(());
        }
        self.shared_pmgr_write(pwr, active)
    }

    fn shared_pmgr_write(&self, pwr: &mut EnginePower, active: bool) -> Result<()> {
        if !self.pm.has_shared_pmgr {
            return Ok(());
        }
        // SAFETY: `self.pm` holds a valid syscon regmap when `has_shared_pmgr` is true.
        let ret = unsafe { shim::appledrm_subsys_shared_pmgr_set(&self.pm, active) };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            pwr.shared_pmgr_held = active;
            Ok(())
        }
    }

    fn dev_rpm_power(&self, pwr: &mut EnginePower, on: bool) -> Result<()> {
        if on == pwr.dev_rpm_held {
            return Ok(());
        }
        if on {
            // SAFETY: `self.dev_raw` and optional `self.bridge.piodma_raw` are valid devices.
            let ret = unsafe { shim::appledrm_subsys_dev_rpm_power(self.dev_raw, true) };
            if ret < 0 {
                return Err(Error::from_errno(ret));
            }
            if !self.bridge.piodma_raw.is_null() {
                // SAFETY: `piodma_raw` is valid for the lifetime of the bound engine.
                let pret =
                    unsafe { shim::appledrm_subsys_dev_rpm_power(self.bridge.piodma_raw, true) };
                if pret < 0 {
                    // SAFETY: unwinds the `dev_raw` runtime-PM ref taken above.
                    let _ = unsafe { shim::appledrm_subsys_dev_rpm_power(self.dev_raw, false) };
                    return Err(Error::from_errno(pret));
                }
            }
        } else {
            if !self.bridge.piodma_raw.is_null() {
                // SAFETY: balances the runtime-PM ref taken when powering on.
                let _ =
                    unsafe { shim::appledrm_subsys_dev_rpm_power(self.bridge.piodma_raw, false) };
            }
            // SAFETY: balances the runtime-PM ref taken when powering on.
            let _ = unsafe { shim::appledrm_subsys_dev_rpm_power(self.dev_raw, false) };
        }
        pwr.dev_rpm_held = on;
        Ok(())
    }

    fn dart_retained_streams(&self, pwr: &mut EnginePower, enable: bool) -> Result<()> {
        if enable {
            if !pwr.dart_streams_disabled {
                return Ok(());
            }
            // SAFETY: restores locked DART streams whose TCR/TTBR were saved on disable.
            let ret = unsafe {
                shim::appledrm_subsys_dart_retained_streams(
                    self.dev_raw,
                    self.bridge.piodma_raw,
                    true,
                )
            };
            if ret < 0 {
                return Err(Error::from_errno(ret));
            }
            pwr.dart_streams_disabled = false;
        } else {
            if pwr.dart_streams_disabled {
                return Ok(());
            }
            // SAFETY: snapshots TCR/TTBR and disables DART streams before CPU power-gate.
            let ret = unsafe {
                shim::appledrm_subsys_dart_retained_streams(
                    self.dev_raw,
                    self.bridge.piodma_raw,
                    false,
                )
            };
            if ret < 0 {
                return Err(Error::from_errno(ret));
            }
            pwr.dart_streams_disabled = true;
        }
        Ok(())
    }

    /// Starts or stops the coprocessor CPU through `CPU_CONTROL`.
    /// Whole-word writes as captured: RUN alone to start, zero written twice to stop.
    fn set_asc_cpu_run(&self, run: bool) -> Result<()> {
        let guard = self.asc_mmio.try_access().ok_or(ENXIO)?;
        if run {
            guard.write32(ASC_CPU_CONTROL_RUN, ASC_CPU_CONTROL);
        } else {
            guard.write32(0, ASC_CPU_CONTROL);
            guard.write32(0, ASC_CPU_CONTROL);
        }
        let running = (guard.read32(ASC_CPU_CONTROL) & ASC_CPU_CONTROL_RUN) != 0;
        if running != run {
            Err(EIO)
        } else {
            Ok(())
        }
    }
}

#[pinned_drop]
impl PinnedDrop for DcpEngine {
    fn drop(self: Pin<&mut Self>) {
        self.bridge.set_rtkit(ptr::null());
        *self.rtkit.lock() = None;
    }
}

// =========================================================================
// Platform driver binding all M4+ / M5+ DCP & DCPEXT compatibles
// =========================================================================

kernel::of_device_table!(
    DCP_ENGINE_OF_TABLE,
    <DcpEngineDriver as platform::Driver>::IdInfo,
    [
        (of::DeviceId::new(c_str!("apple,t8132-dcp")), &ChipConfig::T8132_DCP),
        (of::DeviceId::new(c_str!("apple,t8132-dcpext")), &ChipConfig::T8132_EXT),
        (of::DeviceId::new(c_str!("apple,t6040-dcp")), &ChipConfig::T6040_PANEL),
        (of::DeviceId::new(c_str!("apple,t6040-dcpext")), &ChipConfig::T6040_EXT),
        (of::DeviceId::new(c_str!("apple,t6041-dcp")), &ChipConfig::T6041_PANEL),
        (of::DeviceId::new(c_str!("apple,t6041-dcpext")), &ChipConfig::T6041_EXT),
        (of::DeviceId::new(c_str!("apple,t8142-dcp")), &ChipConfig::T8142_PANEL),
        (of::DeviceId::new(c_str!("apple,t8142-dcpext")), &ChipConfig::T8142_EXT),
        (of::DeviceId::new(c_str!("apple,t6050-dcp")), &ChipConfig::T6050_OLED),
        (of::DeviceId::new(c_str!("apple,t6050-dcpext")), &ChipConfig::T6050_EXT),
    ]
);

/// Platform driver registering each probed DCP / DCPEXT coprocessor with [`DisplayFabric`].
pub(crate) struct DcpEngineDriver {
    engine: Arc<DcpEngine>,
}

// SAFETY: `DcpEngine` is `Send + Sync`.
unsafe impl Send for DcpEngineDriver {}

impl platform::Driver for DcpEngineDriver {
    type IdInfo = &'static ChipConfig;
    type Data<'bound> = DcpEngineDriver;

    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&DCP_ENGINE_OF_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<Self::Data<'bound>, Error> + 'bound {
        let cfg = *info.ok_or(ENODEV)?;
        // SAFETY: `pdev` is a valid platform device during probe.
        unsafe { pdev.dma_set_mask_and_coherent(DmaMask::new::<42>())? };

        let dev_raw = pdev.as_ref().as_raw().cast::<c_void>();
        // SAFETY: `dev_raw` is valid for probe.
        let piodma_raw = unsafe { shim::appledrm_subsys_get_piodma_dev(dev_raw) };

        let mut pm = PmHandles::default();
        // SAFETY: `dev_raw` is valid; attaches DT-present `fe`/`cpu` PMGR domains,
        // PMP report vote, and shared display PMGR syscon. Propagates `-EPROBE_DEFER`.
        let pm_ret = unsafe { shim::appledrm_subsys_pm_attach(dev_raw, piodma_raw, &mut pm) };
        if pm_ret < 0 {
            return Err(Error::from_errno(pm_ret));
        }

        let mut bw_res_start = 0u64;
        let mut bw_res_size = 0u64;
        let mut bw_disp_idx = 0u32;
        let mut bw_offset = 0u32;
        // SAFETY: reads optional `apple,bw-scratch` DT phandle (3-cell `<addr_idx disp_idx offset>`).
        let (bw_scratch, bw_reg_slot) = if unsafe {
            shim::appledrm_subsys_of_get_bw_scratch(
                dev_raw,
                &mut bw_res_start,
                &mut bw_res_size,
                &mut bw_disp_idx,
                &mut bw_offset,
            )
        } == 0
            && bw_res_size > 0
        {
            let range = PhysRange {
                start: bw_res_start,
                end: bw_res_start.saturating_add(bw_res_size - 1),
            };
            (
                Some((bw_res_start.saturating_add(bw_offset as u64), 0u32)),
                Some((bw_disp_idx as usize, range)),
            )
        } else {
            (None, None)
        };
        let clk_hz = OptionalClk::get(pdev.as_ref(), None)
            .ok()
            .map(|c| c.rate().0 as u64)
            .filter(|&r| r != 0)
            .unwrap_or(24_000_000);

        // Collect all DT display MMIO windows (`reg` index 1..N) plus optional
        // `apple,bw-scratch` window at its explicit `disp_idx` slot.
        let mut disp_regs = [None; crate::common::mem::MAX_DISP_REGISTERS];
        let mut slot = 0usize;
        for idx in 1u32..8u32 {
            if slot >= disp_regs.len() {
                break;
            }
            if let Some(res) = pdev.resource_by_index(idx) {
                let start = res.start() as u64;
                let size = res.size() as u64;
                if size > 0 {
                    disp_regs[slot] = Some(PhysRange {
                        start,
                        end: start.saturating_add(size - 1),
                    });
                    slot += 1;
                }
            }
        }
        if let Some((bw_idx, bw_range)) = bw_reg_slot {
            if bw_idx < disp_regs.len() {
                disp_regs[bw_idx] = Some(bw_range);
            }
        }

        // Map `coproc` (reg 0) to inspect whether iBoot left ASC running and
        // to control `ASC_CPU_CONTROL` during cold-boot / retirement.
        let asc_req = pdev.io_request_by_index(0).ok_or_else(|| {
            pr_err!("appledrm: {} has no usable coproc register block\n", cfg.name);
            ENXIO
        })?;
        let asc_mmio = asc_req.iomap_exclusive_sized::<ASC_MMIO_SIZE>()?.into_devres()?;
        let iboot_active = asc_mmio
            .try_access()
            .is_some_and(|g| (g.read32(ASC_CPU_CONTROL) & ASC_CPU_CONTROL_RUN) != 0);

        let dev_of_node = pdev.as_ref().of_node();
        let of_phandle = dev_of_node
            .as_ref()
            .and_then(|np| np.get_property::<u32>(c"phandle").ok())
            .unwrap_or(0);
        let engine_id = if let Some(dt_dcp_index) = dev_of_node
            .as_ref()
            .and_then(|np| np.get_property::<u32>(c"apple,dcp-index").ok())
        {
            coordinator::reserve_engine_id(dt_dcp_index)
        } else {
            coordinator::alloc_engine_id()
        };
        let bridge = Arc::pin_init(
            pin_init!(EngineTransportBridge {
                engine_id,
                dev_raw,
                piodma_raw,
                bw_scratch,
                clk_hz,
                rtkit_tx <- kernel::new_spinlock!(RtkitTxPtr(ptr::null()), "dcp_rtkit_tx"),
            }),
            GFP_KERNEL,
        )?;

        let iomfb = IomfbCore::new(cfg, bridge.clone(), &disp_regs)?;
        let system_ep = Arc::new(SystemEndpointHandler::new(), GFP_KERNEL)?;
        let iboot_ep = Arc::new(IbootEndpointHandler::new(), GFP_KERNEL)?;
        let dpavserv = Arc::new(DpavServHandler::new(), GFP_KERNEL)?;
        let dptx = if cfg.num_dptx_ports > 0 {
            Some(DptxService::new(engine_id.0, cfg.hpd_reply_always_one)?)
        } else {
            None
        };
        let av = cfg
            .audio_cmds
            .map(|cmds| Arc::new(AvServiceHandler::new(engine_id, cmds), GFP_KERNEL))
            .transpose()?;

        let mut afk_eps = KVec::new();
        afk_eps.push(
            (
                SYSTEM_ENDPOINT,
                AfkEndpoint::new(
                    SYSTEM_ENDPOINT,
                    cfg.drain_compact_fragments,
                    bridge.clone(),
                    system_ep.clone(),
                )?,
            ),
            GFP_KERNEL,
        )?;
        afk_eps.push(
            (
                DISP0_ENDPOINT,
                AfkEndpoint::new(
                    DISP0_ENDPOINT,
                    cfg.drain_compact_fragments,
                    bridge.clone(),
                    iboot_ep.clone(),
                )?,
            ),
            GFP_KERNEL,
        )?;
        afk_eps.push(
            (
                DPAVSERV_ENDPOINT,
                AfkEndpoint::new(
                    DPAVSERV_ENDPOINT,
                    cfg.drain_compact_fragments,
                    bridge.clone(),
                    dpavserv.clone(),
                )?,
            ),
            GFP_KERNEL,
        )?;
        if let Some(av_h) = av.as_ref() {
            afk_eps.push(
                (
                    AV_ENDPOINT,
                    AfkEndpoint::new(
                        AV_ENDPOINT,
                        cfg.drain_compact_fragments,
                        bridge.clone(),
                        av_h.clone(),
                    )?,
                ),
                GFP_KERNEL,
            )?;
        }
        if let Some(dptx_h) = dptx.as_ref() {
            afk_eps.push(
                (
                    cfg.dptx_endpoint,
                    AfkEndpoint::new(
                        cfg.dptx_endpoint,
                        cfg.drain_compact_fragments,
                        bridge.clone(),
                        dptx_h.clone(),
                    )?,
                ),
                GFP_KERNEL,
            )?;
        }
        let aux = Arc::new(AuxEndpointHandler, GFP_KERNEL)?;
        for &aux_ep in &[
            EXPERT_ENDPOINT,
            DPAVCTRL_ENDPOINT,
            EPIC25_ENDPOINT,
            DPSAC_ENDPOINT,
            DPDEV_ENDPOINT,
            HDCP_ENDPOINT,
            EPIC2C_ENDPOINT,
            REMOTEALLOC_ENDPOINT,
        ] {
            if aux_ep != cfg.dptx_endpoint {
                afk_eps.push(
                    (
                        aux_ep,
                        AfkEndpoint::new(
                            aux_ep,
                            cfg.drain_compact_fragments,
                            bridge.clone(),
                            aux.clone(),
                        )?,
                    ),
                    GFP_KERNEL,
                )?;
            }
        }
        // Keep `afk_eps` sorted ascending (`0x20..0x2d`) so `iter()` walks
        // ascending on wake and `iter().rev()` walks descending on retire!
        afk_eps.as_mut_slice().sort_unstable_by_key(|(ep, _)| *ep);

        let fe_held = !pm.fe_dev.is_null();
        let cpu_held = !pm.cpu_dev.is_null();
        let pmp_held = !pm.pmp_dev.is_null();
        let shared_held = if iboot_active && pm.has_shared_pmgr {
            // SAFETY: records the running engine in the shared display PMGR;
            // stopped engines stay unvoted.
            let ret = unsafe { shim::appledrm_subsys_shared_pmgr_set(&pm, true) };
            if ret < 0 {
                return Err(Error::from_errno(ret));
            }
            true
        } else {
            false
        };
        let bridge_for_rtk = bridge.clone();
        let initial_power =
            EnginePower::new(iboot_active, fe_held, cpu_held, pmp_held, shared_held);
        let initial_state = initial_power.state;
        let engine = Arc::pin_init(
            try_pin_init!(DcpEngine {
                id: engine_id,
                cfg,
                of_phandle,
                dev: pdev.as_ref().into(),
                dev_raw,
                pm,
                power_lock <- kernel::new_mutex!(initial_power, "dcp_pwr"),
                state_shadow <- kernel::new_spinlock!(initial_state, "dcp_state_shadow"),
                pending_async_fail: AtomicU8::new(0),
                recovery_attempts_shadow: AtomicU32::new(0),
                asc_mmio,
                bridge,
                iomfb,
                dptx,
                system_ep,
                iboot_ep,
                dpavserv,
                av,
                afk_eps,
                rtkit <- kernel::new_mutex!(None, "dcp_rtkit"),
                iboot_active,
            }),
            GFP_KERNEL,
        )?;

        let rtk = KBox::pin(
            rtkit::RtKit::<DcpRtkitOps>::new(pdev.as_ref(), None, 0, engine.clone())?,
            GFP_KERNEL,
        )?;
        let rtk_raw: *const rtkit::RtKit<DcpRtkitOps> = &*rtk;
        *engine.rtkit.lock() = Some(rtk);
        bridge_for_rtk.set_rtkit(rtk_raw);

        pr_info!(
            "appledrm: probed Layer-1 engine {} ({}, abi={:?}, planes={}, iboot_active={})\n",
            engine.id.0,
            cfg.name,
            cfg.iomfb_abi,
            cfg.plane_caps.max_planes,
            iboot_active
        );

        if let Err(e) = coordinator::register_engine(engine.clone()) {
            // The RTKit client holds an engine reference; destroy it so the
            // engine does not outlive this failed probe.
            engine.shutdown();
            return Err(e);
        }
        Ok(DcpEngineDriver { engine })
    }
}

impl Drop for DcpEngineDriver {
    fn drop(&mut self) {
        // Out of the fabric first, so nothing routes to the engine any more;
        // then stop it before its devm resources (MMIO, PM domains) go away.
        coordinator::unregister_engine(self.engine.id);
        self.engine.shutdown();
    }
}
