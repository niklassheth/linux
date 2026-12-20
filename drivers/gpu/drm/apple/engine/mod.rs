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
use core::sync::atomic::{AtomicBool, Ordering};

use kernel::{
    c_str,
    clk::OptionalClk,
    device::Core,
    dma::{Device as DmaDevice, DmaMask},
    io::{mem::DevresExclusiveIoMem, Io, IoSysMap, Region, SysMem},
    of,
    platform,
    prelude::*,
    soc::apple::rtkit,
    sync::{Arc, ArcBorrow, Mutex, SpinLock},
    time::{delay::fsleep, Delta},
};

use crate::common::mem::PhysRange;
use crate::config::ChipConfig;
use crate::coordinator;
use crate::engine::iomfb::{IomfbCore, SwapSubmission};
use crate::engine::lifecycle::{EngineLifecycle, EngineState};
use crate::iface::{ModeSelection, PowerTransition};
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
        pr_err!("engine {} ({}) RTKit crashed!\n", data.id.0, data.cfg.name);
        data.lifecycle.lock().mark_crashed();
        data.iomfb.mark_crashed();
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
    /// Bound `struct device *` for DMA/OF/PM shims.
    dev_raw: *mut c_void,
    /// Power domain & PMP report handles.
    pm: PmHandles,
    /// Tracks balanced runtime-PM / domain holds across retire and wake.
    fe_pm_held: AtomicBool,
    cpu_pm_held: AtomicBool,
    pmp_pm_held: AtomicBool,
    dev_rpm_held: AtomicBool,
    shared_pmgr_held: AtomicBool,
    dart_streams_disabled: AtomicBool,
    /// Serializes full cold-boot, retained-wake, and retirement transitions on this engine.
    #[pin]
    power_lock: Mutex<()>,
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
    /// Engine power & boot lifecycle FSM.
    #[pin]
    lifecycle: Mutex<EngineLifecycle>,
    /// Whether this engine has completed initial IOMFB startup.
    started: AtomicBool,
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
        self.lifecycle.lock().was_iboot_active()
    }

    /// Returns current lifecycle state (`ColdOff`, `Booting`, `Running`, `Parked`, `Crashed`).
    pub(crate) fn state(&self) -> EngineState {
        self.lifecycle.lock().state()
    }

    /// Returns `(fe_held, cpu_held, pmp_held, shared_pmgr_held, dart_disabled)` for debugfs.
    pub(crate) fn pm_summary(&self) -> (bool, bool, bool, bool, bool) {
        (
            self.fe_pm_held.load(Ordering::Acquire),
            self.cpu_pm_held.load(Ordering::Acquire),
            self.pmp_pm_held.load(Ordering::Acquire),
            self.shared_pmgr_held.load(Ordering::Acquire),
            self.dart_streams_disabled.load(Ordering::Acquire),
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

    /// Wakes the engine from `ColdOff` / `Parked`:
    /// - From `Parked`: runs the captured retained resume order (`fe` on ->
    ///   `cpu` on -> PMP vote on -> shared display PMGR set -> DART retained
    ///   streams on -> `rearm_retained` -> ASC CPU run -> `boot_retained` ->
    ///   ascending AFK `retained_resume` -> DPTX connect).
    /// - From `ColdOff` / initial `Booting`: powers domains + PMP + shared PMGR,
    ///   wakes RTKit, starts IOMFB & AFK endpoints, optionally attaches `phy`
    ///   before `SET_SHMEM`, and runs IOMFB startup.
    ///
    /// A wake that fails part-way leaves the hardware in an unknown state, so
    /// the engine is marked `Crashed` rather than retried along another path.
    pub(crate) fn wake_and_boot_with_phy(&self, phy: Option<Arc<dyn DptxPhyOps>>) -> Result<()> {
        let _pwr_guard = self.power_lock.lock();
        self.wake_and_boot_locked(phy)
    }

    fn wake_and_boot_locked(&self, phy: Option<Arc<dyn DptxPhyOps>>) -> Result<()> {
        let cur_state = self.lifecycle.lock().state();

        match cur_state {
            EngineState::Running => {
                if let Some(p) = phy {
                    self.attach_dptx_phy(p)?;
                }
                return Ok(());
            }
            EngineState::Crashed => return Err(EIO),
            _ => {}
        }

        let res = if cur_state == EngineState::Parked {
            self.resume_retained_locked()
        } else {
            // Cold boot or initial iBoot-active adoption (`ColdOff` / `Booting`).
            self.lifecycle.lock().mark_booting();
            self.cold_boot_locked(phy.clone())
        };
        if let Err(e) = res {
            pr_err!(
                "appledrm: engine {} ({}) failed to start from {:?}: {:?}\n",
                self.id.0,
                self.cfg.name,
                cur_state,
                e
            );
            self.lifecycle.lock().mark_crashed();
            return Err(e);
        }
        self.iomfb.set_online();
        self.lifecycle.lock().mark_running();

        if cur_state == EngineState::Parked {
            pr_info!(
                "appledrm: engine {} ({}) resumed from retained Parked state\n",
                self.id.0,
                self.cfg.name
            );
            if let Some(p) = phy {
                self.attach_dptx_phy(p)?;
            }
        }
        Ok(())
    }

    fn resume_retained_locked(&self) -> Result<()> {
        self.power_fe(true)?;
        self.dev_rpm_power(true)?;
        self.power_cpu(true)?;
        self.pmp_report(true)?;
        self.shared_pmgr(true)?;
        self.dart_retained_streams(true)?;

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

    fn cold_boot_locked(&self, phy: Option<Arc<dyn DptxPhyOps>>) -> Result<()> {
        self.power_fe(true)?;
        self.dev_rpm_power(true)?;
        self.power_cpu(true)?;
        self.pmp_report(true)?;
        self.shared_pmgr(true)?;
        self.dart_retained_streams(true)?;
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

        if let Some(p) = phy {
            if let Err(e) = self.attach_dptx_phy(p) {
                pr_warn!(
                    "appledrm: engine {} initial attach_dptx_phy err: {:?}\n",
                    self.id.0,
                    e
                );
            }
        }

        self.iomfb.set_online();
        self.iomfb.start_shmem()?;

        if !self.started.load(Ordering::Acquire) {
            self.iomfb.run_startup()?;
            self.started.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// Wakes the engine from `ColdOff` / `Parked` without attaching a new PHY.
    pub(crate) fn wake_and_boot(&self) -> Result<()> {
        self.wake_and_boot_with_phy(None)
    }

    /// Attaches a physical output port's DPTX PHY, waits for `dcpdptx-port-epic`
    /// announcement (starting deferred compact port 0), and connects the port.
    pub(crate) fn attach_dptx_phy(&self, phy: Arc<dyn DptxPhyOps>) -> Result<()> {
        let Some(dptx) = self.dptx.as_ref() else {
            return Ok(());
        };
        let (core, atc) = phy.dptx_target();
        let managed = phy.is_typec_managed();
        dptx.attach_phy(phy);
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
    pub(crate) fn retire(&self) -> Result<()> {
        let _pwr_guard = self.power_lock.lock();
        self.park_locked(false)
    }

    /// Parks the engine while its sink stays attached (panel blanking): the
    /// connection state and mode catalog are kept for the following wake.
    pub(crate) fn park(&self) -> Result<()> {
        let _pwr_guard = self.power_lock.lock();
        self.park_locked(true)
    }

    /// Powers the engine down in the captured order.
    ///
    /// - An engine Linux never started whose coprocessor is running is
    ///   started first, so that its firmware can be parked like any other
    ///   (Linux policy: the captures only show engines macOS had booted).
    /// - An engine Linux never started whose coprocessor is stopped only has
    ///   its votes and domains dropped.
    /// - From `Running`: output off and PHY detached -> IOMFB retirement
    ///   notification -> AFK `retained_idle` in descending endpoint order ->
    ///   RTKit AP idle -> IOP idle -> park -> ASC CPU stop -> DART retained
    ///   streams off -> PMP vote off -> shared display PMGR clear -> `cpu`
    ///   off -> `fe` off (`Parked`).
    fn park_locked(&self, keep_sink: bool) -> Result<()> {
        if !self.started.load(Ordering::Acquire) && self.is_asc_running() {
            pr_info!(
                "appledrm: engine {} ({}) starting firmware left running at boot to park it\n",
                self.id.0,
                self.cfg.name
            );
            self.wake_and_boot_locked(None)?;
            // Let the initial AFK service announcements drain before parking.
            fsleep(Delta::from_millis(100));
        }

        let cur_state = self.lifecycle.lock().state();
        if cur_state == EngineState::Crashed {
            return Err(EIO);
        }
        if cur_state == EngineState::Parked {
            return Ok(());
        }
        if cur_state == EngineState::ColdOff && !self.fe_pm_held.load(Ordering::Acquire) {
            return Ok(());
        }

        if !self.started.load(Ordering::Acquire) {
            let res = self.power_down_cold_locked();
            if res.is_err() {
                self.lifecycle.lock().mark_crashed();
            } else {
                self.lifecycle.lock().mark_cold_off();
                pr_info!(
                    "appledrm: engine {} ({}) powered down cold-unused engine\n",
                    self.id.0,
                    self.cfg.name
                );
            }
            return res;
        }

        self.disable_output();
        self.detach_dptx_phy();
        if !keep_sink {
            self.iomfb.mark_disconnected();
        }

        if let Err(e) = self.park_running_locked() {
            pr_err!(
                "appledrm: engine {} ({}) failed to park: {:?}\n",
                self.id.0,
                self.cfg.name,
                e
            );
            self.iomfb.set_offline();
            self.lifecycle.lock().mark_crashed();
            return Err(e);
        }
        self.lifecycle.lock().mark_parked();
        pr_info!(
            "appledrm: engine {} ({}) retired to retained Parked state\n",
            self.id.0,
            self.cfg.name
        );
        Ok(())
    }

    fn power_down_cold_locked(&self) -> Result<()> {
        self.iomfb.set_offline();
        self.set_asc_cpu_run(false)?;
        self.dart_retained_streams(false)?;
        self.pmp_report(false)?;
        // The boot state may carry this engine's shared bits without Linux
        // having set them, so clear them unconditionally.
        self.shared_pmgr_write(false)?;
        self.power_cpu(false)?;
        self.dev_rpm_power(false)?;
        self.power_fe(false)
    }

    fn park_running_locked(&self) -> Result<()> {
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
                pr_warn!("appledrm: engine {} rtkit idle_ap failed: {:?}\n", self.id.0, e);
                return Err(e);
            }
            if let Err(e) = rtk.as_mut().idle_iop() {
                pr_warn!("appledrm: engine {} rtkit idle_iop failed: {:?}\n", self.id.0, e);
                return Err(e);
            }
            if let Err(e) = rtk.as_mut().park() {
                pr_warn!("appledrm: engine {} rtkit park failed: {:?}\n", self.id.0, e);
                return Err(e);
            }
        }

        self.set_asc_cpu_run(false)?;
        self.dart_retained_streams(false)?;
        self.pmp_report(false)?;
        self.shared_pmgr(false)?;
        self.power_cpu(false)?;
        self.dev_rpm_power(false)?;
        self.power_fe(false)
    }

    /// Stops the engine for driver unbind: no further calls or messages are
    /// sent, the coprocessor is parked if it runs, and the RTKit client is
    /// destroyed. Destroying the client also releases the engine reference
    /// it holds for its callbacks, which is what lets the engine be freed.
    pub(crate) fn shutdown(&self) {
        let _pwr_guard = self.power_lock.lock();
        if self.lifecycle.lock().state() == EngineState::Running {
            let _ = self.park_locked(false);
        }
        let _ = self.power_cpu(false);
        let _ = self.dev_rpm_power(false);
        let _ = self.power_fe(false);
        self.iomfb.set_offline();
        self.bridge.set_rtkit(ptr::null());
        // Callbacks still queued are flushed by the client's destructor; they
        // find the send side closed. Drop it outside the `rtkit` lock.
        let rtk = self.rtkit.lock().take();
        drop(rtk);
    }

    /// Programs display mode & enables display power on this engine.
    pub(crate) fn enable_output(&self, sel: ModeSelection) -> Result<()> {
        self.wake_and_boot()?;
        self.iomfb.set_power_state(true, PowerTransition::None)?;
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

    fn power_fe(&self, on: bool) -> Result<()> {
        if self.pm.fe_dev.is_null() || on == self.fe_pm_held.load(Ordering::Acquire) {
            return Ok(());
        }
        // SAFETY: `pm.fe_dev` is an attached PM domain device.
        let ret = unsafe { shim::appledrm_subsys_pm_power(self.pm.fe_dev, on) };
        // A failed power-off has still given up this engine's reference.
        if ret >= 0 || !on {
            self.fe_pm_held.store(on, Ordering::Release);
        }
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(())
        }
    }

    fn power_cpu(&self, on: bool) -> Result<()> {
        if self.pm.cpu_dev.is_null() || on == self.cpu_pm_held.load(Ordering::Acquire) {
            return Ok(());
        }
        // SAFETY: `pm.cpu_dev` is populated strictly from DT `"cpu"` power-domain presence.
        let ret = unsafe { shim::appledrm_subsys_pm_power(self.pm.cpu_dev, on) };
        // A failed power-off has still given up this engine's reference.
        if ret >= 0 || !on {
            self.cpu_pm_held.store(on, Ordering::Release);
        }
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(())
        }
    }

    fn pmp_report(&self, active: bool) -> Result<()> {
        if self.pm.pmp_dev.is_null() || active == self.pmp_pm_held.load(Ordering::Acquire) {
            return Ok(());
        }
        // SAFETY: `pm.pmp_dev` is a devm-managed PMP vote consumer device.
        let ret = unsafe { shim::appledrm_subsys_pmp_set(self.pm.pmp_dev, active) };
        // A failed vote drop has still given up this engine's reference.
        if ret >= 0 || !active {
            self.pmp_pm_held.store(active, Ordering::Release);
        }
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(())
        }
    }

    fn shared_pmgr(&self, active: bool) -> Result<()> {
        if !self.pm.has_shared_pmgr || active == self.shared_pmgr_held.load(Ordering::Acquire) {
            return Ok(());
        }
        self.shared_pmgr_write(active)
    }

    fn shared_pmgr_write(&self, active: bool) -> Result<()> {
        if !self.pm.has_shared_pmgr {
            return Ok(());
        }
        // SAFETY: `self.pm` holds a valid syscon regmap when `has_shared_pmgr` is true.
        let ret = unsafe { shim::appledrm_subsys_shared_pmgr_set(&self.pm, active) };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            self.shared_pmgr_held.store(active, Ordering::Release);
            Ok(())
        }
    }

    fn dev_rpm_power(&self, on: bool) -> Result<()> {
        if on == self.dev_rpm_held.load(Ordering::Acquire) {
            return Ok(());
        }
        if on {
            // SAFETY: `self.dev_raw` and optional `self.bridge.piodma_raw` are valid devices.
            let ret = unsafe { shim::appledrm_subsys_dev_rpm_power(self.dev_raw, true) };
            if ret < 0 {
                return Err(Error::from_errno(ret));
            }
            if !self.bridge.piodma_raw.is_null() {
                let pret =
                    unsafe { shim::appledrm_subsys_dev_rpm_power(self.bridge.piodma_raw, true) };
                if pret < 0 {
                    let _ = unsafe { shim::appledrm_subsys_dev_rpm_power(self.dev_raw, false) };
                    return Err(Error::from_errno(pret));
                }
            }
        } else {
            if !self.bridge.piodma_raw.is_null() {
                let _ =
                    unsafe { shim::appledrm_subsys_dev_rpm_power(self.bridge.piodma_raw, false) };
            }
            let _ = unsafe { shim::appledrm_subsys_dev_rpm_power(self.dev_raw, false) };
        }
        self.dev_rpm_held.store(on, Ordering::Release);
        Ok(())
    }

    fn dart_retained_streams(&self, enable: bool) -> Result<()> {
        if enable {
            if !self.dart_streams_disabled.load(Ordering::Acquire) {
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
            self.dart_streams_disabled.store(false, Ordering::Release);
        } else {
            if self.dart_streams_disabled.load(Ordering::Acquire) {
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
            self.dart_streams_disabled.store(true, Ordering::Release);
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

    fn is_asc_running(&self) -> bool {
        self.asc_mmio
            .try_access()
            .is_some_and(|g| (g.read32(ASC_CPU_CONTROL) & ASC_CPU_CONTROL_RUN) != 0)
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
        let engine = Arc::pin_init(
            try_pin_init!(DcpEngine {
                id: engine_id,
                cfg,
                of_phandle,
                dev_raw,
                pm,
                fe_pm_held: AtomicBool::new(fe_held),
                cpu_pm_held: AtomicBool::new(cpu_held),
                pmp_pm_held: AtomicBool::new(pmp_held),
                dev_rpm_held: AtomicBool::new(true),
                shared_pmgr_held: AtomicBool::new(shared_held),
                dart_streams_disabled: AtomicBool::new(false),
                power_lock <- kernel::new_mutex!((), "dcp_pwr"),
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
                lifecycle <- kernel::new_mutex!(
                    EngineLifecycle::new(iboot_active),
                    "dcp_lifecycle"
                ),
                started: AtomicBool::new(false),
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
