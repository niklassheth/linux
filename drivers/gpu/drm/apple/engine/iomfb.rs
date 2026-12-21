// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Clean Rust IOMFB RPC engine for M4 (`26.6.2`) and M5 (`27.3.0`) firmware.
//!
//! Directly owns:
//! - 1 MiB coherent shmem region + 6 [`ChannelStack`]s (`CB`, `CMD`, `ASYNC`, `OOB*`)
//! - Zero-trust [`MemTable`] (DART/PIODMA allocations + DT display-register allowlist)
//! - [`SwapTracker`] + direct 24 MHz hardware-timestamp swap-complete notification
//! - Firmware-advertised [`ParsedTimingMode`], [`ParsedColorMode`], [`ParsedDisplayAttrs`]
//! - Both M4 (`26.6.2`) and M5 (`27.3.0`) outbound RPC sequences and `Dxxx`
//!   callback dispatch tables selected strictly via [`IomfbAbi`] (zero `#ifdef`,
//!   zero chip-identity checks).

use core::sync::atomic::{AtomicBool, Ordering};

use kernel::prelude::*;
use kernel::sync::{Arc, CondVar, Mutex};
use kernel::time::{delay::fsleep, msecs_to_jiffies, Delta};

use crate::common::mem::{MemEntryKind, MemTable, PhysRange, IOMMU_PAGE_SIZE};
use crate::common::parser::{parse_m3_timing_params, parse_refresh_intervals};
use crate::common::swap::SwapTracker;
use crate::config::{BacklightModel, ChipConfig, IomfbAbi};
use crate::engine::EngineTransportBridge;
use crate::engine::os_parser::{
    parse_color_elements, parse_display_attributes, parse_timing_elements, ParsedColorMode,
    ParsedDisplayAttrs, ParsedTimingMode,
};
use crate::hw::m4;
use crate::hw::m5;
use crate::hw::wire_common::{
    AbortSwapsReqV26, AllocateBufferReq, AllocateBufferResp, BoolArgV26, GetUintPropResp,
    MapBufReq, MapBufRespV26, MapRegReqModern, MapRegRespModern, ObjPropIntReq, PropEndReq,
    ReadEdtDataReq, ReadEdtDataRespV26, RectWire, RtBandwidthCompact, RtBandwidthLegacy,
    SetDigitalOutModeReq, SetFrameSyncPropsReqV26, SetMatrixReq, SurfaceModern,
    SwapStartReqV26, UnmapPiodmaReqV26, SWAP_COMPLETE_V26_TS0_OFFSET,
    SWAP_COMPLETE_V26_TS2_OFFSET, SWAP_SURFACES,
};
use crate::iface::{M3TimingParams, ModeSelection, PowerTransition, Rect, RefreshIntervals};
use crate::iomfb_rpc::{
    const_cb_false, const_cb_nop, const_cb_true, const_cb_zero, dispatch_rx_callback,
    prepare_tx_packet, raw_cb, resolve_rx_ack, shmem_as_mut_slice, shmem_as_slice, CallbackAction,
    CallbackEntry, ChannelStack, ContextId, IomfbRtkitMsg, SHMEM_SIZE,
};
use crate::transport::endpoints::IOMFB as IOMFB_ENDPOINT;
use crate::wire::{IomfbMethod, Le32, Le64, WireRead, WireWrite};

/// Active multi-plane frame passed from KMS atomic flush to [`IomfbCore::submit_swap`].
pub(crate) struct SwapSubmission {
    /// Active hardware surfaces (`0..=4`).
    pub(crate) surfaces: [Option<(SurfaceModern, u64, Rect, Rect)>; SWAP_SURFACES],
    /// Optional brightness update in nits (staged asynchronously by panel controller).
    pub(crate) brightness_nits: Option<u32>,
    /// Maximum panel nits (used by M5 `LinearNitsWithPlanes` / `OledPanel`).
    pub(crate) max_nits: u32,
    /// Set true when submitting a blank / clear frame.
    pub(crate) clear: bool,
}

impl Default for SwapSubmission {
    fn default() -> Self {
        Self {
            surfaces: [None, None, None, None],
            brightness_nits: None,
            max_nits: 0,
            clear: false,
        }
    }
}

/// Coherent DMA allocation record tracked alongside `MemTable` for safe cleanup.
#[derive(Copy, Clone)]
struct DmaAllocRecord {
    cpu_ptr: *mut u8,
    dva: u64,
    size: usize,
}

// SAFETY: `cpu_ptr` is only freed once when its `MemDescId` is released or dropped.
unsafe impl Send for DmaAllocRecord {}

/// Non-blocking nested startup continuation triggered by `D121`/`D120` (`boot_1`)
/// on the RTKit thread without ever blocking the mailbox worker.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum BootStep {
    Idle,
    AfterSetCreateDfb,
    AfterCreateDefaultFb,
    AfterSetupVideoLimits,
    AfterFlushSupportsPower,
    AfterLateInitSignal,
    AfterSetDisplayRefreshProps,
    AfterUpdateNotifyClients,
}

/// How long a synchronous IOMFB call may stay unanswered before the RPC
/// channel is declared dead.
const RPC_TIMEOUT_MS: u32 = 10_000;

/// Largest response payload a synchronous call can return.
const MAX_RESP_LEN: usize = 256;

/// The part of the IOMFB state that firmware callback handlers work on.
///
/// It is a separate structure from the RPC call stacks so that the callback
/// dispatcher can hold the call stacks and a handler can hold this state at
/// the same time through ordinary disjoint borrows.
struct CbState {
    mem: MemTable,
    dma_ptrs: [Option<DmaAllocRecord>; crate::common::mem::MAX_MAPPINGS],
    swaps: SwapTracker,
    /// Chunked property reassembly buffer (`D127`..`D129` on M4; `D126`..`D128` on M5).
    prop_buf: KVec<u8>,
    /// Parsed firmware display catalog.
    timing_modes: KVec<ParsedTimingMode>,
    color_modes: KVec<ParsedColorMode>,
    attrs: ParsedDisplayAttrs,
    refresh_intervals: RefreshIntervals,
    m3_timing: M3TimingParams,
    /// Non-blocking nested `D121`/`D120` `boot_1` continuation state.
    boot_step: BootStep,
    boot_1_seen: bool,
    connected: bool,
}

/// Mutable IOMFB RPC & property state, initialized in place on the heap.
struct IomfbState {
    shmem_cpu: *mut u8,
    shmem_dva: u64,
    channels: [ChannelStack; 6],
    cb: CbState,
    /// Synchronous outbound call completion slot. Outbound transactions are
    /// serialized by [`IomfbCore::txn`], so there is one outstanding caller.
    ack_seq: u64,
    last_ack_len: usize,
    last_ack_buf: [u8; MAX_RESP_LEN],
    /// The coprocessor is parked or powered down and takes no calls.
    offline: bool,
    boot_cb_ctx: Option<ContextId>,
    /// Boot handshake completion flag (`Initialized`).
    fw_initialized: bool,
    surfaces_cleared: bool,
    active_surface_mask: u32,
    power_state: u64,
    ever_powered_on: bool,
    last_max_nits: u32,
    active_mode: Option<ModeSelection>,
}

// SAFETY: `shmem_cpu` is exclusively accessed while holding `IomfbCore::state`.
unsafe impl Send for IomfbState {}

impl IomfbState {
    /// Allocates `IomfbState` on the heap and initializes every field in
    /// place, so the multi-kilobyte tables never pass through the stack.
    fn new_boxed(disp_regs: &[Option<PhysRange>]) -> Result<KBox<Self>> {
        let mut boxed = KBox::init(
            try_init!(IomfbState {
                shmem_cpu: core::ptr::null_mut(),
                shmem_dva: 0,
                channels <- pin_init::init_array_from_fn(|_| ChannelStack::new()),
                cb <- try_init!(CbState {
                    mem <- MemTable::init(),
                    dma_ptrs <- pin_init::init_array_from_fn(|_| None),
                    swaps: SwapTracker::new(),
                    prop_buf: KVec::new(),
                    timing_modes: KVec::new(),
                    color_modes: KVec::new(),
                    attrs: ParsedDisplayAttrs::default(),
                    refresh_intervals: RefreshIntervals::default(),
                    m3_timing: M3TimingParams::default(),
                    boot_step: BootStep::Idle,
                    boot_1_seen: false,
                    connected: false,
                }),
                ack_seq: 0,
                last_ack_len: 0,
                last_ack_buf <- pin_init::init_array_from_fn(|_| 0u8),
                offline: false,
                boot_cb_ctx: None,
                fw_initialized: false,
                surfaces_cleared: false,
                active_surface_mask: 0,
                power_state: 0,
                ever_powered_on: false,
                last_max_nits: 0,
                active_mode: None,
            }),
            GFP_KERNEL,
        )?;
        for (idx, slot) in disp_regs.iter().enumerate() {
            if let Some(r) = *slot {
                let _ = boxed.cb.mem.set_disp_reg(idx, r);
            }
        }
        Ok(boxed)
    }
}

/// Callback host handed to `dispatch_rx_callback`: the callback-visible state
/// plus the host hooks, borrowed for the duration of one dispatch.
struct CbHost<'a> {
    cfg: &'static ChipConfig,
    ops: &'a EngineTransportBridge,
    st: &'a mut CbState,
    deferred_hotplug: Option<bool>,
    deferred_swap: Option<(u32, u64, u64)>,
    deferred_timing: Option<(u64, u64)>,
}

/// Pre-allocated swap request scratch buffer owned by [`IomfbCore::txn`] so
/// atomic page flips never `kmalloc`/`kfree` on the hot path.
enum SwapScratch {
    M4(KBox<m4::wire::SwapSubmitReq>),
    M5(KBox<m5::wire::SwapSubmitReq>),
}

impl SwapScratch {
    fn new(abi: IomfbAbi) -> Result<Self> {
        match abi {
            IomfbAbi::V26_6M4 => {
                let mut u = KBox::<m4::wire::SwapSubmitReq>::new_uninit(GFP_KERNEL)?;
                // SAFETY: all fields in `m4::wire::SwapSubmitReq` are zero-safe wire primitives.
                let b = unsafe {
                    core::ptr::write_bytes(u.as_mut_ptr(), 0, 1);
                    u.assume_init()
                };
                Ok(Self::M4(b))
            }
            IomfbAbi::V27_3M5 => {
                let mut u = KBox::<m5::wire::SwapSubmitReq>::new_uninit(GFP_KERNEL)?;
                // SAFETY: all fields in `m5::wire::SwapSubmitReq` are zero-safe wire primitives.
                let b = unsafe {
                    core::ptr::write_bytes(u.as_mut_ptr(), 0, 1);
                    u.assume_init()
                };
                Ok(Self::M5(b))
            }
        }
    }
}

