// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer 1: Self-contained `DcpEngine` platform driver.
//!
//! Each `DcpEngine` owns strictly its own coprocessor hardware:
//! - `coproc` (ASC) MMIO + `disp-*` MMIO physical register allowlist
//! - `dcp_dart` coherent DMA + optional `piodma` IOMMU device
//! - `power-domains` (`fe`, and `cpu` ONLY when `PowerModel::DirectPmgrCpu`) + `apple,pmp-report`
//! - `RtKit<DcpRtkitOps>` + `AfkEndpoint`s (`0x20..0x37`) + `IomfbCore`
//!
//! A `DcpEngine` has ZERO hardcoded ownership of HDMI, Type-C, or eDP physical
//! ports; the Layer-3 [`DisplayFabric`] coordinator dynamically routes ports
//! onto idle engines on hotplug and retires engines when disconnected.

pub mod iomfb;
pub mod lifecycle;
pub mod os_parser;

use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

use kernel::{
    c_str,
    device::Core,
    dma::{Device as DmaDevice, DmaMask},
    io::{IoSysMap, Region, SysMem},
    of,
    platform,
    prelude::*,
    soc::apple::rtkit,
    sync::{Arc, ArcBorrow, Mutex},
};

use crate::common::mem::PhysRange;
use crate::config::{ChipConfig, PowerModel};
use crate::coordinator;
use crate::engine::iomfb::{IomfbCore, IomfbHostOps, SwapSubmission};
use crate::engine::lifecycle::{EngineLifecycle, EngineState};
use crate::iface::{ModeSelection, PowerTransition};
use crate::shim::{self, PmHandles};
use crate::transport::{
    afk::{AfkEndpoint, AfkRingBuffer, RtkitTx},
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

/// Size of the ASC coprocessor register window (`ASC_CPU_CONTROL` at `0x44`).
const ASC_MMIO_SIZE: usize = 0x1000;

/// Coherent DMA or WC-remapped RTKit buffer implementing `rtkit::Buffer` for
/// RTKit system endpoints (crashlog, syslog, oslog, ioreport).
pub struct DcpRtkitBuf {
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
pub struct DcpRtkitOps;

#[vtable]
impl rtkit::Operations for DcpRtkitOps {
    const QUIRKS: rtkit::Quirks = rtkit::Quirks::OSLOG_ACK;
    type Data = Arc<DcpEngine>;
    type Buffer = DcpRtkitBuf;

    fn crashed(data: ArcBorrow<'_, DcpEngine>, _crashlog: Option<&[u8]>) {
        pr_err!("engine {} ({}) RTKit crashed!\n", data.id.0, data.cfg.name);
        data.lifecycle.lock().mark_crashed();
        data.iomfb.mark_crashed();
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

/// Thin bridge giving `AfkEndpoint` and `IomfbCore` access to `DcpEngine`
/// without cyclic ownership loops.
struct EngineTransportBridge {
    engine_id: EngineId,
    dev_raw: *mut c_void,
    piodma_raw: *mut c_void,
    bw_scratch: Option<(u64, u32)>,
    clk_hz: u64,
    rtkit_ptr: core::sync::atomic::AtomicPtr<c_void>,
}

// SAFETY: `dev_raw` and `piodma_raw` remain valid while the owning `DcpEngine`
// platform device is bound; `rtkit_ptr` is cleared before `RtKit` drops.
unsafe impl Send for EngineTransportBridge {}
unsafe impl Sync for EngineTransportBridge {}

impl EngineTransportBridge {
    fn send_rtkit(&self, ep: u8, msg: u64) -> Result<()> {
        let ptr = self.rtkit_ptr.load(Ordering::Acquire);
        if ptr.is_null() {
            return Err(ENODEV);
        }
        // SAFETY: `ptr` points to the pinned `rtkit::RtKit<DcpRtkitOps>` while engine is alive.
        let rtk = unsafe { &*(ptr as *const rtkit::RtKit<DcpRtkitOps>) };
        rtk.send_message_shared(ep, msg, true)
    }
}

impl RtkitTx for EngineTransportBridge {
    fn send(&self, ep: u8, msg: u64) -> Result<()> {
        self.send_rtkit(ep, msg)
    }

    fn alloc_ring(&self, size: usize) -> Result<AfkRingBuffer> {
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

    fn free_ring(&self, buf: AfkRingBuffer) {
        if !buf.cpu_ptr.is_null() && buf.size > 0 {
            // SAFETY: frees coherent DMA buffer allocated by `alloc_ring`.
            unsafe {
                shim::appledrm_subsys_dma_free(buf.dev_raw, buf.size, buf.cpu_ptr, buf.iova);
            }
        }
    }
}

impl IomfbHostOps for EngineTransportBridge {
    fn rtkit_send(&self, ep: u8, msg: u64) -> Result<()> {
        self.send_rtkit(ep, msg)
    }

    fn dma_alloc_dcp(&self, size: usize) -> Result<(*mut u8, u64)> {
        let mut dva = 0u64;
        // SAFETY: `self.dev_raw` is a valid bound platform `struct device *`.
        let cpu = unsafe { shim::appledrm_subsys_dma_alloc(self.dev_raw, size, &mut dva) };
        if cpu.is_null() {
            Err(ENOMEM)
        } else {
            Ok((cpu, dva))
        }
    }

    fn dma_free_dcp(&self, cpu_ptr: *mut u8, dva: u64, size: usize) {
        // SAFETY: frees coherent DMA buffer allocated by `dma_alloc_dcp`.
        unsafe { shim::appledrm_subsys_dma_free(self.dev_raw, size, cpu_ptr, dva) };
    }

    fn dma_map_reg(&self, paddr: u64, size: usize) -> Result<u64> {
        let mut dva = 0u64;
        // SAFETY: `self.dev_raw` is a valid bound platform `struct device *`.
        let ret = unsafe { shim::appledrm_subsys_dma_map_reg(self.dev_raw, paddr, size, &mut dva) };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(dva)
        }
    }

    fn dma_unmap_reg(&self, dva: u64, size: usize) {
        // SAFETY: unmaps a register window previously mapped via `dma_map_reg`.
        unsafe { shim::appledrm_subsys_dma_unmap_reg(self.dev_raw, dva, size) };
    }

    fn piodma_map(&self, cpu_ptr: *mut u8, dva: u64, size: usize) -> Result<u64> {
        let mut iova = 0u64;
        // SAFETY: `piodma_raw` (optional), `dev_raw`, and `cpu_ptr` are valid pointers.
        let ret = unsafe {
            shim::appledrm_subsys_piodma_map(
                self.piodma_raw,
                self.dev_raw,
                cpu_ptr,
                dva,
                size,
                &mut iova,
            )
        };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            Ok(iova)
        }
    }

    fn piodma_unmap(&self, dva: u64, size: usize) {
        // SAFETY: unmaps a buffer previously mapped via `piodma_map`.
        unsafe { shim::appledrm_subsys_piodma_unmap(self.piodma_raw, dva, size) };
    }

    fn bw_scratch_paddr(&self) -> Option<(u64, u32)> {
        self.bw_scratch
    }

    fn display_clock_hz(&self) -> u64 {
        self.clk_hz
    }

    fn read_dt_prop(&self, name: &str, out: &mut [u8]) -> Result<usize> {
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

    fn cntvct_ticks(&self) -> u64 {
        // SAFETY: reads ARM64 CNTVCT_EL0 arch counter.
        unsafe { shim::appledrm_subsys_cntvct() }
    }

    fn on_hotplug(&self, connected: bool) {
        coordinator::notify_engine_hotplug(self.engine_id, connected);
    }

    fn on_swap_complete(&self, swap_id: u32, hw_ts_ticks: u64) {
        coordinator::notify_engine_swap_complete(self.engine_id, swap_id, hw_ts_ticks);
    }
}

/// Complete Layer-1 DCP display coprocessor engine instance.
#[pin_data(PinnedDrop)]
pub struct DcpEngine {
    /// Stable fabric engine ID (maps 1:1 to DRM CRTC index).
    pub id: EngineId,
    /// Declarative per-SoC / per-engine hardware configuration.
    pub cfg: &'static ChipConfig,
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
    /// Coprocessor ASC MMIO base pointer (`ASC_CPU_CONTROL` at `+0x44`).
    asc_mmio_raw: *mut c_void,
    /// Shared transport bridge used by `AfkEndpoint`s and `IomfbCore`.
    bridge: Arc<EngineTransportBridge>,
    /// IOMFB protocol core (`0x37`).
    pub iomfb: Arc<IomfbCore>,
    /// DPTX service handler (`0x2a` or `0x2c`, if external engine).
    pub dptx: Option<Arc<DptxService>>,
    /// System endpoint handler (`0x20`).
    pub system_ep: Arc<SystemEndpointHandler>,
    /// iBoot endpoint handler (`0x23`).
    pub iboot_ep: Arc<IbootEndpointHandler>,
    /// EDID / DPAV service handler (`0x24`).
    pub dpavserv: Arc<DpavServHandler>,
    /// Audio / CEC service handler (`0x29`).
    pub av: Option<Arc<AvServiceHandler>>,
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
    /// Returns the opaque DT `struct device_node *` identity for this engine.
    pub fn of_node(&self) -> *const c_void {
        // SAFETY: `self.dev_raw` is valid for the lifetime of `DcpEngine`.
        unsafe { shim::appledrm_subsys_dev_of_node(self.dev_raw) }
    }

    /// Returns whether this engine's DT node declares `apple,dp-altmode`.
    pub fn is_dp_altmode(&self) -> bool {
        // SAFETY: `self.dev_raw` is valid for the lifetime of `DcpEngine`.
        unsafe { shim::appledrm_subsys_of_has_prop(self.dev_raw, c"apple,dp-altmode".as_char_ptr()) }
    }

    /// Returns whether this engine was already lit by iBoot at kernel probe.
    pub fn was_iboot_active(&self) -> bool {
        self.lifecycle.lock().was_iboot_active()
    }

    /// Returns current lifecycle state (`ColdOff`, `Booting`, `Running`, `Parked`, `Crashed`).
    pub fn state(&self) -> EngineState {
        self.lifecycle.lock().state()
    }

    /// Returns `(fe_held, cpu_held, pmp_held, shared_pmgr_held, dart_disabled)` for debugfs.
    pub fn pm_summary(&self) -> (bool, bool, bool, bool, bool) {
        (
            self.fe_pm_held.load(Ordering::Acquire),
            self.cpu_pm_held.load(Ordering::Acquire),
            self.pmp_pm_held.load(Ordering::Acquire),
            self.shared_pmgr_held.load(Ordering::Acquire),
            self.dart_streams_disabled.load(Ordering::Acquire),
        )
    }

    /// Finds the AFK endpoint registered for `ep`.
    pub fn afk_endpoint(&self, ep: u8) -> Option<&Arc<AfkEndpoint>> {
        self.afk_eps.iter().find(|(num, _)| *num == ep).map(|(_, e)| e)
    }

    /// Dispatches an incoming 64-bit RTKit message to `IomfbCore` or the matching `AfkEndpoint`.
    pub fn dispatch_rtkit_message(&self, endpoint: u8, message: u64) {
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
    /// - From `Parked`: executes the exact HV-verified retained resume sequence
    ///   (`fe` on -> `cpu` on -> PMP vote on -> `PMGR-DISP-SHARED` set -> DART
    ///   retained streams on -> `rearm_retained` (`0x20001`) -> `COPROC + 0x44 = 0x10`
    ///   -> `boot_retained` -> ascending AFK `retained_resume` `0x20..0x2d` -> DPTX connect).
    /// - From `ColdOff` / initial `Booting`: powers domains + PMP + shared PMGR,
    ///   wakes RTKit, starts IOMFB & AFK endpoints, optionally attaches `phy`
    ///   before `SET_SHMEM`, and runs IOMFB startup.
    pub fn wake_and_boot_with_phy(&self, phy: Option<Arc<dyn DptxPhyOps>>) -> Result<()> {
        let _pwr_guard = self.power_lock.lock();
        let cur_state = self.lifecycle.lock().state();

        if cur_state == EngineState::Running {
            if let Some(p) = phy {
                self.attach_dptx_phy(p)?;
            }
            return Ok(());
        }
        if cur_state == EngineState::Crashed {
            return Err(EIO);
        }

        if cur_state == EngineState::Parked {
            self.lifecycle.lock().mark_booting();
            self.power_fe(true)?;
            self.dev_rpm_power(true)?;
            self.power_cpu(true)?;
            self.pmp_report(true)?;
            self.shared_pmgr(true)?;
            self.dart_retained_streams(true)?;

            if self.cfg.power_model == PowerModel::ProtectedHostEp30 {
                self.second_host_power(true)?;
            }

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

            // Reconnect started AFK rings in ascending endpoint order (`0x20..0x2d`).
            for (_, afk) in self.afk_eps.iter() {
                afk.retained_resume()?;
            }

            self.lifecycle.lock().mark_running();
            pr_info!(
                "appledrm: engine {} ({}) resumed from retained Parked state\n",
                self.id.0,
                self.cfg.name
            );

            if let Some(p) = phy {
                self.attach_dptx_phy(p)?;
            }
            return Ok(());
        }

        // Cold boot or initial iBoot-active adoption (`ColdOff` / `Booting`).
        self.lifecycle.lock().mark_booting();
        self.power_fe(true)?;
        self.dev_rpm_power(true)?;
        self.power_cpu(true)?;
        self.pmp_report(true)?;
        self.shared_pmgr(true)?;
        self.dart_retained_streams(true)?;

        if self.cfg.power_model == PowerModel::ProtectedHostEp30 {
            self.second_host_power(true)?;
        } else {
            self.set_asc_cpu_run(true)?;
        }

        {
            let mut rtk_guard = self.rtkit.lock();
            let rtk = (*rtk_guard).as_mut().ok_or(ENODEV)?;
            rtk.as_mut().wake()?;
            if rtk.has_endpoint(IOMFB_ENDPOINT) {
                let _ = rtk.as_mut().start_endpoint(IOMFB_ENDPOINT);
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
                {
                    let mut rtk_guard = self.rtkit.lock();
                    if let Some(rtk) = (*rtk_guard).as_mut() {
                        let _ = rtk.as_mut().start_endpoint(*ep);
                    }
                }
                let _ = afk.start();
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
                let _ = afk.wait_ready(1000);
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

        self.iomfb.start_shmem()?;

        if !self.started.swap(true, Ordering::AcqRel) {
            let _ = self.iomfb.run_startup();
        }

        self.lifecycle.lock().mark_running();
        Ok(())
    }

    /// Wakes the engine from `ColdOff` / `Parked` without attaching a new PHY.
    pub fn wake_and_boot(&self) -> Result<()> {
        self.wake_and_boot_with_phy(None)
    }

    /// Attaches a physical output port's DPTX PHY, waits for `dcpdptx-port-epic`
    /// announcement (starting deferred compact port 0), and connects the port.
    pub fn attach_dptx_phy(&self, phy: Arc<dyn DptxPhyOps>) -> Result<()> {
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
    pub fn detach_dptx_phy(&self) {
        if let Some(dptx) = self.dptx.as_ref() {
            if let Some(ep) = self.afk_endpoint(self.cfg.dptx_endpoint) {
                let _ = dptx.disconnect_port(ep);
            }
            dptx.detach_phy();
        }
    }

    /// Retires an idle engine using the exact HV-verified sequence:
    /// - If never started by Linux and ASC is already stopped (`ColdOff`):
    ///   disables DART streams, drops PMP vote, clears `PMGR-DISP-SHARED`,
    ///   and powers down `cpu` -> `fe`.
    /// - If iBoot left ASC running without a routed port, adopts RTKit/IOMFB
    ///   cleanly first so firmware enters retained `Parked` sleep cleanly.
    /// - From `Running`: disables output & detaches PHY -> IOMFB `A500` ->
    ///   AFK `retained_idle` in descending EP order `0x2d..0x20` -> RTKit
    ///   `idle_ap` -> `idle_iop` -> `park` (`0x21100`) -> `COPROC + 0x44 = 0`
    ///   -> DART retained streams off -> PMP vote off -> `PMGR-DISP-SHARED`
    ///   clear -> `cpu` off -> `fe` off (`Parked`).
    pub fn retire(&self) -> Result<()> {
        if !self.cfg.supports_retirement {
            return Ok(());
        }

        // If iBoot left this unused engine running before Linux started RTKit,
        // adopt it cleanly first and let initial AFK service announcements drain
        // so firmware parks into retained state safely.
        if !self.started.load(Ordering::Acquire) && self.is_asc_running() {
            pr_info!(
                "appledrm: engine {} ({}) adopting iBoot-active idle engine before retirement\n",
                self.id.0,
                self.cfg.name
            );
            self.wake_and_boot()?;
            // SAFETY: brief 100 ms settle so async AFK service announcements drain.
            unsafe { shim::appledrm_subsys_msleep(100) };
        }

        let _pwr_guard = self.power_lock.lock();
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
            self.set_asc_cpu_run(false)?;
            self.dart_retained_streams(false)?;
            self.pmp_report(false)?;
            self.shared_pmgr(false)?;
            self.power_cpu(false)?;
            self.dev_rpm_power(false)?;
            self.power_fe(false)?;
            self.lifecycle.lock().mark_cold_off();
            pr_info!(
                "appledrm: engine {} ({}) powered down cold-unused engine\n",
                self.id.0,
                self.cfg.name
            );
            return Ok(());
        }

        self.disable_output();
        self.detach_dptx_phy();
        self.iomfb.mark_disconnected();

        self.iomfb.prepare_retained_sleep()?;

        // Walk AFK rings in descending endpoint order (`0x2d` down to `0x20`).
        for (_, afk) in self.afk_eps.iter().rev() {
            afk.retained_idle()?;
        }

        {
            let mut rtk_guard = self.rtkit.lock();
            if let Some(rtk) = (*rtk_guard).as_mut() {
                rtk.as_mut().idle_ap()?;
                rtk.as_mut().idle_iop()?;
                rtk.as_mut().park()?;
            }
        }

        if self.cfg.power_model == PowerModel::ProtectedHostEp30 {
            let _ = self.second_host_power(false);
        } else {
            self.set_asc_cpu_run(false)?;
        }

        self.dart_retained_streams(false)?;
        self.pmp_report(false)?;
        self.shared_pmgr(false)?;
        self.power_cpu(false)?;
        self.dev_rpm_power(false)?;
        self.power_fe(false)?;
        self.lifecycle.lock().mark_parked();
        pr_info!(
            "appledrm: engine {} ({}) retired to retained Parked state\n",
            self.id.0,
            self.cfg.name
        );
        Ok(())
    }

    /// Programs display mode & enables display power on this engine.
    pub fn enable_output(&self, sel: ModeSelection) -> Result<()> {
        self.wake_and_boot()?;
        self.iomfb.set_power_state(true, PowerTransition::None)?;
        self.iomfb.set_mode(sel)
    }

    /// Aborts swaps, clears active scanout surfaces, and powers off display output.
    pub fn disable_output(&self) {
        if !self.iomfb.is_powered_on() {
            return;
        }
        let _ = self.iomfb.submit_swap(&SwapSubmission {
            clear: true,
            ..Default::default()
        });
        let _ = self.iomfb.abort_swaps();
        let _ = self.iomfb.set_power_state(false, PowerTransition::DisplayOff);
    }

    /// Submits an atomic multi-plane swap frame to firmware.
    pub fn submit_swap(&self, sub: &SwapSubmission) -> Result<u32> {
        self.iomfb.submit_swap(sub)
    }

    fn power_fe(&self, on: bool) -> Result<()> {
        if self.pm.fe_dev.is_null() || on == self.fe_pm_held.load(Ordering::Acquire) {
            return Ok(());
        }
        // SAFETY: `pm.fe_dev` is an attached PM domain device.
        let ret = unsafe { shim::appledrm_subsys_pm_power(self.pm.fe_dev, on) };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            self.fe_pm_held.store(on, Ordering::Release);
            Ok(())
        }
    }

    fn power_cpu(&self, on: bool) -> Result<()> {
        if self.pm.cpu_dev.is_null() || on == self.cpu_pm_held.load(Ordering::Acquire) {
            return Ok(());
        }
        // SAFETY: `pm.cpu_dev` is populated strictly from DT `"cpu"` power-domain presence.
        let ret = unsafe { shim::appledrm_subsys_pm_power(self.pm.cpu_dev, on) };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            self.cpu_pm_held.store(on, Ordering::Release);
            Ok(())
        }
    }

    fn pmp_report(&self, active: bool) -> Result<()> {
        if self.pm.pmp_dev.is_null() || active == self.pmp_pm_held.load(Ordering::Acquire) {
            return Ok(());
        }
        // SAFETY: `pm.pmp_dev` is a devm-managed PMP vote consumer device.
        let ret = unsafe { shim::appledrm_subsys_pmp_set(self.pm.pmp_dev, active) };
        if ret < 0 {
            Err(Error::from_errno(ret))
        } else {
            self.pmp_pm_held.store(active, Ordering::Release);
            Ok(())
        }
    }

    fn shared_pmgr(&self, active: bool) -> Result<()> {
        if !self.pm.has_shared_pmgr || active == self.shared_pmgr_held.load(Ordering::Acquire) {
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

    fn set_asc_cpu_run(&self, run: bool) -> Result<()> {
        if self.asc_mmio_raw.is_null() {
            return Ok(());
        }
        // SAFETY: `asc_mmio_raw` is our ioremap'd `coproc` ASC register base;
        // `ASC_CPU_CONTROL` lives at offset `0x44`, bit 4 = `CPU_RUN`.
        unsafe {
            let reg = (self.asc_mmio_raw as *mut u8).add(0x44).cast::<u32>();
            let cur = ptr::read_volatile(reg);
            let next = if run { cur | (1 << 4) } else { cur & !(1 << 4) };
            ptr::write_volatile(reg, next);
            if !run {
                ptr::write_volatile(reg, next);
            }
            let verify = ptr::read_volatile(reg);
            if ((verify & (1 << 4)) != 0) != run {
                return Err(EIO);
            }
        }
        Ok(())
    }

    fn is_asc_running(&self) -> bool {
        if self.asc_mmio_raw.is_null() {
            return false;
        }
        // SAFETY: reads `ASC_CPU_CONTROL` at offset `0x44`.
        unsafe {
            let reg = (self.asc_mmio_raw as *const u8).add(0x44).cast::<u32>();
            (ptr::read_volatile(reg) & (1 << 4)) != 0
        }
    }

    fn second_host_power(&self, _on: bool) -> Result<()> {
        // Stage-4 hook: secondary protected-host EP 0x30 power transition (`K114s` OLED).
        Ok(())
    }
}

#[pinned_drop]
impl PinnedDrop for DcpEngine {
    fn drop(self: Pin<&mut Self>) {
        self.bridge.rtkit_ptr.store(ptr::null_mut(), Ordering::Release);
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
        (of::DeviceId::new(c_str!("apple,t8132-dcp")), &ChipConfig::T8132_EXT),
        (of::DeviceId::new(c_str!("apple,t8132-dcpext")), &ChipConfig::T8132_EXT),
        (of::DeviceId::new(c_str!("apple,t8132-dcp-panel")), &ChipConfig::T8132_PANEL),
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
pub struct DcpEngineDriver {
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
        // SAFETY: reads optional display clock rate.
        let clk_hz = unsafe { shim::appledrm_subsys_clk_get_rate(dev_raw) };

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
        // SAFETY: `dev_raw` is a valid platform device during probe.
        let asc_mmio_raw = unsafe { shim::appledrm_subsys_ioremap_res0(dev_raw) };
        let iboot_active = if !asc_mmio_raw.is_null() {
            // SAFETY: reads `ASC_CPU_CONTROL` at `+0x44` inside `coproc` MMIO window.
            unsafe { (ptr::read_volatile((asc_mmio_raw as *const u8).add(0x44).cast::<u32>()) & (1 << 4)) != 0 }
        } else {
            false
        };

        let mut dt_dcp_index = 0u32;
        // SAFETY: reads optional deterministic `apple,dcp-index` (`0=dcp, 1=dcpext0, 2=dcpext1`).
        let engine_id = if unsafe {
            shim::appledrm_subsys_of_read_u32_index(
                dev_raw,
                c"apple,dcp-index".as_char_ptr(),
                0,
                &mut dt_dcp_index,
            )
        } == 0
        {
            coordinator::reserve_engine_id(dt_dcp_index)
        } else {
            coordinator::alloc_engine_id()
        };
        let bridge = Arc::new(
            EngineTransportBridge {
                engine_id,
                dev_raw,
                piodma_raw,
                bw_scratch,
                clk_hz,
                rtkit_ptr: core::sync::atomic::AtomicPtr::new(ptr::null_mut()),
            },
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
            .map(|cmds| Arc::new(AvServiceHandler::new(cmds), GFP_KERNEL))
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
        let shared_held = pm.has_shared_pmgr;
        let bridge_for_rtk = bridge.clone();
        let engine = Arc::pin_init(
            try_pin_init!(DcpEngine {
                id: engine_id,
                cfg,
                dev_raw,
                pm,
                fe_pm_held: AtomicBool::new(fe_held),
                cpu_pm_held: AtomicBool::new(cpu_held),
                pmp_pm_held: AtomicBool::new(pmp_held),
                dev_rpm_held: AtomicBool::new(true),
                shared_pmgr_held: AtomicBool::new(shared_held),
                dart_streams_disabled: AtomicBool::new(false),
                power_lock <- kernel::new_mutex!((), "dcp_pwr"),
                asc_mmio_raw,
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
                    EngineLifecycle::new(cfg.power_model, iboot_active),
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
        let rtk_raw = (&*rtk as *const rtkit::RtKit<DcpRtkitOps>) as *mut c_void;
        *engine.rtkit.lock() = Some(rtk);
        bridge_for_rtk.rtkit_ptr.store(rtk_raw, Ordering::Release);

        pr_info!(
            "appledrm: probed Layer-1 engine {} ({}, abi={:?}, power={:?}, planes={}, iboot_active={})\n",
            engine.id.0,
            cfg.name,
            cfg.iomfb_abi,
            cfg.power_model,
            cfg.plane_caps.max_planes,
            iboot_active
        );

        coordinator::register_engine(engine.clone())?;
        Ok(DcpEngineDriver { engine })
    }
}

impl Drop for DcpEngineDriver {
    fn drop(&mut self) {
        coordinator::unregister_engine(self.engine.id);
    }
}