/// Mutable view of the wire fields shared by M4 and M5 `SwapSubmitReq`.
struct SwapCommonFields<'a> {
    surf: &'a mut [SurfaceModern; SWAP_SURFACES],
    surf_iova: &'a mut [Le64; SWAP_SURFACES],
    surf_null: &'a mut [u8; SWAP_SURFACES],
    surf2_null: &'a mut [u8; 6],
    unk_u32_ptr_null: &'a mut u8,
    unk_u32_out_null: &'a mut u8,
    clear: &'a mut Le32,
    swap_id: &'a mut Le32,
    has_completion: &'a mut u8,
    bg_color: &'a mut Le32,
    surf_ids: &'a mut [Le32; SWAP_SURFACES],
    src_rect: &'a mut [RectWire; SWAP_SURFACES],
    dst_rect: &'a mut [RectWire; SWAP_SURFACES],
    ts1: &'a mut Le64,
    ts2: &'a mut Le64,
    ts3: &'a mut Le64,
    swap_enabled: &'a mut Le32,
    swap_completed: &'a mut Le32,
    presents_surface: &'a mut u8,
}

fn populate_swap_common(
    out: SwapCommonFields<'_>,
    sub: &SwapSubmission,
    swap_id: u32,
    disabled_mask: u32,
    first_swap: bool,
    use_timestamps: bool,
) {
    const IOMFB_SET_BACKGROUND: u32 = 1 << 31;

    *out.swap_id = Le32::new(swap_id);
    *out.has_completion = 1;
    *out.surf2_null = [1; 6];
    *out.unk_u32_ptr_null = 1;
    *out.unk_u32_out_null = 1;

    let mut swap_enabled = disabled_mask;
    if first_swap {
        *out.bg_color = Le32::new(0xFF00_0000);
        swap_enabled |= IOMFB_SET_BACKGROUND | 0x7;
    }
    let mut any_surface = false;
    for i in 0..SWAP_SURFACES {
        if !sub.clear {
            if let Some((surf, iova, src, dst)) = sub.surfaces[i] {
                any_surface = true;
                swap_enabled |= 1u32 << i;
                out.surf[i] = surf;
                out.surf_iova[i] = Le64::new(iova);
                out.surf_null[i] = 0;
                out.surf_ids[i] = Le32::new((i as u32) + 1);
                out.src_rect[i] = rect_to_wire(src);
                out.dst_rect[i] = rect_to_wire(dst);
                continue;
            }
        }
        out.surf_null[i] = 1;
    }
    if !any_surface || sub.clear {
        swap_enabled |= IOMFB_SET_BACKGROUND | 0x7;
        *out.bg_color = Le32::new(0xFF00_0000);
        *out.clear = Le32::new(1);
    } else if use_timestamps {
        *out.ts1 = Le64::new(120);
        *out.ts2 = Le64::new(120);
        *out.ts3 = Le64::new(120);
    }
    *out.swap_enabled = Le32::new(swap_enabled);
    *out.swap_completed = Le32::new(swap_enabled);
    *out.presents_surface = u8::from(any_surface);
}

/// Proof that the caller holds [`IomfbCore::txn`].
type TxnGuard<'a> = kernel::sync::MutexGuard<'a, SwapScratch>;

/// Thread-safe Rust IOMFB protocol core owned by one [`DcpEngine`].
#[pin_data(PinnedDrop)]
pub(crate) struct IomfbCore {
    cfg: &'static ChipConfig,
    ops: Arc<EngineTransportBridge>,
    crashed: AtomicBool,
    connected_flag: AtomicBool,
    /// Serializes whole outbound transactions (a modeset, a power change, a
    /// `swap_start` + `swap_submit` pair, the retirement notification) and
    /// owns the pre-allocated swap scratch buffer.
    /// Taken before `state`; never taken on the RTKit receive path.
    #[pin]
    txn: Mutex<SwapScratch>,
    #[pin]
    state: Mutex<KBox<IomfbState>>,
    #[pin]
    ack_wq: CondVar,
}

impl IomfbCore {
    /// Creates a new IOMFB core bound to `cfg` and host bridge `ops`.
    #[inline(never)]
    pub(crate) fn new(
        cfg: &'static ChipConfig,
        ops: Arc<EngineTransportBridge>,
        disp_regs: &[Option<PhysRange>],
    ) -> Result<Arc<Self>> {
        let st = IomfbState::new_boxed(disp_regs)?;
        let scratch = SwapScratch::new(cfg.iomfb_abi)?;

        Arc::pin_init(
            try_pin_init!(Self {
                cfg,
                ops,
                crashed: AtomicBool::new(false),
                connected_flag: AtomicBool::new(false),
                txn <- kernel::new_mutex!(scratch, "dcp_iomfb_txn"),
                state <- kernel::new_mutex!(st, "dcp_iomfb"),
                ack_wq <- kernel::new_condvar!("dcp_iomfb_wq"),
            }),
            GFP_KERNEL,
        )
    }

    /// Marks the IOMFB coprocessor crashed and wakes any blocked RPC waiters.
    pub(crate) fn mark_crashed(&self) {
        self.crashed.store(true, Ordering::Release);
        self.ack_wq.notify_all();
    }

    /// Resets IOMFB protocol state while the coprocessor is stopped so a fresh
    /// cold boot can re-establish `SET_SHMEM` and run startup from scratch.
    pub(crate) fn reset_for_cold_boot(&self) {
        let _txn = self.txn.lock();
        self.crashed.store(false, Ordering::Release);
        self.connected_flag.store(false, Ordering::Release);
        {
            let mut st = self.state.lock();
            st.offline = true;
            st.fw_initialized = false;
            st.boot_cb_ctx = None;
            st.ack_seq = 0;
            st.last_ack_len = 0;
            for ch in st.channels.iter_mut() {
                *ch = ChannelStack::new();
            }
            st.cb.boot_step = BootStep::Idle;
            st.cb.boot_1_seen = false;
            st.cb.connected = false;
            st.cb.timing_modes.clear();
            st.cb.color_modes.clear();
            st.cb.prop_buf.clear();
            st.surfaces_cleared = false;
            st.active_surface_mask = 0;
            st.power_state = 0;
            st.ever_powered_on = false;
            st.active_mode = None;
            if !st.shmem_cpu.is_null() {
                // SAFETY: coprocessor is stopped and we hold `txn` + `state`.
                unsafe {
                    core::ptr::write_bytes(st.shmem_cpu, 0, SHMEM_SIZE);
                }
            }
        }
        self.ack_wq.notify_all();
    }

    /// Stops accepting calls once the in-flight transaction has finished.
    /// Used before the coprocessor is parked: a call sent to a stopped
    /// coprocessor would never be answered.
    pub(crate) fn set_offline(&self) {
        let _txn = self.txn.lock();
        self.state.lock().offline = true;
        self.ack_wq.notify_all();
    }

    /// Accepts calls again after the coprocessor has (re)started.
    pub(crate) fn set_online(&self) {
        let _txn = self.txn.lock();
        self.state.lock().offline = false;
    }

    /// Allocates the 1 MiB IOMFB shmem window, sends `SET_SHMEM` on EP `0x37`,
    /// and waits for firmware's `Initialized` message.
    pub(crate) fn start_shmem(&self) -> Result<()> {
        let _txn = self.txn.lock();
        let dva = {
            let mut st = self.state.lock();
            if st.shmem_cpu.is_null() {
                let (cpu, dva) = self.ops.dma_alloc_dcp(SHMEM_SIZE)?;
                // SAFETY: newly allocated `SHMEM_SIZE`-byte coherent DMA buffer.
                unsafe {
                    core::ptr::write_bytes(cpu, 0, SHMEM_SIZE);
                }
                st.shmem_cpu = cpu;
                st.shmem_dva = dva;
            }
            st.fw_initialized = false;
            st.cb.boot_1_seen = false;
            st.shmem_dva
        };

        self.ops
            .rtkit_send(IOMFB_ENDPOINT, IomfbRtkitMsg::encode_set_shmem(dva))?;

        let mut remaining = msecs_to_jiffies(RPC_TIMEOUT_MS);
        let mut st = self.state.lock();
        while !st.fw_initialized {
            if self.crashed.load(Ordering::Acquire) || st.shmem_cpu.is_null() {
                return Err(ENODEV);
            }
            if remaining == 0 {
                pr_err!(
                    "appledrm: engine {} IOMFB firmware did not answer SET_SHMEM\n",
                    self.ops.engine_id().0
                );
                return Err(ETIMEDOUT);
            }
            remaining = self.ack_wq.wait_timeout(&mut st, remaining);
        }
        Ok(())
    }

    /// Returns whether firmware reports a connected display sink.
    #[inline]
    pub(crate) fn is_connected(&self) -> bool {
        self.connected_flag.load(Ordering::Acquire)
    }

    /// Waits until firmware reports a sink, for at most `timeout_ms`. Returns
    /// whether one is present.
    ///
    /// Firmware drops a built-in panel's sink when the output is powered off
    /// and announces it again (with its modes) some time after power-on.
    pub(crate) fn wait_sink(&self, timeout_ms: u32) -> bool {
        let mut st = self.state.lock();
        let mut remaining = msecs_to_jiffies(timeout_ms);
        while !st.cb.connected
            && !st.offline
            && !self.crashed.load(Ordering::Acquire)
            && remaining != 0
        {
            remaining = self.ack_wq.wait_timeout(&mut st, remaining);
        }
        st.cb.connected
    }

    /// Returns whether the display pipe is currently powered on (`power_state != 0`).
    pub(crate) fn is_powered_on(&self) -> bool {
        self.state.lock().power_state != 0
    }

    /// Marks the display sink disconnected and clears stale cached modes on
    /// hotplug removal so the next plug populates a fresh mode catalog.
    pub(crate) fn mark_disconnected(&self) {
        self.connected_flag.store(false, Ordering::Release);
        let mut st = self.state.lock();
        st.cb.connected = false;
        st.active_mode = None;
        st.active_surface_mask = 0;
        st.surfaces_cleared = false;
        st.cb.timing_modes.clear();
        st.cb.color_modes.clear();
    }

    /// Dispatches one incoming 64-bit RTKit message received on `IOMFB_ENDPOINT` (`0x37`).
    pub(crate) fn handle_rtkit_msg(&self, raw: u64) -> Result<()> {
        let msg = IomfbRtkitMsg::decode(raw)?;
        match msg {
            IomfbRtkitMsg::Initialized => {
                {
                    let mut st = self.state.lock();
                    st.fw_initialized = true;
                }
                self.ack_wq.notify_all();
                pr_info!(
                    "appledrm: engine {} IOMFB firmware Initialized (abi={:?})\n",
                    self.ops.engine_id().0,
                    self.cfg.iomfb_abi
                );
                Ok(())
            }
            IomfbRtkitMsg::Rpc {
                ctx,
                offset,
                length,
                ack,
            } => {
                if ack {
                    self.handle_ack(ctx, offset, length)
                } else {
                    self.handle_callback(ctx, offset, length)
                }
            }
        }
    }

    fn handle_ack(&self, ctx: ContextId, offset: u16, length: u32) -> Result<()> {
        let next_doorbell: Option<u64> = {
            let mut st = self.state.lock();
            if st.shmem_cpu.is_null() {
                return Err(ENODEV);
            }
            let shmem_ptr = st.shmem_cpu;
            // SAFETY: `shmem_ptr` is a valid `SHMEM_SIZE`-byte coherent buffer guarded by `self.state`.
            let shmem_ro = unsafe { shmem_as_slice(shmem_ptr) };
            let (_frame, out) = resolve_rx_ack(
                self.cfg.rpc_quirks,
                shmem_ro,
                &mut st.channels,
                ctx,
                offset,
                length,
            )?;
            let copy_len = out.len().min(st.last_ack_buf.len());
            st.last_ack_buf[..copy_len].copy_from_slice(&out[..copy_len]);
            st.last_ack_len = copy_len;

            if st.cb.boot_step != BootStep::Idle {
                match self.advance_boot_step(&mut st) {
                    Ok(next) => next,
                    Err(e) => {
                        pr_err!("IOMFB boot_1 continuation failed: {:?}\n", e);
                        Some(Self::abort_boot_chain(&mut st))
                    }
                }
            } else {
                st.ack_seq = st.ack_seq.wrapping_add(1);
                None
            }
        };

        if let Some(msg) = next_doorbell {
            self.ops.rtkit_send(IOMFB_ENDPOINT, msg)?;
        } else {
            self.ack_wq.notify_all();
        }
        Ok(())
    }

    /// Ends the nested `boot_1` chain early: the deferred callback is
    /// acknowledged with its zeroed (failure) reply so the outer
    /// `StartSignal` call still completes. Returns the ACK word to send.
    fn abort_boot_chain(st: &mut IomfbState) -> u64 {
        st.cb.boot_step = BootStep::Idle;
        let cb_ctx = st.boot_cb_ctx.take().unwrap_or(ContextId::Cb);
        let _ = st.channels[cb_ctx.idx()].pop();
        IomfbRtkitMsg::encode_ack(cb_ctx)
    }

    /// Advances the non-blocking nested `D121`/`D120` `boot_1` RPC chain on the
    /// RTKit thread and returns the next RTKit mailbox word to transmit.
    fn advance_boot_step(&self, st: &mut IomfbState) -> Result<Option<u64>> {
        let shmem_ptr = st.shmem_cpu;
        // SAFETY: `shmem_ptr` is exclusively accessed under `self.state`.
        let shmem = unsafe { shmem_as_mut_slice(shmem_ptr) };
        let abi = self.cfg.iomfb_abi;

        let next = match st.cb.boot_step {
            BootStep::Idle => return Ok(None),
            BootStep::AfterSetCreateDfb => {
                st.cb.boot_step = BootStep::AfterCreateDefaultFb;
                let (c, off, len, _) = match abi {
                    IomfbAbi::V26_6M4 => {
                        prepare_tx_packet::<m4::methods::CreateDefaultFb>(shmem, &mut st.channels, false, &())?
                    }
                    IomfbAbi::V27_3M5 => {
                        prepare_tx_packet::<m5::methods::CreateDefaultFb>(shmem, &mut st.channels, false, &())?
                    }
                };
                IomfbRtkitMsg::encode_msg(c, len, off)
            }
            BootStep::AfterCreateDefaultFb => {
                st.cb.boot_step = BootStep::AfterSetupVideoLimits;
                let (c, off, len, _) = match abi {
                    IomfbAbi::V26_6M4 => {
                        prepare_tx_packet::<m4::methods::SetupVideoLimits>(shmem, &mut st.channels, false, &())?
                    }
                    IomfbAbi::V27_3M5 => {
                        prepare_tx_packet::<m5::methods::SetupVideoLimits>(shmem, &mut st.channels, false, &())?
                    }
                };
                IomfbRtkitMsg::encode_msg(c, len, off)
            }
            BootStep::AfterSetupVideoLimits => {
                st.cb.boot_step = BootStep::AfterFlushSupportsPower;
                let (c, off, len, _) = match abi {
                    IomfbAbi::V26_6M4 => prepare_tx_packet::<m4::methods::FlushSupportsPower>(
                        shmem,
                        &mut st.channels,
                        false,
                        &BoolArgV26::new(true),
                    )?,
                    IomfbAbi::V27_3M5 => prepare_tx_packet::<m5::methods::FlushSupportsPower>(
                        shmem,
                        &mut st.channels,
                        false,
                        &m5::wire::BoolArgM5::new(true),
                    )?,
                };
                IomfbRtkitMsg::encode_msg(c, len, off)
            }
            BootStep::AfterFlushSupportsPower => {
                st.cb.boot_step = BootStep::AfterLateInitSignal;
                let (c, off, len, _) = match abi {
                    IomfbAbi::V26_6M4 => prepare_tx_packet::<m4::methods::LateInitSignal>(
                        shmem,
                        &mut st.channels,
                        false,
                        &BoolArgV26::new(true),
                    )?,
                    IomfbAbi::V27_3M5 => prepare_tx_packet::<m5::methods::LateInitSignal>(
                        shmem,
                        &mut st.channels,
                        false,
                        &m5::wire::BoolArgM5::new(true),
                    )?,
                };
                IomfbRtkitMsg::encode_msg(c, len, off)
            }
            BootStep::AfterLateInitSignal => {
                st.cb.boot_step = BootStep::AfterSetDisplayRefreshProps;
                let (c, off, len, _) = match abi {
                    IomfbAbi::V26_6M4 => {
                        prepare_tx_packet::<m4::methods::SetDisplayRefreshProperties>(
                            shmem,
                            &mut st.channels,
                            false,
                            &(),
                        )?
                    }
                    IomfbAbi::V27_3M5 => {
                        prepare_tx_packet::<m5::methods::SetDisplayRefreshProperties>(
                            shmem,
                            &mut st.channels,
                            false,
                            &(),
                        )?
                    }
                };
                IomfbRtkitMsg::encode_msg(c, len, off)
            }
            BootStep::AfterSetDisplayRefreshProps => {
                st.cb.boot_step = BootStep::AfterUpdateNotifyClients;
                let mut notifs = [0u8; 108];
                for idx in [6usize, 7, 8, 10, 11, 12, 25, 26] {
                    notifs[idx * 4] = 1;
                }
                let (c, off, len, _) = match abi {
                    IomfbAbi::V26_6M4 => prepare_tx_packet::<m4::methods::UpdateNotifyClients>(
                        shmem,
                        &mut st.channels,
                        false,
                        &notifs,
                    )?,
                    IomfbAbi::V27_3M5 => prepare_tx_packet::<m5::methods::UpdateNotifyClients>(
                        shmem,
                        &mut st.channels,
                        false,
                        &notifs,
                    )?,
                };
                IomfbRtkitMsg::encode_msg(c, len, off)
            }
            BootStep::AfterUpdateNotifyClients => {
                st.cb.boot_step = BootStep::Idle;
                let cb_ctx = st.boot_cb_ctx.take().unwrap_or(ContextId::Cb);
                // Pop the deferred `D121`/`D120` callback frame and write `1` to its output.
                if let Ok(frame) = st.channels[cb_ctx.idx()].pop() {
                    if frame.expected_out_len > 0 && frame.output_shmem_offset < shmem.len() {
                        shmem[frame.output_shmem_offset] = 1;
                    }
                }
                IomfbRtkitMsg::encode_ack(cb_ctx)
            }
        };
        Ok(Some(next))
    }

    fn handle_callback(&self, ctx: ContextId, offset: u16, length: u32) -> Result<()> {
        let (doorbell, hotplug, swap_done, timing_update) = {
            let mut guard = self.state.lock();
            let st: &mut IomfbState = &mut guard;
            if st.shmem_cpu.is_null() {
                return Err(ENODEV);
            }
            // SAFETY: the shmem buffer is exclusively accessed under `self.state`
            // and is not part of `IomfbState` itself.
            let shmem = unsafe { shmem_as_mut_slice(st.shmem_cpu) };

            let (res, hotplug, swap_done, timing_update) = {
                let mut host = CbHost {
                    cfg: self.cfg,
                    ops: &*self.ops,
                    st: &mut st.cb,
                    deferred_hotplug: None,
                    deferred_swap: None,
                    deferred_timing: None,
                };
                let table = match self.cfg.iomfb_abi {
                    IomfbAbi::V26_6M4 => CbHost::CB_M4_V26_6,
                    IomfbAbi::V27_3M5 => CbHost::CB_M5_V27_3,
                };
                let res = dispatch_rx_callback(
                    &mut host,
                    table,
                    self.cfg.rpc_quirks,
                    shmem,
                    &mut st.channels,
                    ctx,
                    offset,
                    length,
                );
                (res, host.deferred_hotplug, host.deferred_swap, host.deferred_timing)
            };

            let action = match res {
                Ok((_tag, _name, act)) => act,
                Err(e) => {
                    pr_warn!("IOMFB cb dispatch err {:?} (ctx={:?}, off={:#x}, len={:#x})\n", e, ctx, offset, length);
                    CallbackAction::AckNow
                }
            };

            let doorbell = match action {
                CallbackAction::AckNow => Some(IomfbRtkitMsg::encode_ack(ctx)),
                CallbackAction::DeferAck if st.cb.boot_step == BootStep::AfterSetCreateDfb => {
                    st.boot_cb_ctx = Some(ctx);
                    let tx = match self.cfg.iomfb_abi {
                        IomfbAbi::V26_6M4 => prepare_tx_packet::<m4::methods::SetCreateDfb>(
                            shmem,
                            &mut st.channels,
                            false,
                            &(),
                        ),
                        IomfbAbi::V27_3M5 => prepare_tx_packet::<m5::methods::SetCreateDfb>(
                            shmem,
                            &mut st.channels,
                            false,
                            &(),
                        ),
                    };
                    match tx {
                        Ok((c, off, len, _)) => Some(IomfbRtkitMsg::encode_msg(c, len, off)),
                        Err(e) => {
                            pr_err!("IOMFB boot_1 could not start its call chain: {:?}\n", e);
                            Some(Self::abort_boot_chain(st))
                        }
                    }
                }
                CallbackAction::DeferAck => None,
            };

            (doorbell, hotplug, swap_done, timing_update)
        };

        if let Some(msg) = doorbell {
            self.ops.rtkit_send(IOMFB_ENDPOINT, msg)?;
        }

        if let Some((lead_nclks, period_nclks)) = timing_update {
            self.ops.on_timing_params(lead_nclks, period_nclks);
        }
        if let Some((swap_id, clock0, clock2)) = swap_done {
            self.ops.on_swap_complete(swap_id, clock0, clock2);
        }
        if let Some(conn) = hotplug {
            self.connected_flag.store(conn, Ordering::Release);
            // Wake `wait_sink`.
            self.ack_wq.notify_all();
            self.ops.on_hotplug(conn);
        }
        Ok(())
    }

    /// Performs a synchronous outbound typed [`IomfbMethod`] call and waits
    /// for its ACK. The caller holds the transaction lock, so this is the only
    /// outstanding host call; firmware callbacks arriving meanwhile are
    /// serviced by the RTKit receive path.
    fn call<M: IomfbMethod>(
        &self,
        _txn: &TxnGuard<'_>,
        oob: bool,
        req: &M::Req,
    ) -> Result<M::Resp> {
        self.call_txn_held::<M>(oob, req)
    }

    /// Inner synchronous RPC helper; caller must hold `self.txn`.
    fn call_txn_held<M: IomfbMethod>(&self, oob: bool, req: &M::Req) -> Result<M::Resp> {
        let resp_len = core::mem::size_of::<M::Resp>();
        if resp_len > MAX_RESP_LEN {
            return Err(EMSGSIZE);
        }
        let mut st = self.state.lock();
        if st.shmem_cpu.is_null() || st.offline {
            return Err(ENODEV);
        }
        if self.crashed.load(Ordering::Acquire) {
            return Err(EIO);
        }
        let shmem_ptr = st.shmem_cpu;
        let expected_seq = st.ack_seq.wrapping_add(1);

        let (ctx, offset, len, _depth) = {
            // SAFETY: `shmem_ptr` is exclusively accessed under `self.state`.
            let shmem = unsafe { shmem_as_mut_slice(shmem_ptr) };
            prepare_tx_packet::<M>(shmem, &mut st.channels, oob, req)?
        };
        drop(st);

        if let Err(e) = self
            .ops
            .rtkit_send(IOMFB_ENDPOINT, IomfbRtkitMsg::encode_msg(ctx, len, offset))
        {
            // Nothing reached firmware: unwind the frame pushed above.
            let _ = self.state.lock().channels[ctx.idx()].pop();
            return Err(e);
        }

        let mut remaining = msecs_to_jiffies(RPC_TIMEOUT_MS);
        let mut st = self.state.lock();
        while st.ack_seq != expected_seq {
            if self.crashed.load(Ordering::Acquire) || st.shmem_cpu.is_null() {
                return Err(ENODEV);
            }
            if remaining == 0 {
                // The frame stays on the call stack and firmware may still
                // answer it later: mark offline + crashed and escalate to
                // engine Failed(RpcTimeout) recovery.
                st.offline = true;
                self.crashed.store(true, Ordering::Release);
                drop(st);
                pr_err!(
                    "appledrm: engine {} IOMFB call {} was not answered; escalating to engine failure\n",
                    self.ops.engine_id().0,
                    M::NAME
                );
                self.ops.on_rpc_timeout();
                return Err(ETIMEDOUT);
            }
            remaining = self.ack_wq.wait_timeout(&mut st, remaining);
        }
        if resp_len == 0 {
            M::Resp::read_from_slice(&[])
        } else if st.last_ack_len >= resp_len {
            M::Resp::read_from_slice(&st.last_ack_buf[..resp_len])
        } else {
            Err(EPROTO)
        }
    }

    /// Runs the standard IOMFB startup RPC sequence after `Initialized`.
    ///
    /// Inside `StartSignal`, firmware calls back `D121`/`D120` (`boot_1`), which
    /// non-blockingly executes `SetCreateDfb -> CreateDefaultFb -> SetupVideoLimits
    /// -> FlushSupportsPower -> LateInitSignal -> SetDisplayRefreshProperties` on
    /// the RTKit thread before `StartSignal` returns!
    pub(crate) fn run_startup(&self) -> Result<()> {
        let txn = self.txn.lock();
        match (self.cfg.iomfb_abi, self.cfg.first_client_before_start) {
            (IomfbAbi::V26_6M4, false) => {
                let _ = self.call::<m4::methods::StartSignal>(&txn, false, &())?;
                let _ = self.call::<m4::methods::FirstClientOpen>(&txn, false, &())?;
            }
            (IomfbAbi::V26_6M4, true) => {
                let _ = self.call::<m4::methods::FirstClientOpen>(&txn, false, &())?;
                let _ = self.call::<m4::methods::StartSignal>(&txn, false, &())?;
            }
            (IomfbAbi::V27_3M5, true) => {
                let _ = self.call::<m5::methods::FirstClientOpen>(&txn, false, &())?;
                let _ = self.call::<m5::methods::StartSignal>(&txn, false, &())?;
            }
            (IomfbAbi::V27_3M5, false) => {
                let _ = self.call::<m5::methods::StartSignal>(&txn, false, &())?;
                let _ = self.call::<m5::methods::FirstClientOpen>(&txn, false, &())?;
            }
        }
        pr_info!("IOMFB run_startup complete!\n");
        Ok(())
    }

    /// Applies a display power state (`0` = off, `1` = on).
    pub(crate) fn set_power_state(&self, power_on: bool, transition: PowerTransition) -> Result<()> {
        let txn = self.txn.lock();
        self.set_power_state_locked(&txn, power_on, transition)
    }

    fn set_power_state_locked(
        &self,
        txn: &TxnGuard<'_>,
        power_on: bool,
        transition: PowerTransition,
    ) -> Result<()> {
        if power_on && self.cfg.keep_link_on_blank && self.state.lock().power_state != 0 {
            return Ok(());
        }
        let state_val = if power_on { 1u64 } else { 0u64 };
        match self.cfg.iomfb_abi {
            IomfbAbi::V26_6M4 => {
                let req = m4::build_power_state_req(state_val, transition);
                let _ = self.call::<m4::methods::SetPowerState>(txn, false, &req)?;
            }
            IomfbAbi::V27_3M5 => {
                let req = m5::build_power_state_req(state_val, transition);
                let oob = power_on && self.cfg.power_on_oob;
                let _ = self.call::<m5::methods::SetPowerState>(txn, oob, &req)?;
            }
        }
        let mut st = self.state.lock();
        st.power_state = state_val;
        if power_on {
            st.ever_powered_on = true;
        } else {
            st.surfaces_cleared = false;
            st.active_surface_mask = 0;
            st.last_max_nits = 0;
        }
        Ok(())
    }

    /// Quiesces IOMFB prior to retained engine retirement (`A500` on M4 26.6)
    /// and stops accepting calls, all within one transaction.
    pub(crate) fn prepare_retained_sleep(&self) -> Result<()> {
        let txn = self.txn.lock();
        let res = self.prepare_retained_sleep_locked(&txn);
        self.state.lock().offline = true;
        res
    }

    fn prepare_retained_sleep_locked(&self, txn: &TxnGuard<'_>) -> Result<()> {
        let (ever_used, was_powered) = {
            let mut st = self.state.lock();
            let used = st.ever_powered_on;
            let pwr = st.power_state != 0;
            st.ever_powered_on = false;
            st.surfaces_cleared = false;
            st.active_surface_mask = 0;
            st.last_max_nits = 0;
            (used, pwr)
        };
        if ever_used {
            if self.cfg.iomfb_abi == IomfbAbi::V26_6M4 {
                let _ = self.call::<m4::methods::SetDisplayDevice>(txn, false, &Le32::new(1));
            }
            if was_powered {
                let _ = self.set_power_state_locked(txn, false, PowerTransition::DisplayOff);
            }
            // Brief settle between display-off and retained sleep RPC.
            fsleep(Delta::from_millis(50));
        }
        let req = [0u8, 0, 0xaa, 0xaa];
        match self.cfg.iomfb_abi {
            IomfbAbi::V26_6M4 => self.call::<m4::methods::RetainedDcpPower>(txn, false, &req),
            IomfbAbi::V27_3M5 => self.call::<m5::methods::RetainedDcpPower>(txn, false, &req),
        }
    }

    /// Programs a timing + color mode via `set_digital_out_mode`.
    pub(crate) fn set_mode(&self, sel: ModeSelection) -> Result<()> {
        let txn = self.txn.lock();
        if self.cfg.restore_mode_on_power_on && self.state.lock().active_mode == Some(sel) {
            return Ok(());
        }
        if let Some(boot_color) = sel.bootstrap_color_mode_id {
            let boot_req = SetDigitalOutModeReq {
                color_mode_id: Le32::new(boot_color),
                timing_mode_id: Le32::new(sel.timing_mode_id),
            };
            match self.cfg.iomfb_abi {
                IomfbAbi::V26_6M4 => {
                    let _ = self.call::<m4::methods::SetDigitalOutMode>(&txn, false, &boot_req)?;
                }
                IomfbAbi::V27_3M5 => {
                    let _ = self.call::<m5::methods::SetDigitalOutMode>(&txn, false, &boot_req)?;
                }
            }
        }

        let req = SetDigitalOutModeReq {
            color_mode_id: Le32::new(sel.color_mode_id),
            timing_mode_id: Le32::new(sel.timing_mode_id),
        };
        match self.cfg.iomfb_abi {
            IomfbAbi::V26_6M4 => {
                let _ = self.call::<m4::methods::SetDigitalOutMode>(&txn, false, &req)?;
            }
            IomfbAbi::V27_3M5 => {
                let _ = self.call::<m5::methods::SetDigitalOutMode>(&txn, false, &req)?;
            }
        }
        self.state.lock().active_mode = Some(sel);
        Ok(())
    }

    /// Uploads a 3x3 color transformation matrix (`IOMFB::set_matrix`).
    pub(crate) fn set_matrix(&self, req: &SetMatrixReq) -> Result<()> {
        let txn = self.txn.lock();
        match self.cfg.iomfb_abi {
            IomfbAbi::V26_6M4 => {
                let _ = self.call::<m4::methods::SetMatrix>(&txn, false, req)?;
            }
            IomfbAbi::V27_3M5 => {
                let _ = self.call::<m5::methods::SetMatrix>(&txn, false, req)?;
            }
        }
        Ok(())
    }

    /// Returns the latest firmware `M3TimingParameters` `(lead_nclks, frame_period_nclks)`
    /// in 24 MHz ticks (zeros when firmware has not published active timing yet).
    pub(crate) fn timing_params(&self) -> (u64, u64) {
        let st = self.state.lock();
        effective_timing_nclks(&st.cb)
    }

    /// Submits a multi-plane atomic swap (`swap_start` + `swap_submit`) as one
    /// transaction, returning its `swap_id`. Firmware reports completion of
    /// that `swap_id` through [`EngineTransportBridge::on_swap_complete`].
    pub(crate) fn submit_swap(&self, sub: &SwapSubmission) -> Result<u32> {
        let mut txn = self.txn.lock();
        self.submit_swap_locked(&mut txn, sub)
    }

    fn submit_swap_locked(&self, txn: &mut TxnGuard<'_>, sub: &SwapSubmission) -> Result<u32> {
        let start_ticks = self.ops.cntvct_ticks();
        let start_req = SwapStartReqV26::default();
        let (swap_id, start_ret) = match self.cfg.iomfb_abi {
            IomfbAbi::V26_6M4 => {
                let resp = self.call_txn_held::<m4::methods::SwapStart>(false, &start_req)?;
                (resp.swap_id.get(), resp.ret.get())
            }
            IomfbAbi::V27_3M5 => {
                let resp = self.call_txn_held::<m5::methods::SwapStart>(false, &start_req)?;
                (resp.swap_id.get(), resp.ret.get())
            }
        };
        if start_ret != 0 {
            pr_warn!("IOMFB swap_start returned {:#x}\n", start_ret);
            return Err(EIO);
        }

        let mut new_surface_mask = 0u32;
        if !sub.clear {
            for i in 0..SWAP_SURFACES {
                if sub.surfaces[i].is_some() {
                    new_surface_mask |= 1u32 << i;
                }
            }
        }
        let (first_swap, prev_surface_mask, use_timestamps, limit_changed) = {
            let st = self.state.lock();
            let lim_chg = sub.brightness_nits.is_some()
                && sub.max_nits != 0
                && st.last_max_nits != 0
                && st.last_max_nits != sub.max_nits;
            let vrr = st.active_mode.map_or(false, |m| m.mode_vrr);
            (!st.surfaces_cleared, st.active_surface_mask, vrr, lim_chg)
        };
        let disabled_mask = prev_surface_mask & !new_surface_mask;

        let submit_ret = match &mut **txn {
            SwapScratch::M4(req_box) => {
                let req = &mut **req_box;
                // SAFETY: all fields in `m4::wire::SwapSubmitReq` are zero-safe wire primitives.
                unsafe { core::ptr::write_bytes(req as *mut m4::wire::SwapSubmitReq, 0, 1) };
                populate_swap_common(
                    SwapCommonFields {
                        surf: &mut req.surf,
                        surf_iova: &mut req.surf_iova,
                        surf_null: &mut req.surf_null,
                        surf2_null: &mut req.surf2_null,
                        unk_u32_ptr_null: &mut req.unk_u32_ptr_null,
                        unk_u32_out_null: &mut req.unk_u32_out_null,
                        clear: &mut req.clear,
                        swap_id: &mut req.swap.swap_id,
                        has_completion: &mut req.swap.has_completion,
                        bg_color: &mut req.swap.bg_color,
                        surf_ids: &mut req.swap.surf_ids,
                        src_rect: &mut req.swap.src_rect,
                        dst_rect: &mut req.swap.dst_rect,
                        ts1: &mut req.swap.ts1,
                        ts2: &mut req.swap.ts2,
                        ts3: &mut req.swap.ts3,
                        swap_enabled: &mut req.swap.swap_enabled,
                        swap_completed: &mut req.swap.swap_completed,
                        presents_surface: &mut req.swap.presents_surface,
                    },
                    sub,
                    swap_id,
                    disabled_mask,
                    first_swap,
                    use_timestamps,
                );
                if let Some(nits) = sub.brightness_nits {
                    if self.cfg.backlight_model == BacklightModel::Binary64Nits {
                        req.swap.set_brightness(nits);
                    }
                }
                let submit_ticks = self.ops.cntvct_ticks();
                let ret = self.call_txn_held::<m4::methods::SwapSubmit>(false, req)?
                    .ret
                    .get();
                let ack_ticks = self.ops.cntvct_ticks();
                (ret, submit_ticks, ack_ticks)
            }
            SwapScratch::M5(req_box) => {
                let req = &mut **req_box;
                // SAFETY: all fields in `m5::wire::SwapSubmitReq` are zero-safe wire primitives.
                unsafe { core::ptr::write_bytes(req as *mut m5::wire::SwapSubmitReq, 0, 1) };
                populate_swap_common(
                    SwapCommonFields {
                        surf: &mut req.surf,
                        surf_iova: &mut req.surf_iova,
                        surf_null: &mut req.surf_null,
                        surf2_null: &mut req.surf2_null,
                        unk_u32_ptr_null: &mut req.unk_u32_ptr_null,
                        unk_u32_out_null: &mut req.unk_u32_out_null,
                        clear: &mut req.clear,
                        swap_id: &mut req.swap.swap_id,
                        has_completion: &mut req.swap.has_completion,
                        bg_color: &mut req.swap.bg_color,
                        surf_ids: &mut req.swap.surf_ids,
                        src_rect: &mut req.swap.src_rect,
                        dst_rect: &mut req.swap.dst_rect,
                        ts1: &mut req.swap.ts1,
                        ts2: &mut req.swap.ts2,
                        ts3: &mut req.swap.ts3,
                        swap_enabled: &mut req.swap.swap_enabled,
                        swap_completed: &mut req.swap.swap_completed,
                        presents_surface: &mut req.swap.presents_surface,
                    },
                    sub,
                    swap_id,
                    disabled_mask,
                    first_swap,
                    use_timestamps,
                );
                if let Some(nits) = sub.brightness_nits {
                    match self.cfg.backlight_model {
                        BacklightModel::LinearNitsWithPlanes | BacklightModel::OledPanel => {
                            req.swap
                                .set_brightness(nits, sub.max_nits, first_swap, limit_changed);
                        }
                        _ => {}
                    }
                }
                let submit_ticks = self.ops.cntvct_ticks();
                let ret = self.call_txn_held::<m5::methods::SwapSubmit>(false, req)?
                    .ret
                    .get();
                let ack_ticks = self.ops.cntvct_ticks();
                (ret, submit_ticks, ack_ticks)
            }
        };
        let (submit_ret, submit_ticks, ack_ticks) = submit_ret;
        if submit_ret != 0 {
            pr_warn!("IOMFB swap_submit id={} returned {:#x}\n", swap_id, submit_ret);
            return Err(EIO);
        }
        self.ops
            .on_swap_submitted(swap_id, start_ticks, submit_ticks, ack_ticks);

        // Firmware accepted the frame: only now does it become the scanout state.
        let mut st = self.state.lock();
        st.surfaces_cleared = true;
        st.active_surface_mask = new_surface_mask;
        if sub.brightness_nits.is_some() && sub.max_nits != 0 {
            st.last_max_nits = sub.max_nits;
        }
        Ok(swap_id)
    }

    /// Clears the scanout surfaces, aborts queued swaps and powers the display
    /// pipe off, as one transaction.
    pub(crate) fn blank(&self) {
        let mut txn = self.txn.lock();
        if self.state.lock().power_state == 0 {
            return;
        }
        let _ = self.submit_swap_locked(
            &mut txn,
            &SwapSubmission {
                clear: true,
                brightness_nits: if self.cfg.keep_link_on_blank {
                    Some(0)
                } else {
                    None
                },
                ..Default::default()
            },
        );
        if self.cfg.keep_link_on_blank {
            return;
        }
        if self.cfg.iomfb_abi == IomfbAbi::V26_6M4 {
            let req = AbortSwapsReqV26::default();
            let _ = self.call::<m4::methods::AbortSwaps>(&txn, false, &req);
        }
        let _ = self.set_power_state_locked(&txn, false, PowerTransition::DisplayOff);
    }

    /// Returns a cloned snapshot of firmware-advertised timing modes.
    pub(crate) fn timing_modes(&self) -> Result<KVec<ParsedTimingMode>> {
        let st = self.state.lock();
        let mut out = KVec::with_capacity(st.cb.timing_modes.len(), GFP_KERNEL)?;
        for m in st.cb.timing_modes.iter() {
            out.push(m.try_clone()?, GFP_KERNEL)?;
        }
        Ok(out)
    }

    /// Returns a cloned snapshot of firmware-advertised color modes.
    pub(crate) fn color_modes(&self) -> Result<KVec<ParsedColorMode>> {
        let st = self.state.lock();
        let mut out = KVec::with_capacity(st.cb.color_modes.len(), GFP_KERNEL)?;
        for c in st.cb.color_modes.iter() {
            out.push(*c, GFP_KERNEL)?;
        }
        Ok(out)
    }
}

#[pinned_drop]
impl PinnedDrop for IomfbCore {
    fn drop(self: Pin<&mut Self>) {
        let mut st = self.state.lock();
        for i in 0..crate::common::mem::MAX_MAPPINGS {
            if let Some(rec) = st.cb.dma_ptrs[i].take() {
                self.ops.dma_free_dcp(rec.cpu_ptr, rec.dva, rec.size);
            }
        }
        if !st.shmem_cpu.is_null() {
            self.ops
                .dma_free_dcp(st.shmem_cpu, st.shmem_dva, SHMEM_SIZE);
            st.shmem_cpu = core::ptr::null_mut();
            st.shmem_dva = 0;
        }
    }
}

#[inline]
fn rect_to_wire(r: Rect) -> RectWire {
    RectWire {
        x: Le32::new(r.x),
        y: Le32::new(r.y),
        w: Le32::new(r.w),
        h: Le32::new(r.h),
    }
}

// =========================================================================
// Inbound firmware Dxxx callback handlers (shared across M4 & M5 via ABI)
// =========================================================================

fn cb_rt_bandwidth_m4(
    host: &mut CbHost<'_>,
    _tag: u16,
    _raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    let mut resp = RtBandwidthLegacy::default();
    if let Some((paddr, db_bit)) = host.ops.bw_scratch_paddr() {
        resp.reg_scratch = Le64::new(paddr);
        resp.doorbell_bit = Le32::new(db_bit);
    }
    if raw_out.len() >= core::mem::size_of::<RtBandwidthLegacy>() {
        resp.write_to_slice(&mut raw_out[..core::mem::size_of::<RtBandwidthLegacy>()])?;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_rt_bandwidth_m5(
    host: &mut CbHost<'_>,
    _tag: u16,
    _raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    let mut resp = RtBandwidthCompact::default();
    if let Some((paddr, db_bit)) = host.ops.bw_scratch_paddr() {
        resp.scratch = Le64::new(paddr);
        resp.bit = Le32::new(db_bit);
    }
    if raw_out.len() >= core::mem::size_of::<RtBandwidthCompact>() {
        resp.write_to_slice(&mut raw_out[..core::mem::size_of::<RtBandwidthCompact>()])?;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_set_frame_sync_v26(
    _host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    if raw_in.len() >= core::mem::size_of::<SetFrameSyncPropsReqV26>() {
        let req = SetFrameSyncPropsReqV26::read_from_slice(
            &raw_in[..core::mem::size_of::<SetFrameSyncPropsReqV26>()],
        )?;
        let resp = m4::handle_set_frame_sync_props(req);
        if raw_out.len() >= core::mem::size_of_val(&resp) {
            resp.write_to_slice(&mut raw_out[..core::mem::size_of_val(&resp)])?;
        }
    }
    Ok(CallbackAction::AckNow)
}

fn cb_passthrough_dict_v26(
    _host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    // Wire layout: DictPassthroughReqV26 (0x1044: key[0x40], value[0x1000], value_null, pad[3])
    //           -> DictPassthroughRespV26 (0x1004: value[0x1000], ret, pad[3]).
    // Operate directly on the slices to avoid placing two 4 KiB structs on the kernel stack.
    if raw_in.len() >= 0x1044 && raw_out.len() >= 0x1004 {
        raw_out[..0x1004].fill(0);
        if raw_in[0x1040] == 0 {
            raw_out[..0x1000].copy_from_slice(&raw_in[0x40..0x1040]);
        }
    }
    Ok(CallbackAction::AckNow)
}

fn cb_boot_1(
    host: &mut CbHost<'_>,
    _tag: u16,
    _raw_in: &[u8],
    _raw_out: &mut [u8],
) -> Result<CallbackAction> {
    host.st.boot_1_seen = true;
    host.st.boot_step = BootStep::AfterSetCreateDfb;
    Ok(CallbackAction::DeferAck)
}

fn cb_read_edt_data_v26(
    host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    let mut resp = ReadEdtDataRespV26::default();
    if raw_in.len() >= core::mem::size_of::<ReadEdtDataReq>() {
        let req = ReadEdtDataReq::read_from_slice(
            &raw_in[..core::mem::size_of::<ReadEdtDataReq>()],
        )?;
        let name_end = req.key.iter().position(|&b| b == 0).unwrap_or(req.key.len());
        let name = core::str::from_utf8(&req.key[..name_end]).unwrap_or("");
        let mut buf = [0u8; 32];
        if !name.is_empty() {
            if let Ok(len) = host.ops.read_dt_prop(name, &mut buf) {
                for i in 0..8 {
                    let off = i * 4;
                    if off + 4 <= len {
                        resp.value[i] = Le32::new(u32::from_le_bytes([
                            buf[off],
                            buf[off + 1],
                            buf[off + 2],
                            buf[off + 3],
                        ]));
                    }
                }
                resp.ret = 1;
            }
        }
    }
    if raw_out.len() >= core::mem::size_of::<ReadEdtDataRespV26>() {
        resp.write_to_slice(&mut raw_out[..core::mem::size_of::<ReadEdtDataRespV26>()])?;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_prop_start(
    host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    let mut ok = 0u8;
    host.st.prop_buf.clear();
        if raw_in.len() >= 4 {
        let total_len = u32::from_le_bytes([raw_in[0], raw_in[1], raw_in[2], raw_in[3]]) as usize;
        // Cap untrusted firmware property blobs at 4 MiB.
        if total_len > 0 && total_len <= 4 * 1024 * 1024 {
            if host.st.prop_buf.resize(total_len, 0, GFP_KERNEL).is_ok() {
                ok = 1;
            }
        }
    }
    if let Some(b) = raw_out.first_mut() {
        *b = ok;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_prop_chunk(
    host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    // `PropChunkReq`: data[0x1000], offset: Le32 @ 0x1000, length: Le32 @ 0x1004.
    let mut ok = 0u8;
    if raw_in.len() >= 0x1008 {
        let offset = u32::from_le_bytes([
            raw_in[0x1000],
            raw_in[0x1001],
            raw_in[0x1002],
            raw_in[0x1003],
        ]) as usize;
        let raw_len = u32::from_le_bytes([
            raw_in[0x1004],
            raw_in[0x1005],
            raw_in[0x1006],
            raw_in[0x1007],
        ]) as usize;
        if raw_len <= 0x1000 {
            let st = &mut *host.st;
            if let Some(end) = offset.checked_add(raw_len) {
                if end <= st.prop_buf.len() {
                    st.prop_buf[offset..end].copy_from_slice(&raw_in[..raw_len]);
                    ok = 1;
                }
            }
        }
    }
    if let Some(b) = raw_out.first_mut() {
        *b = ok;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_prop_end(
    host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    let mut name_buf = [0u8; 64];
    let mut name_len = 0usize;
    if raw_in.len() >= core::mem::size_of::<PropEndReq>() {
        let req = PropEndReq::read_from_slice(&raw_in[..core::mem::size_of::<PropEndReq>()])?;
        name_len = req.key.iter().position(|&b| b == 0).unwrap_or(req.key.len());
        name_buf[..name_len].copy_from_slice(&req.key[..name_len]);
    }
    let name = core::str::from_utf8(&name_buf[..name_len]).unwrap_or("");
    let blob_len = host.st.prop_buf.len();
    match name {
        "TimingElements" => match parse_timing_elements(&host.st.prop_buf) {
            Ok(modes) => {
                pr_info!(
                    "IOMFB parsed {} timing modes from TimingElements ({} B)\n",
                    modes.len(),
                    blob_len
                );
                host.st.timing_modes = modes;
            }
            Err(_) => {
                pr_warn!("IOMFB failed to parse TimingElements ({} B)\n", blob_len);
            }
        },
        "ColorElements" => match parse_color_elements(&host.st.prop_buf) {
            Ok(colors) => {
                pr_info!(
                    "IOMFB parsed {} color modes from ColorElements ({} B)\n",
                    colors.len(),
                    blob_len
                );
                host.st.color_modes = colors;
            }
            Err(_) => {
                pr_warn!("IOMFB failed to parse ColorElements ({} B)\n", blob_len);
            }
        },
        "DisplayAttributes" => match parse_display_attributes(&host.st.prop_buf) {
            Ok(attrs) => {
                pr_info!(
                    "IOMFB parsed DisplayAttributes ({} B): {}x{}mm\n",
                    blob_len,
                    attrs.width_mm,
                    attrs.height_mm
                );
                host.st.attrs = attrs;
            }
            Err(_) => {
                pr_warn!("IOMFB failed to parse DisplayAttributes ({} B)\n", blob_len);
            }
        },
        _ => {
            pr_info!("IOMFB prop_end '{}' ({} B)\n", name, blob_len);
        }
    }
    host.st.prop_buf.clear();
        if let Some(b) = raw_out.first_mut() {
        *b = 1;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_allocate_buffer(
    host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    let req = AllocateBufferReq::read_from_slice(
        &raw_in[..core::mem::size_of::<AllocateBufferReq>().min(raw_in.len())],
    )?;
    let raw_size = req.size.get();
    if raw_size == 0 || raw_size > 64 * 1024 * 1024 {
        return Err(EINVAL);
    }
    let logical_size = raw_size.checked_next_multiple_of(4096).ok_or(EINVAL)?;
    let mapped_size = raw_size
        .checked_next_multiple_of(IOMMU_PAGE_SIZE)
        .ok_or(EINVAL)?;

    let (cpu_ptr, dva) = host.ops.dma_alloc_dcp(mapped_size as usize)?;
    let id = match host.st.mem.insert(MemEntryKind::DmaBuffer {
        dva,
        logical_size,
        mapped_size,
        piodma_mapped: false,
    }) {
        Ok(id) => id,
        Err(e) => {
            host.ops.dma_free_dcp(cpu_ptr, dva, mapped_size as usize);
            return Err(e);
        }
    };
    host.st.dma_ptrs[id.0 as usize] = Some(DmaAllocRecord {
        cpu_ptr,
        dva,
        size: mapped_size as usize,
    });

    match host.cfg.iomfb_abi {
        IomfbAbi::V27_3M5 => {
            let resp = m5::wire::AllocateBufferResp {
                dva: Le64::new(dva),
                dva_size: Le64::new(logical_size),
                mem_desc_id: Le32::new(id.0),
            };
            if raw_out.len() >= core::mem::size_of_val(&resp) {
                resp.write_to_slice(&mut raw_out[..core::mem::size_of_val(&resp)])?;
            }
        }
        IomfbAbi::V26_6M4 => {
            let resp = AllocateBufferResp {
                dva: Le64::new(dva),
                paddr: Le64::new(0),
                dva_size: Le64::new(logical_size),
                mem_desc_id: Le32::new(id.0),
            };
            if raw_out.len() >= core::mem::size_of_val(&resp) {
                resp.write_to_slice(&mut raw_out[..core::mem::size_of_val(&resp)])?;
            }
        }
    }
    Ok(CallbackAction::AckNow)
}

fn cb_map_reg(
    host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    let req = MapRegReqModern::read_from_slice(
        &raw_in[..core::mem::size_of::<MapRegReqModern>().min(raw_in.len())],
    )?;
    let resp = match host.st.mem.get_disp_reg(req.index.get()) {
        Ok(range) => MapRegRespModern {
            dva: Le64::new(range.start),
            addr: Le64::new(range.start),
            length: Le64::new(range.len()),
            ret: Le32::new(0),
        },
        Err(_) => {
            pr_warn!("IOMFB D411 map_reg: invalid reg index {}\n", req.index.get());
            MapRegRespModern {
                dva: Le64::new(0),
                addr: Le64::new(0),
                length: Le64::new(0),
                ret: Le32::new(1),
            }
        }
    };
    if raw_out.len() >= core::mem::size_of_val(&resp) {
        resp.write_to_slice(&mut raw_out[..core::mem::size_of_val(&resp)])?;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_release_mem_desc(
    host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    let mut ok = 0u8;
    if raw_in.len() >= 4 {
        let id = u32::from_le_bytes([raw_in[0], raw_in[1], raw_in[2], raw_in[3]]);
        if let Ok(entry) = host.st.mem.release(id) {
            let MemEntryKind::DmaBuffer {
                dva,
                mapped_size,
                piodma_mapped,
                ..
            } = entry;
            if piodma_mapped {
                host.ops.piodma_unmap(dva, mapped_size as usize);
            }
            if let Some(rec) = host.st.dma_ptrs[id as usize].take() {
                host.ops.dma_free_dcp(rec.cpu_ptr, rec.dva, rec.size);
            }
            ok = 1;
        }
    }
    if let Some(b) = raw_out.first_mut() {
        *b = ok;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_map_piodma(
    host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    let req = MapBufReq::read_from_slice(
        &raw_in[..core::mem::size_of::<MapBufReq>().min(raw_in.len())],
    )?;
    let (id, dva, mapped_size) = host.st.mem.validate_piodma_map(req.buffer.get())?;
    let cpu_ptr = host.st.dma_ptrs[id.0 as usize]
        .as_ref()
        .map(|r| r.cpu_ptr)
        .ok_or(EINVAL)?;
    let (iova, mapped) = host.ops.piodma_map(cpu_ptr, dva, mapped_size as usize)?;
    host.st.mem.set_piodma_mapped(id, mapped);
    let resp = MapBufRespV26 {
        buffer: Le32::new(id.0),
        dva: Le64::new(iova),
        ret: Le32::new(0),
    };
    if raw_out.len() >= core::mem::size_of_val(&resp) {
        resp.write_to_slice(&mut raw_out[..core::mem::size_of_val(&resp)])?;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_unmap_piodma_v26(
    host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    _raw_out: &mut [u8],
) -> Result<CallbackAction> {
    if raw_in.len() >= core::mem::size_of::<UnmapPiodmaReqV26>() {
        let req = UnmapPiodmaReqV26::read_from_slice(
            &raw_in[..core::mem::size_of::<UnmapPiodmaReqV26>()],
        )?;
        if let Ok((id, mapped_size)) = host
            .st
            .mem
            .validate_piodma_unmap(req.buffer.get(), req.dva.get())
        {
            host.ops.piodma_unmap(req.dva.get(), mapped_size as usize);
            host.st.mem.set_piodma_mapped(id, false);
        }
    }
    Ok(CallbackAction::AckNow)
}

fn cb_get_time(
    host: &mut CbHost<'_>,
    _tag: u16,
    _raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    let ticks = host.ops.cntvct_ticks();
    if raw_out.len() >= 8 {
        raw_out[0..8].copy_from_slice(&ticks.to_le_bytes());
    }
    Ok(CallbackAction::AckNow)
}

fn cb_get_frequency(
    host: &mut CbHost<'_>,
    _tag: u16,
    _raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    let freq = host.ops.display_clock_hz();
    if raw_out.len() >= 8 {
        raw_out[0..8].copy_from_slice(&freq.to_le_bytes());
    }
    Ok(CallbackAction::AckNow)
}

fn cb_get_uint_prop(
    host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    let mut resp = GetUintPropResp::default();
    if raw_in.len() >= core::mem::size_of::<ObjPropIntReq>() {
        let req = ObjPropIntReq::read_from_slice(
            &raw_in[..core::mem::size_of::<ObjPropIntReq>()],
        )?;
        let name_end = req.key.iter().position(|&b| b == 0).unwrap_or(req.key.len());
        let name = core::str::from_utf8(&req.key[..name_end]).unwrap_or("");
        let mut tmp = [0u8; 8];
        if !name.is_empty() {
            if let Ok(len) = host.ops.read_dt_prop(name, &mut tmp) {
                let val = if len >= 8 {
                    u64::from_le_bytes(tmp)
                } else if len >= 4 {
                    u32::from_le_bytes([tmp[0], tmp[1], tmp[2], tmp[3]]) as u64
                } else {
                    0
                };
                resp.value = Le64::new(val);
                resp.ret = 1;
            }
        }
    }
    if raw_out.len() >= core::mem::size_of_val(&resp) {
        resp.write_to_slice(&mut raw_out[..core::mem::size_of_val(&resp)])?;
    }
    Ok(CallbackAction::AckNow)
}

/// Computes `(lead_time_nclks, frame_period_nclks)` from firmware's latest
/// `M3TimingParameters` and `IOMFBDisplayRefresh` dictionaries. On VRR panels
/// where `subframe-duration-nclks` is a finer subframe quantum (e.g. 240 Hz on
/// a 120 Hz max panel), clamp the default frame period up to `minimum`.
fn effective_timing_nclks(st: &CbState) -> (u64, u64) {
    let lead = st.m3_timing.lead_time_nclks;
    let mut period = st.m3_timing.subframe_duration_nclks;
    if period != 0 && st.refresh_intervals.is_valid_vrr() {
        period = period.max(st.refresh_intervals.minimum);
    }
    (lead, period)
}

fn apply_property_dict(host: &mut CbHost<'_>, key_field: &[u8], dict_bytes: &[u8]) {
    let key_nul = key_field.iter().position(|&b| b == 0).unwrap_or(key_field.len());
    let key = &key_field[..key_nul];
    if key == b"IOMFBDisplayRefresh" {
        if let Some(intervals) = parse_refresh_intervals(dict_bytes) {
            host.st.refresh_intervals = intervals;
            let timing = effective_timing_nclks(host.st);
            if timing.0 != 0 || timing.1 != 0 {
                host.deferred_timing = Some(timing);
            }
        }
    } else if key == b"M3TimingParameters" {
        if let Some(m3) = parse_m3_timing_params(dict_bytes) {
            host.st.m3_timing = m3;
            host.deferred_timing = Some(effective_timing_nclks(host.st));
        }
    }
}

fn cb_set_property_dict(
    host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    if raw_in.len() >= 0x1044 && raw_in[0x1040] == 0 {
        apply_property_dict(host, &raw_in[..0x40], &raw_in[0x40..0x1040]);
    }
    if let Some(first) = raw_out.first_mut() {
        *first = 1;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_sr_set_property_dict(
    host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    // `D413`: `u32 obj` (`'IOMF'` LE = `b"FMOI"`), `char key[0x40]`,
    // `u8 dict[0x1000]`, `u8 is_null` (+ 3B pad) = `0x1048` bytes.
    if raw_in.len() >= 0x1048 && &raw_in[..4] == b"FMOI" && raw_in[0x1044] == 0 {
        apply_property_dict(host, &raw_in[0x04..0x44], &raw_in[0x44..0x1044]);
    }
    if let Some(first) = raw_out.first_mut() {
        *first = 1;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_hotplug_v26(
    host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    _raw_out: &mut [u8],
) -> Result<CallbackAction> {
    let connected = raw_in.first().copied().unwrap_or(0) != 0;
    pr_info!("IOMFB D575 hotplug: connected={}\n", connected);
    host.st.connected = connected;
    host.deferred_hotplug = Some(connected);
    Ok(CallbackAction::AckNow)
}

fn cb_swap_complete(
    host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    _raw_out: &mut [u8],
) -> Result<CallbackAction> {
    // `SwapCompleteV26` (0x730 bytes on both M4 `D590` and M5 `D594`):
    // `swap_id` @ 0x0, `timestamps[0]` (DCP receipt) @ 0x27,
    // `timestamps[2]` (hardware VBI) @ 0x37.
    const TS0_OFF: usize = SWAP_COMPLETE_V26_TS0_OFFSET;
    const TS2_OFF: usize = SWAP_COMPLETE_V26_TS2_OFFSET;
    const TS2_END: usize = TS2_OFF + core::mem::size_of::<u64>();
    if raw_in.len() >= TS2_END {
        let swap_id = u32::from_le_bytes([raw_in[0], raw_in[1], raw_in[2], raw_in[3]]);
        let clock0 = u64::from_le_bytes([
            raw_in[TS0_OFF],
            raw_in[TS0_OFF + 1],
            raw_in[TS0_OFF + 2],
            raw_in[TS0_OFF + 3],
            raw_in[TS0_OFF + 4],
            raw_in[TS0_OFF + 5],
            raw_in[TS0_OFF + 6],
            raw_in[TS0_OFF + 7],
        ]);
        let clock2 = u64::from_le_bytes([
            raw_in[TS2_OFF],
            raw_in[TS2_OFF + 1],
            raw_in[TS2_OFF + 2],
            raw_in[TS2_OFF + 3],
            raw_in[TS2_OFF + 4],
            raw_in[TS2_OFF + 5],
            raw_in[TS2_OFF + 6],
            raw_in[TS2_OFF + 7],
        ]);
        host.st.swaps.record_complete(swap_id, Some(clock2));
        host.deferred_swap = Some((swap_id, clock0, clock2));
    }
    Ok(CallbackAction::AckNow)
}

fn cb_swap_complete_intent(
    _host: &mut CbHost<'_>,
    _tag: u16,
    _raw_in: &[u8],
    _raw_out: &mut [u8],
) -> Result<CallbackAction> {
    // Advisory intent callback only; actual hardware presentation completion
    // arrives via `D590`/`D594` (`cb_swap_complete`) with the 24 MHz timestamp.
    Ok(CallbackAction::AckNow)
}

fn cb_power_up_dart_u64(
    _host: &mut CbHost<'_>,
    _tag: u16,
    _raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    let n = raw_out.len().min(8);
    raw_out[..n].fill(0);
    Ok(CallbackAction::AckNow)
}

// =========================================================================
// Static per-ABI Dxxx callback dispatch tables (M4 26.6.2 & M5 27.3.0)
// =========================================================================

impl<'a> CbHost<'a> {
    /// `Dxxx` callback table of the M4 26.6 firmware interface.
    const CB_M4_V26_6: &'a [CallbackEntry<CbHost<'a>>] = &[
        const_cb_true(0, "IOMFB_AP::did_boot_signal"),
        const_cb_true(1, "IOMFB_AP::did_power_on_signal"),
        const_cb_nop(2, "IOMFB_AP::will_power_off_signal"),
        raw_cb(3, "IOMFB_AP::rt_bandwidth", cb_rt_bandwidth_m4),
        raw_cb(6, "IOMFB_AP::set_frame_sync_props", cb_set_frame_sync_v26),
        const_cb_true(100, "IOMFB_AP::match_pmu_service"),
        const_cb_zero(101, "IOMFB_AP::get_display_default_stride"),
        const_cb_nop(102, "IOMFB_AP::set_number_property"),
        const_cb_nop(104, "IOMFB_AP::set_boolean_property"),
        const_cb_nop(107, "IOMFB_AP::remove_property"),
        const_cb_true(108, "IOMFB_AP::create_provider_service"),
        const_cb_true(109, "IOMFB_AP::create_product_service"),
        const_cb_true(110, "IOMFB_AP::create_pmu_service"),
        const_cb_true(111, "IOMFB_AP::create_iomfb_service"),
        const_cb_true(112, "IOMFB_AP::create_backlight_service"),
        const_cb_true(113, "IOMFB_AP::create_nvram_service"),
        raw_cb(114, "IOMFB_AP::passthrough_stats_dict", cb_passthrough_dict_v26),
        const_cb_zero(115, "IOMFB_AP::get_tiling_state"),
        raw_cb(121, "IOMFB_AP::boot_1", cb_boot_1),
        const_cb_false(122, "IOMFB_AP::is_dark_boot"),
        const_cb_false(123, "IOMFB_AP::is_waking_from_hibernate"),
        raw_cb(125, "IOMFB_AP::read_edt_data", cb_read_edt_data_v26),
        raw_cb(127, "IOMFB_AP::prop_start", cb_prop_start),
        raw_cb(128, "IOMFB_AP::prop_chunk", cb_prop_chunk),
        raw_cb(129, "IOMFB_AP::prop_end", cb_prop_end),
        const_cb_zero(134, "IOMFB_AP::unk_134"),
        raw_cb(201, "IOMFB_AP::map_piodma", cb_map_piodma),
        raw_cb(202, "IOMFB_AP::unmap_piodma", cb_unmap_piodma_v26),
        const_cb_true(206, "IOMFB_AP::match_pmu_service_2"),
        const_cb_true(207, "IOMFB_AP::match_backlight_service"),
        const_cb_nop(208, "IOMFB_AP::update_backlight_factor_prop"),
        raw_cb(209, "IOMFB_AP::get_time", cb_get_time),
        const_cb_nop(300, "IOMFB_AP::pr_publish"),
        const_cb_nop(400, "IOMFB_AP::unk_400"),
        raw_cb(401, "IOMFB_AP::get_uint_prop", cb_get_uint_prop),
        const_cb_nop(406, "IOMFB_AP::set_fx_prop"),
        raw_cb(408, "IOMFB_AP::get_frequency", cb_get_frequency),
        raw_cb(411, "IOMFB_AP::map_reg", cb_map_reg),
        raw_cb(413, "IOMFB_AP::sr_set_property_dict", cb_sr_set_property_dict),
        const_cb_true(414, "IOMFB_AP::sr_set_property_int"),
        const_cb_true(415, "IOMFB_AP::sr_set_property_bool"),
        raw_cb(451, "IOMFB_AP::allocate_buffer", cb_allocate_buffer),
        raw_cb(454, "IOMFB_AP::release_mem_desc", cb_release_mem_desc),
        const_cb_true(552, "IOMFB_AP::set_property_dict_0"),
        raw_cb(561, "IOMFB_AP::set_property_dict", cb_set_property_dict),
        const_cb_true(563, "IOMFB_AP::set_property_int"),
        const_cb_true(565, "IOMFB_AP::set_property_bool"),
        const_cb_true(567, "IOMFB_AP::set_property_str"),
        const_cb_zero(572, "IOMFB_AP::start_stop_event"),
        raw_cb(575, "IOMFB_AP::hotplug", cb_hotplug_v26),
        const_cb_nop(576, "IOMFB_AP::powerstate_notify"),
        const_cb_nop(581, "IOMFB_AP::unk_581"),
        const_cb_true(582, "IOMFB_AP::create_default_fb_surface"),
        raw_cb(590, "IOMFB_AP::swap_complete", cb_swap_complete),
        raw_cb(592, "IOMFB_AP::swap_complete_intent_gated", cb_swap_complete_intent),
        const_cb_nop(594, "IOMFB_AP::display_reenable_notify"),
        const_cb_nop(595, "IOMFB_AP::unk_595"),
        const_cb_nop(598, "IOMFB_AP::unk_598"),
        const_cb_nop(599, "IOMFB_AP::unk_599"),
    ];

    /// `Dxxx` callback table of the M5 27.3 firmware interface.
    const CB_M5_V27_3: &'a [CallbackEntry<CbHost<'a>>] = &[
        const_cb_true(0, "IOMFB_AP::did_boot_signal"),
        const_cb_true(1, "IOMFB_AP::did_power_on_signal"),
        const_cb_nop(2, "IOMFB_AP::will_power_off_signal"),
        raw_cb(3, "IOMFB_AP::rt_bandwidth_m5", cb_rt_bandwidth_m5),
        const_cb_nop(5, "IOMFB_AP::unk_005"),
        raw_cb(6, "IOMFB_AP::set_frame_sync_props", cb_set_frame_sync_v26),
        const_cb_true(100, "IOMFB_AP::match_pmu_service"),
        const_cb_zero(101, "IOMFB_AP::get_display_default_stride"),
        const_cb_nop(102, "IOMFB_AP::set_number_property"),
        const_cb_nop(104, "IOMFB_AP::set_boolean_property"),
        const_cb_nop(106, "IOMFB_AP::set_property"),
        const_cb_true(107, "IOMFB_AP::create_provider_service"),
        const_cb_true(108, "IOMFB_AP::create_product_service"),
        const_cb_false(109, "IOMFB_AP::unk_109"),
        const_cb_true(110, "IOMFB_AP::create_iomfb_service"),
        const_cb_false(111, "IOMFB_AP::unk_111"),
        const_cb_true(112, "IOMFB_AP::create_backlight_service"),
        raw_cb(113, "IOMFB_AP::passthrough_stats_dict", cb_passthrough_dict_v26),
        const_cb_zero(114, "IOMFB_AP::get_tiling_state"),
        const_cb_nop(116, "IOMFB_AP::unk_116"),
        raw_cb(120, "IOMFB_AP::boot_1", cb_boot_1),
        const_cb_false(121, "IOMFB_AP::is_dark_boot"),
        const_cb_false(122, "IOMFB_AP::is_waking_from_hibernate"),
        raw_cb(124, "IOMFB_AP::read_edt_data", cb_read_edt_data_v26),
        raw_cb(126, "IOMFB_AP::prop_start", cb_prop_start),
        raw_cb(127, "IOMFB_AP::prop_chunk", cb_prop_chunk),
        raw_cb(128, "IOMFB_AP::prop_end", cb_prop_end),
        const_cb_nop(130, "IOMFB_AP::unk_130"),
        const_cb_zero(133, "IOMFB_AP::unk_133"),
        raw_cb(201, "IOMFB_AP::map_piodma", cb_map_piodma),
        raw_cb(202, "IOMFB_AP::unmap_piodma", cb_unmap_piodma_v26),
        const_cb_true(204, "IOMFB_AP::unk_204"),
        const_cb_true(206, "IOMFB_AP::match_pmu_service_2"),
        const_cb_true(207, "IOMFB_AP::match_backlight_service"),
        const_cb_nop(208, "IOMFB_AP::update_backlight_factor_prop"),
        raw_cb(209, "IOMFB_AP::get_time", cb_get_time),
        const_cb_nop(300, "IOMFB_AP::pr_publish"),
        const_cb_nop(400, "IOMFB_AP::unk_400"),
        raw_cb(401, "IOMFB_AP::get_uint_prop", cb_get_uint_prop),
        const_cb_nop(405, "IOMFB_AP::unk_405"),
        const_cb_nop(406, "IOMFB_AP::set_fx_prop"),
        raw_cb(408, "IOMFB_AP::get_frequency", cb_get_frequency),
        raw_cb(413, "IOMFB_AP::sr_set_property_dict", cb_sr_set_property_dict),
        const_cb_true(414, "IOMFB_AP::sr_set_property_int"),
        const_cb_true(415, "IOMFB_AP::sr_set_property_bool"),
        raw_cb(451, "IOMFB_AP::allocate_buffer", cb_allocate_buffer),
        raw_cb(454, "IOMFB_AP::release_mem_desc", cb_release_mem_desc),
        const_cb_true(552, "IOMFB_AP::set_property_dict_0"),
        raw_cb(561, "IOMFB_AP::set_property_dict", cb_set_property_dict),
        const_cb_true(563, "IOMFB_AP::set_property_int"),
        const_cb_true(565, "IOMFB_AP::set_property_bool"),
        const_cb_true(567, "IOMFB_AP::set_property_str"),
        const_cb_true(569, "IOMFB_AP::remove_property"),
        const_cb_zero(572, "IOMFB_AP::start_stop_event"),
        raw_cb(574, "IOMFB_AP::power_up_dart_m5", cb_power_up_dart_u64),
        raw_cb(575, "IOMFB_AP::hotplug", cb_hotplug_v26),
        const_cb_nop(576, "IOMFB_AP::power_path_notify"),
        const_cb_true(579, "IOMFB_AP::unk_579"),
        const_cb_nop(580, "IOMFB_AP::unk_580"),
        const_cb_nop(582, "IOMFB_AP::swap_associated_notify"),
        const_cb_true(586, "IOMFB_AP::unk_586"),
        const_cb_nop(590, "IOMFB_AP::swap_notify_m5"),
        raw_cb(594, "IOMFB_AP::swap_complete", cb_swap_complete),
        raw_cb(596, "IOMFB_AP::swap_complete_intent_gated", cb_swap_complete_intent),
        const_cb_nop(598, "IOMFB_AP::display_reenable_notify"),
        const_cb_nop(603, "IOMFB_AP::unk_603"),
    ];
}
