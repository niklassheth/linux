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
use kernel::workqueue::{self, impl_has_work, new_work, Work, WorkItem};

use crate::common::mem::{DcpBuffer, MemTable, PhysRange, IOMMU_PAGE_SIZE};
use crate::common::parser::{parse_m3_timing_params, parse_refresh_intervals};
use crate::common::swap::{fixed_presentation_deadline, SwapTiming, SwapTracker};
use crate::config::{BacklightModel, ChipConfig, IomfbAbi};
use crate::engine::EngineTransportBridge;
use crate::engine::os_parser::{
    parse_color_elements, parse_display_attributes, parse_timing_elements, ParsedColorMode,
    ParsedDisplayAttrs, ParsedTimingMode,
};
use crate::hw::a18_pro;
use crate::hw::m4;
use crate::hw::m5;
use crate::hw::wire_common::{
    AbortSwapsReqV26, AllocateBufferReq, AllocateBufferResp, GetUintPropResp, MapBufReq,
    MapBufRespV26, MapRegReqModern, MapRegRespModern, ObjPropIntReq, PropEndReq, ReadEdtDataReq,
    ReadEdtDataRespV26, RectWire, RtBandwidthCompact, RtBandwidthLegacy, SetDigitalOutModeReq,
    SetFrameSyncPropsReqV26, SetMatrixReq, SetPowerStateResp, SurfaceModern, SwapStartReqV26,
    SwapStartRespV26, SwapSubmitRespV26, UnmapPiodmaReqV26, SWAP_COMPLETE_V26_TS0_OFFSET,
    SWAP_COMPLETE_V26_TS2_OFFSET, SWAP_SURFACES,
};
use crate::iface::{M3TimingParams, ModeSelection, Rect, RefreshIntervals};
use crate::iomfb_rpc::{
    const_cb_false, const_cb_nop, const_cb_true, const_cb_zero, dispatch_rx_callback,
    prepare_tx_raw, raw_cb, resolve_rx_ack, shmem_as_mut_slice, shmem_as_slice, CallbackAction,
    CallbackEntry, ChannelStack, ContextId, IomfbRtkitMsg, REGION_SIZE, SHMEM_SIZE,
};
use crate::transport::endpoints::IOMFB as IOMFB_ENDPOINT;
use crate::wire::{Le32, Le64, WireRead, WireWrite};

/// Active multi-plane frame passed from KMS atomic flush to [`IomfbCore::submit_swap`].
pub(crate) struct SwapSubmission {
    /// Active hardware surfaces (`0..=4`).
    pub(crate) surfaces: [Option<(SurfaceModern, u64, Rect, Rect)>; SWAP_SURFACES],
    /// Optional brightness update in fixed-point milli-nits (`1 nit = 1000 mNits`).
    pub(crate) brightness_milli_nits: Option<u32>,
    /// Maximum panel brightness in milli-nits (used by M5 `LinearNitsWithPlanes` / `OledPanel`).
    pub(crate) max_milli_nits: u32,
    /// Set true when submitting a blank / clear frame.
    pub(crate) clear: bool,
    /// Present as soon as the panel allows instead of on the fixed refresh grid.
    pub(crate) vrr: bool,
}

impl Default for SwapSubmission {
    fn default() -> Self {
        Self {
            surfaces: [None, None, None, None],
            brightness_milli_nits: None,
            max_milli_nits: 0,
            clear: false,
            vrr: false,
        }
    }
}

/// Kind of deferred callback work to execute on a sleepable worker thread
/// before acknowledging the firmware callback frame.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum DeferredCbKind {
    /// `D121`/`D120` (`boot_1`) nested startup RPC chain.
    Boot1,
    /// `D451` (`allocate_buffer`) coherent DMA allocation executed off the
    /// RTKit RX thread so large buffers (up to 96 MiB for BICS history) never
    /// stall RTKit message dispatch or run under `IomfbCore::state`.
    AllocateBuffer,
}

/// Queued deferred callback waiting for completion on [`IomfbCore::deferred_work`].
struct DeferredCallback {
    ctx: ContextId,
    kind: DeferredCbKind,
    input: KVec<u8>,
}

/// Maximum single `D451` firmware scratch allocation (`96 MiB`, covering the
/// `68.7 MiB` BICS history buffer `0x044bc000`).
const MAX_ALLOC_BUFFER_SIZE: u64 = 96 * 1024 * 1024;

/// How long a synchronous IOMFB call may stay unanswered before the RPC
/// channel is declared dead.
const RPC_TIMEOUT_MS: u32 = 10_000;

/// The same for BICS calls. They work on tens of megabytes of panel data with
/// arguments chosen by userspace, and are not part of driving the output. Wait
/// longer before giving up the panel over one: a late answer only costs a stall.
const BICS_RPC_TIMEOUT_MS: u32 = 30_000;

/// Largest response payload a synchronous call can return (one shmem context region).
const MAX_RESP_LEN: usize = REGION_SIZE;

/// The part of the IOMFB state that firmware callback handlers work on.
///
/// It is a separate structure from the RPC call stacks so that the callback
/// dispatcher can hold the call stacks and a handler can hold this state at
/// the same time through ordinary disjoint borrows.
struct CbState {
    mem: MemTable,
    swaps: SwapTracker,
    /// Chunked property reassembly buffer (`D127`..`D129` on M4; `D126`..`D128` on M5).
    prop_buf: KVec<u8>,
    /// Parsed firmware display catalog.
    timing_modes: KVec<ParsedTimingMode>,
    color_modes: KVec<ParsedColorMode>,
    attrs: ParsedDisplayAttrs,
    refresh_intervals: RefreshIntervals,
    m3_timing: M3TimingParams,
    /// Optional fallback coverglass serial for `D400("DORPcoverglass-serial-number")`
    /// when not provided by device tree.
    coverglass_serial: KVec<u8>,
    boot_1_seen: bool,
    connected: bool,
}

/// Mutable IOMFB RPC & property state, initialized in place on the heap.
struct IomfbState {
    shmem_cpu: *mut u8,
    shmem_dva: u64,
    channels: [ChannelStack; 6],
    /// CPU-private bounce buffer for incoming callback payloads read out of shmem.
    cb_bounce_in: KVec<u8>,
    cb: CbState,
    /// Per-context synchronous call completion counters (`CMD`, `CB`, `OOBCMD`, ...).
    ack_seq: [u64; 6],
    /// Per-context dynamically sized ACK payload buffers (up to `REGION_SIZE`, no silent truncation).
    last_ack_buf: [KVec<u8>; 6],
    /// The coprocessor is parked or powered down and takes no calls.
    offline: bool,
    /// FIFO queue of deferred nested-RPC callbacks drained by [`IomfbCore::deferred_work`].
    deferred_queue: KVec<DeferredCallback>,
    /// FIFO queue of deferred `D451` leaf DMA allocations drained by [`IomfbCore::alloc_work`]
    /// (separate work item so `D451` nested inside `boot_1` never self-deadlocks).
    alloc_queue: KVec<DeferredCallback>,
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
                cb_bounce_in: KVec::new(),
                cb <- try_init!(CbState {
                    mem <- MemTable::init(),
                    swaps: SwapTracker::new(),
                    prop_buf: KVec::new(),
                    timing_modes: KVec::new(),
                    color_modes: KVec::new(),
                    attrs: ParsedDisplayAttrs::default(),
                    refresh_intervals: RefreshIntervals::default(),
                    m3_timing: M3TimingParams::default(),
                    coverglass_serial: KVec::new(),
                    boot_1_seen: false,
                    connected: false,
                }),
                ack_seq: [0; 6],
                last_ack_buf <- pin_init::init_array_from_fn(|_| KVec::new()),
                offline: false,
                deferred_queue: KVec::new(),
                alloc_queue: KVec::new(),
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

    /// Refresh range of the active mode, if firmware can vary its frame time.
    ///
    /// Some built-in panels report no variable refresh rates in their timing
    /// modes and publish the range only in `IOMFBDisplayRefresh`, which may
    /// arrive after the modeset. Evaluate it on use.
    fn active_refresh_range(&self) -> Option<RefreshIntervals> {
        let range = self.cb.refresh_intervals;
        self.active_mode
            .filter(|m| m.built_in && range.matches_mode(m.period_nclks))
            .map(|_| range)
    }

    /// Computes `(lead_time_nclks, frame_period_nclks)` from firmware's latest
    /// `M3TimingParameters` and `IOMFBDisplayRefresh` dictionaries. On VRR panels
    /// where `subframe-duration-nclks` is a finer subframe quantum (e.g. 240 Hz on
    /// a 120 Hz max panel), clamp the default frame period up to `minimum`.
    ///
    /// In a variable refresh mode, firmware settles each subframe one refresh
    /// step ahead. A swap that arrives later than that slips by a subframe or
    /// more, even if it still meets `display-lead-time-nclks`.
    fn effective_timing_nclks(&self) -> (u64, u64) {
        let mut lead = self.cb.m3_timing.lead_time_nclks;
        let mut period = self.cb.m3_timing.subframe_duration_nclks;
        if period != 0 && self.cb.refresh_intervals.is_valid_vrr() {
            period = period.max(self.cb.refresh_intervals.minimum);
        }
        if let Some(range) = self.active_refresh_range() {
            lead = lead.max(range.step);
        }
        (lead, period)
    }

    /// Chooses the timestamps of a swap whose frame is ready at `ready`. With
    /// `vrr`, present it at once; firmware enforces the panel's intervals.
    fn swap_timing(&self, ready: u64, vrr: bool) -> SwapTiming {
        if let Some(range) = self.active_refresh_range() {
            let target = if vrr {
                ready
            } else {
                fixed_presentation_deadline(
                    self.cb.swaps.last_timestamp,
                    ready,
                    self.effective_timing_nclks().0,
                    &range,
                )
            };
            SwapTiming::Scheduled { target, ready }
        } else if self.active_mode.is_some_and(|m| m.mode_vrr) {
            SwapTiming::Constant
        } else {
            SwapTiming::None
        }
    }
}

/// Callback host handed to `dispatch_rx_callback`: the callback-visible state
/// plus the host hooks, borrowed for the duration of one dispatch.
struct CbHost<'a> {
    ops: &'a Arc<EngineTransportBridge>,
    st: &'a mut CbState,
    deferred_hotplug: Option<bool>,
    deferred_swap: Option<(u32, u64, u64)>,
    timing_changed: bool,
    vrr_caps_changed: bool,
    deferred_cb: Option<(DeferredCbKind, KVec<u8>)>,
    deferred_drop: Option<DcpBuffer>,
    notify_wq: bool,
}

/// Pre-allocated swap request scratch buffer owned by [`IomfbCore::txn`] so
/// atomic page flips never `kmalloc`/`kfree` on the hot path.
enum SwapScratch {
    M4(KBox<m4::wire::SwapSubmitReq>),
    T8140(KBox<a18_pro::wire::SwapSubmitReq>),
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
            IomfbAbi::V26_6T8140 => {
                let mut u = KBox::<a18_pro::wire::SwapSubmitReq>::new_uninit(GFP_KERNEL)?;
                // SAFETY: all fields in `a18_pro::wire::SwapSubmitReq` are zero-safe wire primitives.
                let b = unsafe {
                    core::ptr::write_bytes(u.as_mut_ptr(), 0, 1);
                    u.assume_init()
                };
                Ok(Self::T8140(b))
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

    /// Zeroes and populates this ABI's `SwapSubmitReq` wire buffer, returning
    /// its raw wire bytes ready for transmission.
    #[allow(clippy::too_many_arguments)]
    fn populate_and_bytes(
        &mut self,
        sub: &SwapSubmission,
        backlight_model: BacklightModel,
        swap_id: u32,
        disabled_mask: u32,
        first_swap: bool,
        timing: SwapTiming,
        limit_changed: bool,
    ) -> &[u8] {
        match self {
            Self::M4(req_box) => {
                let req = &mut **req_box;
                // SAFETY: all fields in `m4::wire::SwapSubmitReq` are zero-safe wire primitives.
                unsafe { core::ptr::write_bytes(req as *mut m4::wire::SwapSubmitReq, 0, 1) };
                populate_swap_common(
                    SwapCommonFields {
                        surf: &mut req.surf,
                        surf_iova: &mut req.surf_iova,
                        surf_null: &mut req.surf_null,
                        surf2_null: Some(&mut req.surf2_null),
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
                        ts64_unk: &mut req.swap.ts64_unk,
                        ts3: &mut req.swap.ts3,
                        flags1: &mut req.swap.flags1,
                        flags2: &mut req.swap.flags2,
                        swap_enabled: &mut req.swap.swap_enabled,
                        swap_completed: &mut req.swap.swap_completed,
                        presents_surface: &mut req.swap.presents_surface,
                    },
                    sub,
                    swap_id,
                    disabled_mask,
                    first_swap,
                    timing,
                );
                if let Some(milli_nits) = sub.brightness_milli_nits {
                    if backlight_model == BacklightModel::Binary64Nits {
                        req.swap.set_brightness(milli_nits);
                    }
                }
                // SAFETY: `m4::wire::SwapSubmitReq: WireWrite` is fully initialized.
                unsafe {
                    core::slice::from_raw_parts(
                        (req as *const m4::wire::SwapSubmitReq).cast::<u8>(),
                        core::mem::size_of::<m4::wire::SwapSubmitReq>(),
                    )
                }
            }
            Self::T8140(req_box) => {
                let req = &mut **req_box;
                // SAFETY: all fields in `a18_pro::wire::SwapSubmitReq` are zero-safe wire primitives.
                unsafe { core::ptr::write_bytes(req as *mut a18_pro::wire::SwapSubmitReq, 0, 1) };
                populate_swap_common(
                    SwapCommonFields {
                        surf: &mut req.surf,
                        surf_iova: &mut req.surf_iova,
                        surf_null: &mut req.surf_null,
                        surf2_null: None,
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
                        ts64_unk: &mut req.swap.ts64_unk,
                        ts3: &mut req.swap.ts3,
                        flags1: &mut req.swap.flags1,
                        flags2: &mut req.swap.flags2,
                        swap_enabled: &mut req.swap.swap_enabled,
                        swap_completed: &mut req.swap.swap_completed,
                        presents_surface: &mut req.swap.presents_surface,
                    },
                    sub,
                    swap_id,
                    disabled_mask,
                    first_swap,
                    timing,
                );
                if let Some(milli_nits) = sub.brightness_milli_nits {
                    if backlight_model == BacklightModel::LinearNitsWithPlanes {
                        req.swap.set_brightness(milli_nits, sub.max_milli_nits);
                    }
                }
                // SAFETY: `a18_pro::wire::SwapSubmitReq: WireWrite` is fully initialized.
                unsafe {
                    core::slice::from_raw_parts(
                        (req as *const a18_pro::wire::SwapSubmitReq).cast::<u8>(),
                        core::mem::size_of::<a18_pro::wire::SwapSubmitReq>(),
                    )
                }
            }
            Self::M5(req_box) => {
                let req = &mut **req_box;
                // SAFETY: all fields in `m5::wire::SwapSubmitReq` are zero-safe wire primitives.
                unsafe { core::ptr::write_bytes(req as *mut m5::wire::SwapSubmitReq, 0, 1) };
                populate_swap_common(
                    SwapCommonFields {
                        surf: &mut req.surf,
                        surf_iova: &mut req.surf_iova,
                        surf_null: &mut req.surf_null,
                        surf2_null: Some(&mut req.surf2_null),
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
                        ts64_unk: &mut req.swap.ts64_unk,
                        ts3: &mut req.swap.ts3,
                        flags1: &mut req.swap.flags1,
                        flags2: &mut req.swap.flags2,
                        swap_enabled: &mut req.swap.swap_enabled,
                        swap_completed: &mut req.swap.swap_completed,
                        presents_surface: &mut req.swap.presents_surface,
                    },
                    sub,
                    swap_id,
                    disabled_mask,
                    first_swap,
                    timing,
                );
                if let Some(milli_nits) = sub.brightness_milli_nits {
                    match backlight_model {
                        BacklightModel::LinearNitsWithPlanes => {
                            req.swap.set_brightness(
                                milli_nits,
                                sub.max_milli_nits,
                                first_swap,
                                limit_changed,
                            );
                        }
                        BacklightModel::Binary64Nits => {}
                    }
                }
                // SAFETY: `m5::wire::SwapSubmitReq: WireWrite` is fully initialized.
                unsafe {
                    core::slice::from_raw_parts(
                        (req as *const m5::wire::SwapSubmitReq).cast::<u8>(),
                        core::mem::size_of::<m5::wire::SwapSubmitReq>(),
                    )
                }
            }
        }
    }
}

/// Mutable view of the wire fields shared by M4 and M5 `SwapSubmitReq`.
struct SwapCommonFields<'a> {
    surf: &'a mut [SurfaceModern; SWAP_SURFACES],
    surf_iova: &'a mut [Le64; SWAP_SURFACES],
    surf_null: &'a mut [u8; SWAP_SURFACES],
    surf2_null: Option<&'a mut [u8; 6]>,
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
    ts64_unk: &'a mut Le64,
    ts3: &'a mut Le64,
    flags1: &'a mut Le64,
    flags2: &'a mut Le64,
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
    timing: SwapTiming,
) {
    const IOMFB_SET_BACKGROUND: u32 = 1 << 31;
    // Mark the timestamps as real presentation times.
    const SWAP_FLAGS1_TIMED: u64 = 1 << 26;
    const SWAP_FLAGS2_TIMED: u64 = 1 << 2;

    *out.swap_id = Le32::new(swap_id);
    *out.has_completion = 1;
    if let Some(s2) = out.surf2_null {
        *s2 = [1; 6];
    }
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
    } else {
        match timing {
            SwapTiming::None => {}
            SwapTiming::Constant => {
                *out.ts1 = Le64::new(120);
                *out.ts2 = Le64::new(120);
                *out.ts3 = Le64::new(120);
            }
            SwapTiming::Scheduled { target, ready } => {
                *out.ts1 = Le64::new(target);
                *out.ts2 = Le64::new(ready);
                *out.ts64_unk = Le64::new(ready);
                *out.ts3 = Le64::new(ready);
                *out.flags1 = Le64::new(SWAP_FLAGS1_TIMED);
                *out.flags2 = Le64::new(SWAP_FLAGS2_TIMED);
            }
        }
    }
    *out.swap_enabled = Le32::new(swap_enabled);
    *out.swap_completed = Le32::new(swap_enabled);
    *out.presents_surface = u8::from(any_surface);
}

/// Host-side DMA buffers of the BICS calls, guarded by [`IomfbCore::bics_dma`].
///
/// A BICS call allocates, uses and frees its buffer under one hold of that lock.
/// Whoever powers the engine down first takes the lock to clear `available`, so
/// no buffer is ever mapped or unmapped on a gated DART.
struct BicsDma {
    /// The engine is running, so buffers may be mapped and unmapped.
    available: bool,
    /// Buffers of transfers that were abandoned before firmware reported them
    /// finished, with their block ID. Firmware may still write to them, so they
    /// stay mapped until the block's DMA is idle again or the engine is torn down.
    abandoned: KVec<(u32, DcpBuffer)>,
}

impl BicsDma {
    /// Returns `buf` if the transfer that used it finished, or abandons it if
    /// the transfer failed in a way that leaves firmware's use of it unknown.
    fn finish<T>(&mut self, block_id: u32, buf: DcpBuffer, res: Result<T>) -> Result<(T, DcpBuffer)> {
        match res {
            Ok(v) => Ok((v, buf)),
            Err(e) => {
                // Cannot fail: `bics_dma_begin` reserved the slot.
                let _ = self.abandoned.push((block_id, buf), GFP_KERNEL);
                Err(e)
            }
        }
    }
}

/// Proof that the caller holds [`IomfbCore::txn`].
type TxnGuard<'a> = kernel::sync::MutexGuard<'a, SwapScratch>;

/// Thread-safe Rust IOMFB protocol core owned by one [`DcpEngine`].
#[pin_data(PinnedDrop)]
pub(crate) struct IomfbCore {
    cfg: &'static ChipConfig,
    ops: Arc<EngineTransportBridge>,
    crashed: AtomicBool,
    /// The last frame swap failed. Set and tested only for logging.
    swap_failing: AtomicBool,
    /// Serializes whole outbound transactions (a modeset, a power change, a
    /// `swap_start` + `swap_submit` pair, the retirement notification) and
    /// owns the pre-allocated swap scratch buffer.
    /// Taken before `state`; never taken on the RTKit receive path or deferred
    /// callback worker.
    #[pin]
    txn: Mutex<SwapScratch>,
    #[pin]
    state: Mutex<KBox<IomfbState>>,
    /// BICS DMA buffers. Taken before `txn`.
    #[pin]
    bics_dma: Mutex<BicsDma>,
    /// Asks the holder of `bics_dma` to abandon a transfer it is polling.
    bics_abort: AtomicBool,
    /// Dynamically confirmed by probing IOMFB firmware (`A498`) at startup.
    bics_supported: AtomicBool,
    #[pin]
    ack_wq: CondVar,
    /// Dedicated work item executing deferred nested-RPC callbacks (e.g.
    /// `D121`/`D120` `boot_1`) outside the RTKit receive thread.
    #[pin]
    deferred_work: Work<IomfbCore, 0>,
    /// Independent work item executing leaf `D451` (`allocate_buffer`) DMA
    /// allocations off the RTKit RX thread so `D451` triggered inside `boot_1`
    /// runs concurrently without deadlocking `deferred_work`.
    #[pin]
    alloc_work: Work<IomfbCore, 1>,
}

impl_has_work! {
    impl HasWork<Self, 0> for IomfbCore { self.deferred_work }
    impl HasWork<Self, 1> for IomfbCore { self.alloc_work }
}

impl WorkItem<0> for IomfbCore {
    type Pointer = Arc<Self>;

    fn run(this: Arc<Self>) {
        loop {
            let job = {
                let mut st = this.state.lock();
                if st.offline || this.crashed.load(Ordering::Acquire) {
                    st.deferred_queue.clear();
                    return;
                }
                let Ok(job) = st.deferred_queue.remove(0) else {
                    return;
                };
                job
            };
            match job.kind {
                DeferredCbKind::Boot1 => {
                    let res = this.run_boot_1_chain();
                    let reply: [u8; 1] = match res {
                        Ok(()) => [1],
                        Err(e) => {
                            pr_err!(
                                "appledrm: engine {} IOMFB boot_1 deferred chain failed: {:?}\n",
                                this.ops.engine_id().0,
                                e
                            );
                            [0]
                        }
                    };
                    if let Err(e) = this.complete_deferred_callback(job.ctx, &reply) {
                        pr_err!(
                            "appledrm: engine {} IOMFB boot_1 deferred ACK failed: {:?}\n",
                            this.ops.engine_id().0,
                            e
                        );
                    }
                }
                DeferredCbKind::AllocateBuffer => {}
            }
        }
    }
}

impl WorkItem<1> for IomfbCore {
    type Pointer = Arc<Self>;

    fn run(this: Arc<Self>) {
        loop {
            let job = {
                let mut st = this.state.lock();
                if st.offline || this.crashed.load(Ordering::Acquire) {
                    st.alloc_queue.clear();
                    return;
                }
                let Ok(job) = st.alloc_queue.remove(0) else {
                    return;
                };
                job
            };
            let mut reply = [0u8; core::mem::size_of::<AllocateBufferResp>()];
            let reply_len = this.run_allocate_buffer(&job.input, &mut reply);
            if let Err(e) = this.complete_deferred_callback(job.ctx, &reply[..reply_len]) {
                pr_err!(
                    "appledrm: engine {} IOMFB D451 deferred ACK failed: {:?}\n",
                    this.ops.engine_id().0,
                    e
                );
            }
        }
    }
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
                swap_failing: AtomicBool::new(false),
                txn <- kernel::new_mutex!(scratch, "dcp_iomfb_txn"),
                state <- kernel::new_mutex!(st, "dcp_iomfb"),
                bics_dma <- kernel::new_mutex!(
                    BicsDma {
                        available: false,
                        abandoned: KVec::new(),
                    },
                    "dcp_bics_dma"
                ),
                bics_abort: AtomicBool::new(false),
                bics_supported: AtomicBool::new(false),
                ack_wq <- kernel::new_condvar!("dcp_iomfb_wq"),
                deferred_work <- new_work!("dcp_iomfb_deferred"),
                alloc_work <- new_work!("dcp_iomfb_alloc"),
            }),
            GFP_KERNEL,
        )
    }

    fn cancel_deferred_work_sync(&self) {
        // SAFETY: `self` is pinned inside `Arc<IomfbCore>` and both work items
        // were initialized via `new_work!`. Called without holding `txn` or `state`.
        unsafe {
            let w0 = <Self as kernel::workqueue::HasWork<Self, 0>>::raw_get_work(
                core::ptr::from_ref(self).cast_mut(),
            );
            kernel::bindings::cancel_work_sync(w0.cast());
            let w1 = <Self as kernel::workqueue::HasWork<Self, 1>>::raw_get_work(
                core::ptr::from_ref(self).cast_mut(),
            );
            kernel::bindings::cancel_work_sync(w1.cast());
        }
    }

    /// Unmaps all PIODMA buffers and frees all firmware DMA buffers plus the
    /// IOMFB shmem window. Must be called while the engine's DART/PIODMA
    /// power domains are active (e.g. during `DcpEngine::shutdown`).
    pub(crate) fn free_all_dma(&self) {
        self.crashed.store(true, Ordering::Release);
        {
            let mut st = self.state.lock();
            st.offline = true;
            st.deferred_queue.clear();
            st.alloc_queue.clear();
        }
        self.ack_wq.notify_all();
        self.cancel_deferred_work_sync();
        self.stop_bics_dma().abandoned.clear();

        let _txn = self.txn.lock();
        let mut st = self.state.lock();
        st.offline = true;
        st.cb.mem.clear();
        if !st.shmem_cpu.is_null() {
            self.ops
                .dma_free_dcp(st.shmem_cpu, st.shmem_dva, SHMEM_SIZE);
            st.shmem_cpu = core::ptr::null_mut();
            st.shmem_dva = 0;
        }
        self.ack_wq.notify_all();
    }

    /// Marks the IOMFB coprocessor crashed and wakes any blocked RPC waiters.
    pub(crate) fn mark_crashed(&self) {
        self.crashed.store(true, Ordering::Release);
        drop(self.state.lock());
        self.ack_wq.notify_all();
    }

    /// Ends any BICS transfer in progress and rejects further ones until
    /// [`Self::set_online`]. Has to happen while the engine is still powered.
    fn stop_bics_dma(&self) -> kernel::sync::MutexGuard<'_, BicsDma> {
        self.bics_abort.store(true, Ordering::Release);
        let mut dma = self.bics_dma.lock();
        dma.available = false;
        dma
    }

    /// Stops accepting calls once the in-flight transaction has finished.
    /// Used before the coprocessor is parked: a call sent to a stopped
    /// coprocessor would never be answered.
    pub(crate) fn set_offline(&self) {
        drop(self.stop_bics_dma());
        let _txn = self.txn.lock();
        self.state.lock().offline = true;
        self.ack_wq.notify_all();
    }

    /// Accepts calls again after the coprocessor has (re)started.
    pub(crate) fn set_online(&self) {
        {
            let _txn = self.txn.lock();
            self.state.lock().offline = false;
        }
        let mut dma = self.bics_dma.lock();
        dma.available = true;
        self.bics_abort.store(false, Ordering::Release);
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
    pub(crate) fn is_connected(&self) -> bool {
        self.state.lock().cb.connected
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
        {
            let mut st = self.state.lock();
            st.cb.connected = false;
            st.active_mode = None;
            st.active_surface_mask = 0;
            st.surfaces_cleared = false;
            st.cb.timing_modes.clear();
            st.cb.color_modes.clear();
        }
        self.ack_wq.notify_all();
    }

    /// Dispatches one incoming 64-bit RTKit message received on `IOMFB_ENDPOINT` (`0x37`).
    pub(crate) fn handle_rtkit_msg(self: &Arc<Self>, raw: u64) -> Result<()> {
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
        {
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
            let cidx = ctx.idx();
            st.last_ack_buf[cidx].clear();
            if !out.is_empty() {
                st.last_ack_buf[cidx].resize(out.len(), 0u8, GFP_KERNEL)?;
                let src_ptr = out.as_ptr();
                for i in 0..out.len() {
                    // SAFETY: `out` is a validated slice inside `shmem_ro`.
                    st.last_ack_buf[cidx][i] = unsafe { core::ptr::read_volatile(src_ptr.add(i)) };
                }
            }
            st.ack_seq[cidx] = st.ack_seq[cidx].wrapping_add(1);
        }

        self.ack_wq.notify_all();
        Ok(())
    }

    /// Completes a previously deferred firmware callback by popping its frame
    /// from `cb_ctx`, writing `reply_bytes` into its shmem output buffer, and
    /// sending the RTKit ACK word.
    fn complete_deferred_callback(&self, cb_ctx: ContextId, reply_bytes: &[u8]) -> Result<()> {
        let ack_word = {
            let mut st = self.state.lock();
            if st.shmem_cpu.is_null() {
                return Err(ENODEV);
            }
            let shmem_ptr = st.shmem_cpu;
            // SAFETY: `shmem_ptr` is exclusively accessed under `self.state`.
            let shmem = unsafe { shmem_as_mut_slice(shmem_ptr) };
            if let Ok(frame) = st.channels[cb_ctx.idx()].pop() {
                let copy_len = reply_bytes.len().min(frame.expected_out_len);
                let end = frame.output_shmem_offset.saturating_add(copy_len);
                if copy_len > 0 && end <= shmem.len() {
                    shmem[frame.output_shmem_offset..end]
                        .copy_from_slice(&reply_bytes[..copy_len]);
                }
            }
            IomfbRtkitMsg::encode_ack(cb_ctx)
        };
        self.ops.rtkit_send(IOMFB_ENDPOINT, ack_word)
    }

    /// Executes the 7-call nested startup RPC sequence required inside the
    /// `D121`/`D120` (`boot_1`) callback from a sleepable workqueue context.
    fn run_boot_1_chain(&self) -> Result<()> {
        let abi = self.cfg.iomfb_abi.table();
        let bool_true = abi.bool_arg(true);
        let mut notifs = [0u8; 108];
        for idx in [6usize, 7, 8, 10, 11, 12, 25, 26] {
            notifs[idx * 4] = 1;
        }
        let _ = self.call_nested_typed::<(), ()>(abi.set_create_dfb, "IOMFB::set_create_dfb", &())?;
        let _ = self.call_nested_typed::<(), Le32>(abi.create_default_fb, "IOMFB::create_default_fb", &())?;
        let _ = self.call_nested_typed::<(), ()>(abi.setup_video_limits, "IOMFB::setup_video_limits", &())?;
        let _ = self.call_nested_typed::<[u8; 4], ()>(abi.flush_supports_power, "IOMFB::flush_supports_power", &bool_true)?;
        let _ = self.call_nested_typed::<[u8; 4], Le32>(abi.late_init_signal, "IOMFB::late_init_signal", &bool_true)?;
        let _ = self.call_nested_typed::<(), Le32>(abi.set_display_refresh_properties, "IOMFB::set_display_refresh_properties", &())?;
        let _ = self.call_nested_typed::<[u8; 108], ()>(abi.update_notify_clients, "IOMFB::update_notify_clients", &notifs)?;
        Ok(())
    }

    /// Executes a deferred `D451` (`allocate_buffer`) coherent DMA allocation
    /// off the RTKit RX thread and outside `self.state` / `self.txn`.
    fn run_allocate_buffer(&self, raw_in: &[u8], raw_out: &mut [u8]) -> usize {
        let compact = self.cfg.iomfb_abi.table().compact_alloc_resp;
        let out_len = if compact {
            core::mem::size_of::<m5::wire::AllocateBufferResp>()
        } else {
            core::mem::size_of::<AllocateBufferResp>()
        };
        let req_len = core::mem::size_of::<AllocateBufferReq>();
        if raw_in.len() < req_len {
            return out_len;
        }
        let Ok(req) = AllocateBufferReq::read_from_slice(&raw_in[..req_len]) else {
            return out_len;
        };
        let raw_size = req.size.get();
        if raw_size == 0 || raw_size > MAX_ALLOC_BUFFER_SIZE {
            pr_warn!(
                "appledrm: engine {} IOMFB D451 rejected size {:#x} (cap {:#x})\n",
                self.ops.engine_id().0,
                raw_size,
                MAX_ALLOC_BUFFER_SIZE
            );
            return out_len;
        }
        let Some(logical_size) = raw_size.checked_next_multiple_of(4096) else {
            return out_len;
        };
        let Some(mapped_size) = raw_size.checked_next_multiple_of(IOMMU_PAGE_SIZE) else {
            return out_len;
        };

        let buf = match DcpBuffer::alloc(self.ops.clone(), mapped_size) {
            Ok(b) => b,
            Err(e) => {
                pr_err!(
                    "appledrm: engine {} IOMFB D451 dma alloc {:#x} failed: {:?}\n",
                    self.ops.engine_id().0,
                    mapped_size,
                    e
                );
                return out_len;
            }
        };
        let dva = buf.dva();
        let id = {
            let mut st = self.state.lock();
            if st.offline || self.crashed.load(Ordering::Acquire) {
                drop(st);
                drop(buf);
                return out_len;
            }
            match st.cb.mem.insert(buf) {
                Ok(id) => id,
                Err(e) => {
                    pr_err!(
                        "appledrm: engine {} IOMFB D451 MemTable insert failed: {:?}\n",
                        self.ops.engine_id().0,
                        e
                    );
                    return out_len;
                }
            }
        };

        if compact {
            let resp = m5::wire::AllocateBufferResp {
                dva: Le64::new(dva),
                dva_size: Le64::new(logical_size),
                mem_desc_id: Le32::new(id.0),
            };
            let _ = resp.write_to_slice(&mut raw_out[..out_len]);
        } else {
            let resp = AllocateBufferResp {
                dva: Le64::new(dva),
                paddr: Le64::new(0),
                dva_size: Le64::new(logical_size),
                mem_desc_id: Le32::new(id.0),
            };
            let _ = resp.write_to_slice(&mut raw_out[..out_len]);
        }
        out_len
    }

    fn handle_callback(self: &Arc<Self>, ctx: ContextId, offset: u16, length: u32) -> Result<()> {
        let (
            doorbell,
            enqueue_deferred,
            enqueue_alloc,
            hotplug,
            swap_done,
            timing_changed,
            vrr_caps_changed,
            deferred_drop,
            notify_wq,
        ) = {
            let mut guard = self.state.lock();
            let st: &mut IomfbState = &mut guard;
            if st.shmem_cpu.is_null() {
                return Err(ENODEV);
            }
            // SAFETY: the shmem buffer is exclusively accessed under `self.state`
            // and is not part of `IomfbState` itself.
            let shmem = unsafe { shmem_as_mut_slice(st.shmem_cpu) };

            let (
                res,
                hotplug,
                swap_done,
                timing_changed,
                vrr_caps_changed,
                deferred_cb,
                deferred_drop,
                notify_wq,
            ) = {
                let mut host = CbHost {
                    ops: &self.ops,
                    st: &mut st.cb,
                    deferred_hotplug: None,
                    deferred_swap: None,
                    timing_changed: false,
                    vrr_caps_changed: false,
                    deferred_cb: None,
                    deferred_drop: None,
                    notify_wq: false,
                };
                let table = match self.cfg.iomfb_abi {
                    IomfbAbi::V26_6M4 | IomfbAbi::V26_6T8140 => CbHost::CB_M4_V26_6,
                    IomfbAbi::V27_3M5 => CbHost::CB_M5_V27_3,
                };
                let res = dispatch_rx_callback(
                    &mut host,
                    table,
                    self.cfg.rpc_quirks,
                    shmem,
                    &mut st.cb_bounce_in,
                    &mut st.channels,
                    ctx,
                    offset,
                    length,
                );
                (
                    res,
                    host.deferred_hotplug,
                    host.deferred_swap,
                    host.timing_changed,
                    host.vrr_caps_changed,
                    host.deferred_cb,
                    host.deferred_drop,
                    host.notify_wq,
                )
            };

            let action = match res {
                Ok((_tag, _name, act)) => act,
                Err(e) => {
                    pr_warn!("IOMFB cb dispatch err {:?} (ctx={:?}, off={:#x}, len={:#x})\n", e, ctx, offset, length);
                    CallbackAction::AckNow
                }
            };

            let (doorbell, enqueue_deferred, enqueue_alloc) = match action {
                CallbackAction::AckNow => (Some(IomfbRtkitMsg::encode_ack(ctx)), false, false),
                CallbackAction::DeferAck => {
                    if let Some((kind, input)) = deferred_cb {
                        let job = DeferredCallback { ctx, kind, input };
                        let queued = match kind {
                            DeferredCbKind::Boot1 => st.deferred_queue.push(job, GFP_KERNEL).is_ok(),
                            DeferredCbKind::AllocateBuffer => {
                                st.alloc_queue.push(job, GFP_KERNEL).is_ok()
                            }
                        };
                        if queued {
                            match kind {
                                DeferredCbKind::Boot1 => (None, true, false),
                                DeferredCbKind::AllocateBuffer => (None, false, true),
                            }
                        } else {
                            let _ = st.channels[ctx.idx()].pop();
                            (Some(IomfbRtkitMsg::encode_ack(ctx)), false, false)
                        }
                    } else {
                        (None, false, false)
                    }
                }
            };

            (
                doorbell,
                enqueue_deferred,
                enqueue_alloc,
                hotplug,
                swap_done,
                timing_changed,
                vrr_caps_changed,
                deferred_drop,
                notify_wq,
            )
        };

        // Drop any released `DcpBuffer` (`D454`) outside `self.state`.
        drop(deferred_drop);

        if enqueue_deferred {
            let _ = workqueue::system_dfl().enqueue::<_, 0>(Arc::clone(self));
        }
        if enqueue_alloc {
            let _ = workqueue::system_dfl().enqueue::<_, 1>(Arc::clone(self));
        }
        if let Some(msg) = doorbell {
            self.ops.rtkit_send(IOMFB_ENDPOINT, msg)?;
        }
        if notify_wq {
            self.ack_wq.notify_all();
        }

        if timing_changed {
            let (lead_nclks, period_nclks) = self.timing_params();
            if lead_nclks != 0 || period_nclks != 0 {
                self.ops.on_timing_params(lead_nclks, period_nclks);
            }
        }
        if vrr_caps_changed {
            self.ops.on_vrr_caps_changed();
        }
        if let Some((swap_id, clock0, clock2)) = swap_done {
            self.ops.on_swap_complete(swap_id, clock0, clock2);
        }
        if let Some(conn) = hotplug {
            // Wake `wait_sink` and any `blank()` clear-swap waiter.
            self.ack_wq.notify_all();
            self.ops.on_hotplug(conn);
        }
        Ok(())
    }

    /// Performs a synchronous nested outbound RPC call from a deferred
    /// callback worker (without taking `self.txn`, which is held by the
    /// outer call that triggered the callback).
    fn call_nested_typed<Req: WireWrite, Resp: WireRead>(
        &self,
        tag: &[u8; 4],
        name: &'static str,
        req: &Req,
    ) -> Result<Resp> {
        let in_len = core::mem::size_of::<Req>();
        // SAFETY: `Req: WireWrite` guarantees all bytes are initialized wire data.
        let in_bytes =
            unsafe { core::slice::from_raw_parts((req as *const Req).cast::<u8>(), in_len) };
        self.call_raw_txn_held::<Resp>(RPC_TIMEOUT_MS, false, tag, name, in_bytes)
    }

    /// Performs a synchronous outbound typed RPC call using an explicit ABI
    /// method tag and waits for its ACK. The caller holds the transaction lock.
    fn call_typed<Req: WireWrite, Resp: WireRead>(
        &self,
        _txn: &TxnGuard<'_>,
        oob: bool,
        tag: &[u8; 4],
        name: &'static str,
        req: &Req,
    ) -> Result<Resp> {
        let in_len = core::mem::size_of::<Req>();
        // SAFETY: `Req: WireWrite` guarantees all bytes are initialized wire data.
        let in_bytes =
            unsafe { core::slice::from_raw_parts((req as *const Req).cast::<u8>(), in_len) };
        self.call_raw_txn_held::<Resp>(RPC_TIMEOUT_MS, oob, tag, name, in_bytes)
    }

    /// Typed-response form of [`Self::call_raw`], with the same locking rule.
    fn call_raw_txn_held<Resp: WireRead>(
        &self,
        timeout_ms: u32,
        oob: bool,
        tag: &[u8; 4],
        name: &'static str,
        in_bytes: &[u8],
    ) -> Result<Resp> {
        let resp_len = core::mem::size_of::<Resp>();
        self.call_raw(
            timeout_ms,
            oob,
            tag,
            name,
            in_bytes,
            resp_len,
            Resp::read_from_slice,
        )
    }

    /// Performs one synchronous RPC and passes its `resp_len`-byte response to
    /// `read`. The caller must hold `self.txn` (or be running inside a deferred
    /// callback triggered by the `self.txn` holder).
    ///
    /// A call that is not answered within `timeout_ms` kills the engine: calls
    /// are strictly nested, so nothing else can be sent while it is pending.
    fn call_raw<R>(
        &self,
        timeout_ms: u32,
        oob: bool,
        tag: &[u8; 4],
        name: &'static str,
        in_bytes: &[u8],
        resp_len: usize,
        read: impl FnOnce(&[u8]) -> Result<R>,
    ) -> Result<R> {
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

        let (ctx, offset, len, _depth) = {
            // SAFETY: `shmem_ptr` is exclusively accessed under `self.state`.
            let shmem = unsafe { shmem_as_mut_slice(shmem_ptr) };
            prepare_tx_raw(shmem, &mut st.channels, oob, tag, in_bytes, resp_len)?
        };
        let cidx = ctx.idx();
        let expected_seq = st.ack_seq[cidx].wrapping_add(1);
        drop(st);

        if let Err(e) = self
            .ops
            .rtkit_send(IOMFB_ENDPOINT, IomfbRtkitMsg::encode_msg(ctx, len, offset))
        {
            // Nothing reached firmware: unwind the frame pushed above.
            let _ = self.state.lock().channels[cidx].pop();
            return Err(e);
        }

        let mut remaining = msecs_to_jiffies(timeout_ms);
        let mut st = self.state.lock();
        while st.ack_seq[cidx] != expected_seq {
            if self.crashed.load(Ordering::Acquire) || st.shmem_cpu.is_null() {
                return Err(ENODEV);
            }
            if remaining == 0 {
                // The frame stays on the call stack and firmware may still
                // answer it later: mark offline + crashed and escalate to
                // engine Dead(RpcTimeout) escalation.
                st.offline = true;
                self.crashed.store(true, Ordering::Release);
                drop(st);
                pr_err!(
                    "appledrm: engine {} IOMFB call {} was not answered within {} ms; escalating to engine failure\n",
                    self.ops.engine_id().0,
                    name,
                    timeout_ms
                );
                self.ops.on_rpc_timeout();
                return Err(ETIMEDOUT);
            }
            remaining = self.ack_wq.wait_timeout(&mut st, remaining);
        }
        read(st.last_ack_buf[cidx].get(..resp_len).ok_or(EPROTO)?)
    }

    /// Performs a BICS call with a typed request and response.
    fn call_bics<Req: WireWrite, Resp: WireRead>(
        &self,
        _txn: &TxnGuard<'_>,
        tag: &[u8; 4],
        name: &'static str,
        req: &Req,
    ) -> Result<Resp> {
        let in_len = core::mem::size_of::<Req>();
        // SAFETY: `Req: WireWrite` guarantees all bytes are initialized wire data.
        let in_bytes =
            unsafe { core::slice::from_raw_parts((req as *const Req).cast::<u8>(), in_len) };
        self.call_raw_txn_held::<Resp>(BICS_RPC_TIMEOUT_MS, false, tag, name, in_bytes)
    }

    /// Performs a BICS call that copies its response directly into `out_buf`
    /// (avoids placing large replies such as `A492`'s `0x1004`-byte output on
    /// the kernel stack).
    fn call_bics_into(
        &self,
        _txn: &TxnGuard<'_>,
        tag: &[u8; 4],
        name: &'static str,
        in_bytes: &[u8],
        out_buf: &mut [u8],
    ) -> Result<()> {
        let resp_len = out_buf.len();
        self.call_raw(
            BICS_RPC_TIMEOUT_MS,
            false,
            tag,
            name,
            in_bytes,
            resp_len,
            |resp| {
                out_buf.copy_from_slice(resp);
                Ok(())
            },
        )
    }

    /// Runs the standard IOMFB startup RPC sequence after `Initialized`.
    ///
    /// Inside `StartSignal`, firmware calls back `D121`/`D120` (`boot_1`), which
    /// executes `SetCreateDfb -> CreateDefaultFb -> SetupVideoLimits ->
    /// FlushSupportsPower -> LateInitSignal -> SetDisplayRefreshProperties ->
    /// UpdateNotifyClients` before `StartSignal` returns.
    pub(crate) fn run_startup(&self) -> Result<()> {
        let txn = self.txn.lock();
        let abi = self.cfg.iomfb_abi.table();
        if self.cfg.first_client_before_start {
            let _ = self.call_typed::<(), Le32>(
                &txn,
                false,
                abi.first_client_open,
                "IOMFB::first_client_open",
                &(),
            )?;
            let _ = self.call_typed::<(), Le32>(
                &txn,
                false,
                abi.start_signal,
                "IOMFB::start_signal",
                &(),
            )?;
        } else {
            let _ = self.call_typed::<(), Le32>(
                &txn,
                false,
                abi.start_signal,
                "IOMFB::start_signal",
                &(),
            )?;
            let _ = self.call_typed::<(), Le32>(
                &txn,
                false,
                abi.first_client_open,
                "IOMFB::first_client_open",
                &(),
            )?;
        }
        pr_info!("IOMFB run_startup complete!\n");
        Ok(())
    }

    /// Applies a display power state (`0` = off, `1` = on).
    pub(crate) fn set_power_state(&self, power_on: bool) -> Result<()> {
        let txn = self.txn.lock();
        self.set_power_state_locked(&txn, power_on)
    }

    fn set_power_state_locked(&self, txn: &TxnGuard<'_>, power_on: bool) -> Result<()> {
        let abi = self.cfg.iomfb_abi.table();
        let state_val = if power_on { 1u64 } else { 0u64 };
        let req = abi.power_state_req(state_val);
        let oob = power_on && self.cfg.power_on_policy.use_oob_channel;
        let _ = self.call_typed::<_, SetPowerStateResp>(
            txn,
            oob,
            abi.set_power_state,
            "IOMFB::set_power_state",
            &req,
        )?;
        let mut st = self.state.lock();
        st.power_state = state_val;
        if power_on {
            st.ever_powered_on = true;
        } else {
            st.active_mode = None;
            st.surfaces_cleared = false;
            st.active_surface_mask = 0;
            st.last_max_nits = 0;
        }
        Ok(())
    }

    /// Quiesces IOMFB prior to retained engine retirement and stops accepting
    /// calls, all within one transaction.
    pub(crate) fn prepare_retained_sleep(&self) -> Result<()> {
        drop(self.stop_bics_dma());
        let txn = self.txn.lock();
        let res = self.prepare_retained_sleep_locked(&txn);
        self.state.lock().offline = true;
        res
    }

    fn prepare_retained_sleep_locked(&self, txn: &TxnGuard<'_>) -> Result<()> {
        let abi = self.cfg.iomfb_abi.table();
        let (ever_used, need_power_off) = {
            let mut st = self.state.lock();
            let used = st.ever_powered_on;
            let pwr = st.power_state != 0 || st.cb.connected;
            st.ever_powered_on = false;
            st.active_mode = None;
            st.surfaces_cleared = false;
            st.active_surface_mask = 0;
            st.last_max_nits = 0;
            (used, pwr)
        };
        if ever_used || need_power_off {
            if ever_used && self.cfg.quiesce_device_before_retained_sleep {
                if let Some(tag) = abi.set_display_device {
                    let _ = self.call_typed::<Le32, Le32>(
                        txn,
                        false,
                        tag,
                        "IOMFB::set_display_device",
                        &Le32::new(1),
                    );
                }
            }
            if need_power_off {
                let _ = self.set_power_state_locked(txn, false);
            }
            // Brief settle between display-off and retained sleep RPC.
            fsleep(Delta::from_millis(50));
        }
        let req = [0u8, 0, 0xaa, 0xaa];
        self.call_typed::<[u8; 4], ()>(
            txn,
            false,
            abi.retained_dcp_power,
            "IOMFB::retained_dcp_power",
            &req,
        )
    }

    /// Programs a timing + color mode via `set_digital_out_mode`.
    pub(crate) fn set_mode(&self, sel: ModeSelection) -> Result<()> {
        let txn = self.txn.lock();
        if self.cfg.power_on_policy.firmware_restores_mode && self.state.lock().active_mode == Some(sel) {
            return Ok(());
        }
        let abi = self.cfg.iomfb_abi.table();
        if let Some(boot_color) = sel.bootstrap_color_mode_id {
            let boot_req = SetDigitalOutModeReq {
                color_mode_id: Le32::new(boot_color),
                timing_mode_id: Le32::new(sel.timing_mode_id),
            };
            let _ = self.call_typed::<SetDigitalOutModeReq, Le32>(
                &txn,
                false,
                abi.set_digital_out_mode,
                "IOMFB::set_digital_out_mode",
                &boot_req,
            )?;
        }

        let req = SetDigitalOutModeReq {
            color_mode_id: Le32::new(sel.color_mode_id),
            timing_mode_id: Le32::new(sel.timing_mode_id),
        };
        let _ = self.call_typed::<SetDigitalOutModeReq, Le32>(
            &txn,
            false,
            abi.set_digital_out_mode,
            "IOMFB::set_digital_out_mode",
            &req,
        )?;
        let mut st = self.state.lock();
        st.active_mode = Some(sel);
        // The new mode starts with a new presentation phase.
        st.cb.swaps.last_timestamp = 0;
        Ok(())
    }

    /// Uploads a 3x3 color transformation matrix (`IOMFB::set_matrix`).
    pub(crate) fn set_matrix(&self, req: &SetMatrixReq) -> Result<()> {
        let txn = self.txn.lock();
        let abi = self.cfg.iomfb_abi.table();
        let _ = self.call_typed::<SetMatrixReq, Le32>(
            &txn,
            false,
            abi.set_matrix,
            "IOMFB::set_matrix",
            req,
        )?;
        Ok(())
    }

    /// Returns the latest firmware `M3TimingParameters` `(lead_nclks, frame_period_nclks)`
    /// in 24 MHz ticks (zeros when firmware has not published active timing yet).
    pub(crate) fn timing_params(&self) -> (u64, u64) {
        let st = self.state.lock();
        st.effective_timing_nclks()
    }

    /// Returns the refresh range of the active mode if it is a built-in panel's
    /// variable refresh mode.
    pub(crate) fn active_refresh_range(&self) -> Option<RefreshIntervals> {
        self.state.lock().active_refresh_range()
    }

    /// Returns the firmware refresh range if any advertised timing mode uses it.
    pub(crate) fn advertised_refresh_range(&self) -> Option<RefreshIntervals> {
        let st = self.state.lock();
        let range = st.cb.refresh_intervals;
        st.cb
            .timing_modes
            .iter()
            .any(|m| range.matches_mode(m.period_nclks()))
            .then_some(range)
    }

    /// Submits a multi-plane atomic swap (`swap_start` + `swap_submit`) as one
    /// transaction, returning its `swap_id`. Firmware reports completion of
    /// that `swap_id` through [`EngineTransportBridge::on_swap_complete`].
    pub(crate) fn submit_swap(&self, sub: &SwapSubmission) -> Result<u32> {
        let mut txn = self.txn.lock();
        let res = self.submit_swap_locked(&mut txn, sub);
        // A persistent failure repeats at the frame rate: log only transitions.
        let was_failing = self.swap_failing.swap(res.is_err(), Ordering::Relaxed);
        match &res {
            Err(e) if !was_failing => pr_warn!(
                "appledrm: engine {} swaps are failing: {:?}\n",
                self.ops.engine_id().0,
                e
            ),
            Ok(_) if was_failing => pr_info!(
                "appledrm: engine {} swaps are working again\n",
                self.ops.engine_id().0
            ),
            _ => {}
        }
        res
    }

    fn submit_swap_locked(&self, txn: &mut TxnGuard<'_>, sub: &SwapSubmission) -> Result<u32> {
        let abi = self.cfg.iomfb_abi.table();
        let start_ticks = self.ops.cntvct_ticks();
        let start_req = SwapStartReqV26::default();
        // SAFETY: `SwapStartReqV26: WireWrite` is fully initialized.
        let start_bytes = unsafe {
            core::slice::from_raw_parts(
                (&start_req as *const SwapStartReqV26).cast::<u8>(),
                core::mem::size_of::<SwapStartReqV26>(),
            )
        };
        let start_resp: SwapStartRespV26 =
            self.call_raw_txn_held(RPC_TIMEOUT_MS, false, abi.swap_start, "IOMFB::swap_start", start_bytes)?;
        let (swap_id, start_ret) = (start_resp.swap_id.get(), start_resp.ret.get());
        if start_ret != 0 {
            if !self.swap_failing.load(Ordering::Relaxed) {
                pr_warn!("IOMFB swap_start returned {:#x}\n", start_ret);
            }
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
        let (first_swap, prev_surface_mask, timing, limit_changed) = {
            let st = self.state.lock();
            let lim_chg = sub.brightness_milli_nits.is_some()
                && sub.max_milli_nits != 0
                && st.last_max_nits != 0
                && st.last_max_nits != sub.max_milli_nits;
            let timing = st.swap_timing(self.ops.cntvct_ticks(), sub.vrr);
            (!st.surfaces_cleared, st.active_surface_mask, timing, lim_chg)
        };
        let disabled_mask = prev_surface_mask & !new_surface_mask;

        let wire_bytes = txn.populate_and_bytes(
            sub,
            self.cfg.backlight_model,
            swap_id,
            disabled_mask,
            first_swap,
            timing,
            limit_changed,
        );
        let submit_ticks = self.ops.cntvct_ticks();
        let submit_resp: SwapSubmitRespV26 =
            self.call_raw_txn_held(RPC_TIMEOUT_MS, false, abi.swap_submit, "IOMFB::swap_submit", wire_bytes)?;
        let ack_ticks = self.ops.cntvct_ticks();
        let submit_ret = submit_resp.ret.get();
        if submit_ret != 0 {
            if !self.swap_failing.load(Ordering::Relaxed) {
                pr_warn!("IOMFB swap_submit id={} returned {:#x}\n", swap_id, submit_ret);
            }
            return Err(EIO);
        }
        self.ops
            .on_swap_submitted(swap_id, start_ticks, submit_ticks, ack_ticks);

        // Firmware accepted the frame: only now does it become the scanout state.
        let mut st = self.state.lock();
        st.surfaces_cleared = true;
        st.active_surface_mask = new_surface_mask;
        if sub.brightness_milli_nits.is_some() && sub.max_milli_nits != 0 {
            st.last_max_nits = sub.max_milli_nits;
        }
        Ok(swap_id)
    }

    /// Waits on [`Self::ack_wq`] until firmware delivers `swap_complete` for
    /// `swap_id` (submitted under `txn`), the sink disconnects, or `timeout_ms`
    /// expires.
    fn wait_swap_complete_locked(
        &self,
        _txn: &TxnGuard<'_>,
        seq_before: u64,
        swap_id: u32,
        timeout_ms: u32,
    ) -> bool {
        let mut st = self.state.lock();
        let mut remaining = msecs_to_jiffies(timeout_ms);
        while !st.cb.swaps.has_completed(seq_before, swap_id) {
            if st.offline
                || !st.cb.connected
                || self.crashed.load(Ordering::Acquire)
                || st.shmem_cpu.is_null()
            {
                return false;
            }
            if remaining == 0 {
                pr_warn!(
                    "appledrm: engine {} timed out waiting for swap {} completion (last={})\n",
                    self.ops.engine_id().0,
                    swap_id,
                    st.cb.swaps.last_swap_id,
                );
                return false;
            }
            remaining = self.ack_wq.wait_timeout(&mut st, remaining);
        }
        true
    }

    /// Clears the scanout surfaces, waits for firmware to retire the previous
    /// scanout frame at VBI (`swap_complete`), aborts any remaining queued swaps
    /// and powers the display pipe off, as one transaction.
    pub(crate) fn blank(&self) {
        const CLEAR_SWAP_TIMEOUT_MS: u32 = 250;

        let mut txn = self.txn.lock();
        let (need_wait, seq_before) = {
            let st = self.state.lock();
            if st.offline
                || self.crashed.load(Ordering::Acquire)
                || (st.power_state == 0 && !st.cb.connected)
            {
                return;
            }
            (
                st.power_state != 0 && st.active_mode.is_some() && st.cb.connected,
                st.cb.swaps.completed_seq,
            )
        };
        if let Ok(clear_swap_id) = self.submit_swap_locked(
            &mut txn,
            &SwapSubmission {
                clear: true,
                ..Default::default()
            },
        ) {
            if need_wait {
                let _ = self.wait_swap_complete_locked(
                    &txn,
                    seq_before,
                    clear_swap_id,
                    CLEAR_SWAP_TIMEOUT_MS,
                );
            }
        }
        if self.cfg.abort_swaps_on_blank {
            if let Some(tag) = self.cfg.iomfb_abi.table().abort_swaps {
                let req = AbortSwapsReqV26::default();
                let _ = self.call_typed::<AbortSwapsReqV26, Le32>(
                    &txn,
                    false,
                    tag,
                    "IOMFB::abort_swaps_dcp",
                    &req,
                );
            }
        }
        let _ = self.set_power_state_locked(&txn, false);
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

    // =====================================================================
    // Data-driven BICS IOMFB RPCs (`A491`, `A492`, `A494`, `A495`, `A497`,
    // `A498`, `A500`) — active only when dynamically confirmed by firmware.
    // =====================================================================

    /// Probes IOMFB firmware at startup to determine whether this panel
    /// supports OLED burn-in compensation (BICS) by querying the BICS history
    /// block (`14`) DMA size via `A498`.
    pub(crate) fn probe_bics_support(&self) -> bool {
        if self.bics_supported.load(Ordering::Acquire) {
            return true;
        }
        let Some(tags) = self.cfg.iomfb_abi.table().bics else {
            return false;
        };
        if self.cfg.num_dptx_ports > 0 {
            return false;
        }
        let mut req = [0u8; 0x10];
        req[0..8].copy_from_slice(&1u64.to_le_bytes());
        req[8..12].copy_from_slice(&14u32.to_le_bytes());
        req[12..16].copy_from_slice(&[0, 0xaa, 0xaa, 0xaa]);
        let txn = self.txn.lock();
        let supported = matches!(
            self.call_bics::<_, Le64>(&txn, tags.query_dma_size, "IOMFB::bics_probe", &req),
            Ok(resp) if resp.get() > 0
        );
        if supported {
            self.bics_supported.store(true, Ordering::Release);
        }
        supported
    }

    fn bics_tags(&self) -> Result<crate::hw::BicsRpcTags> {
        if !self.bics_supported.load(Ordering::Acquire) {
            return Err(EOPNOTSUPP);
        }
        self.cfg.iomfb_abi.table().bics.ok_or(EOPNOTSUPP)
    }

    /// Sets an optional fallback coverglass serial for `D400("DORPcoverglass-serial-number")`
    /// when not supplied by device tree.
    pub(crate) fn bics_set_coverglass_serial(&self, serial: &[u8]) -> Result<()> {
        if serial.len() > 64 {
            return Err(EINVAL);
        }
        let mut v = KVec::with_capacity(serial.len(), GFP_KERNEL)?;
        v.extend_from_slice(serial, GFP_KERNEL)?;
        self.state.lock().cb.coverglass_serial = v;
        Ok(())
    }

    /// Executes `A500` (`set_parameter_dcp`, e.g. `0x1b` session lock or `0x05` `update_bic`).
    pub(crate) fn bics_command(&self, cmd: u32, args: &[u64]) -> Result<u32> {
        let tags = self.bics_tags()?;
        if args.len() > 4 {
            return Err(EINVAL);
        }
        let mut req = [0xaa_u8; 0x28];
        req[0..4].copy_from_slice(&cmd.to_le_bytes());
        for (i, &arg) in args.iter().enumerate() {
            let off = 4 + i * 8;
            req[off..off + 8].copy_from_slice(&arg.to_le_bytes());
        }
        req[0x24..0x28].copy_from_slice(&(args.len() as u32).to_le_bytes());

        let txn = self.txn.lock();
        let resp: Le32 =
            self.call_bics(&txn, tags.set_parameter, "IOMFB::bics_command", &req)?;
        Ok(resp.get())
    }

    /// Executes a single `A491` (`set_block`) or `A494` (`read_tbics`) `0x106c`-byte packet.
    fn bics_xfer_block_pkt(
        &self,
        tag: &'static [u8; 4],
        name: &'static str,
        block_id: u32,
        sub: u32,
        params: &[u64],
        inline_data: &[u8],
        dma: Option<(u64, u32)>,
    ) -> Result<u32> {
        if params.len() > 8 || inline_data.len() > 0x1000 {
            return Err(EINVAL);
        }
        let mut pkt = KVec::with_capacity(0x106c, GFP_KERNEL)?;
        pkt.resize(0x106c, 0u8, GFP_KERNEL)?;

        pkt[0x00..0x08].copy_from_slice(&1u64.to_le_bytes());
        pkt[0x08..0x0c].copy_from_slice(&block_id.to_le_bytes());
        pkt[0x0c..0x10].copy_from_slice(&sub.to_le_bytes());
        for (i, &p) in params.iter().enumerate() {
            let off = 0x10 + i * 8;
            pkt[off..off + 8].copy_from_slice(&p.to_le_bytes());
        }
        pkt[0x50..0x54].copy_from_slice(&(params.len() as u32).to_le_bytes());
        if !inline_data.is_empty() {
            pkt[0x54..0x54 + inline_data.len()].copy_from_slice(inline_data);
        }
        pkt[0x1054..0x105c].copy_from_slice(&(inline_data.len() as u64).to_le_bytes());
        if let Some((dva, dma_size)) = dma {
            pkt[0x105c..0x1060].copy_from_slice(&(dva as u32).to_le_bytes());
            pkt[0x1060..0x1064].copy_from_slice(&((dva >> 32) as u32).to_le_bytes());
            pkt[0x1064..0x1068].copy_from_slice(&dma_size.to_le_bytes());
            pkt[0x1068..0x106c].copy_from_slice(&1u32.to_le_bytes());
        }

        let mut out = [0u8; 4];
        let txn = self.txn.lock();
        self.call_bics_into(&txn, tag, name, &pkt, &mut out)?;
        Ok(u32::from_le_bytes(out))
    }

    /// Starts a BICS call that needs a DMA buffer. The buffer has to be freed
    /// or abandoned before the returned guard is dropped.
    fn bics_dma_begin(&self) -> Result<kernel::sync::MutexGuard<'_, BicsDma>> {
        let mut dma = self.bics_dma.lock();
        if !dma.available || self.crashed.load(Ordering::Acquire) {
            return Err(ENODEV);
        }
        dma.abandoned.reserve(1, GFP_KERNEL)?;
        Ok(dma)
    }

    /// Uploads a single `A491` block with optional inline data and optional DMA payload.
    pub(crate) fn bics_upload_block(
        &self,
        block_id: u32,
        sub: u32,
        params: &[u64],
        inline_data: &[u8],
        dma_data: Option<&[u8]>,
    ) -> Result<u32> {
        let tags = self.bics_tags()?;
        const NAME: &str = "IOMFB::bics_set_block";
        let Some(bytes) = dma_data else {
            return self.bics_xfer_block_pkt(
                tags.set_block,
                NAME,
                block_id,
                sub,
                params,
                inline_data,
                None,
            );
        };
        let mapped = (bytes.len() as u64)
            .checked_next_multiple_of(IOMMU_PAGE_SIZE)
            .ok_or(EINVAL)?;
        if mapped == 0 || mapped > MAX_ALLOC_BUFFER_SIZE {
            return Err(EINVAL);
        }
        let mut dma = self.bics_dma_begin()?;
        let buf = DcpBuffer::alloc(self.ops.clone(), mapped)?;
        // SAFETY: `buf.cpu_ptr()` is valid for `mapped >= bytes.len()` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.cpu_ptr(), bytes.len());
        }
        let res = self.bics_xfer_block_pkt(
            tags.set_block,
            NAME,
            block_id,
            sub,
            params,
            inline_data,
            Some((buf.dva(), bytes.len() as u32)),
        );
        let (status, _buf) = dma.finish(block_id, buf, res)?;
        Ok(status)
    }

    /// Uploads a TBICS block (`136` = `tbics_history`, `137` = `tbics_gain_map`)
    /// via `A491` with `tbics_desc(dir=0)` and DMA tail.
    pub(crate) fn bics_upload_tbics(&self, block_id: u32, data: &[u8]) -> Result<u32> {
        let mut desc = [0u8; 0x14];
        desc[0..4].copy_from_slice(&1u32.to_le_bytes());
        desc[4] = 0; // dir = 0 (upload)
        desc[5..8].fill(0xaa);
        desc[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        self.bics_upload_block(block_id, 0, &[], &desc, Some(data))
    }

    /// Uploads one `0xfbc`-byte inline chunk of a chunked BICS stream (`A491`,
    /// e.g. `history` blk `14` or `bic` blk `13`).
    pub(crate) fn bics_upload_chunk(
        &self,
        block_id: u32,
        sub: u32,
        chunk_idx: u64,
        scale_x: u64,
        scale_y: u64,
        total_nwords: u32,
        chunk_data: &[u8],
    ) -> Result<u32> {
        if chunk_data.len() > 4000 {
            return Err(EINVAL);
        }
        let mut inline = KVec::with_capacity(0xfbc, GFP_KERNEL)?;
        inline.resize(0xfbc, 0u8, GFP_KERNEL)?;
        inline[0x08..0x0c].copy_from_slice(&total_nwords.to_le_bytes());
        inline[0x1c..0x1c + chunk_data.len()].copy_from_slice(chunk_data);
        let params = [chunk_idx, scale_x, scale_y, 0];
        self.bics_upload_block(block_id, sub, &params, &inline, None)
    }

    /// Reads a TBICS block (`136` = `tbics_history`, `137` = `tbics_gain_map`)
    /// synchronously via `A494` (`dir=1`) + DMA tail.
    pub(crate) fn bics_read_tbics(&self, block_id: u32, out: &mut [u8]) -> Result<u32> {
        let tags = self.bics_tags()?;
        let mapped = (out.len() as u64)
            .checked_next_multiple_of(IOMMU_PAGE_SIZE)
            .ok_or(EINVAL)?;
        if mapped == 0 || mapped > MAX_ALLOC_BUFFER_SIZE {
            return Err(EINVAL);
        }
        let mut dma = self.bics_dma_begin()?;
        let buf = DcpBuffer::alloc(self.ops.clone(), mapped)?;
        // SAFETY: zero newly allocated DMA buffer before firmware writes into it.
        unsafe {
            core::ptr::write_bytes(buf.cpu_ptr(), 0, buf.mapped_size() as usize);
        }

        let mut desc = [0u8; 0x14];
        desc[0..4].copy_from_slice(&1u32.to_le_bytes());
        desc[4] = 1; // dir = 1 (read-back)
        desc[5..8].fill(0xaa);
        desc[8..12].copy_from_slice(&(out.len() as u32).to_le_bytes());

        let res = self.bics_xfer_block_pkt(
            tags.read_tbics,
            "IOMFB::bics_read_tbics",
            block_id,
            0,
            &[],
            &desc,
            Some((buf.dva(), out.len() as u32)),
        );
        let (status, buf) = dma.finish(block_id, buf, res)?;
        if status == 0 {
            // SAFETY: `buf.cpu_ptr()` is valid for `mapped >= out.len()` bytes.
            unsafe {
                core::ptr::copy_nonoverlapping(buf.cpu_ptr(), out.as_mut_ptr(), out.len());
            }
        }
        Ok(status)
    }

    /// Queries exact byte size for a large-block async DMA read (`A498`).
    pub(crate) fn bics_query_dma_size(&self, block_id: u32) -> Result<u64> {
        let tags = self.bics_tags()?;
        let mut req = [0u8; 0x10];
        req[0..8].copy_from_slice(&1u64.to_le_bytes());
        req[8..12].copy_from_slice(&block_id.to_le_bytes());
        req[12..16].copy_from_slice(&[0, 0xaa, 0xaa, 0xaa]);
        let txn = self.txn.lock();
        let resp: Le64 =
            self.call_bics(&txn, tags.query_dma_size, "IOMFB::bics_a498", &req)?;
        Ok(resp.get())
    }

    fn bics_poll_dma_status(&self, tags: crate::hw::BicsRpcTags, block_id: u32) -> Result<u32> {
        let mut req = [0u8; 0x0c];
        req[0..8].copy_from_slice(&1u64.to_le_bytes());
        req[8..12].copy_from_slice(&block_id.to_le_bytes());
        let txn = self.txn.lock();
        let resp: Le32 =
            self.call_bics(&txn, tags.poll_dma_read, "IOMFB::bics_a497", &req)?;
        Ok(resp.get())
    }

    /// Performs a full large-block async DMA read (`A498` -> `A497` -> allocate
    /// DMA buffer -> `A495` -> poll `A497` + `D453`), returning a copy
    /// of the block.
    ///
    /// The copy lets the DMA buffer be freed here, under `bics_dma`. The caller
    /// passes the data on to userspace, which may block for any length of time.
    pub(crate) fn bics_read_dma(&self, block_id: u32) -> Result<KVVec<u8>> {
        let tags = self.bics_tags()?;
        let exact_size = self.bics_query_dma_size(block_id)?;
        if exact_size == 0 || exact_size > MAX_ALLOC_BUFFER_SIZE {
            return Err(EINVAL);
        }
        let mapped_size = exact_size
            .checked_next_multiple_of(IOMMU_PAGE_SIZE)
            .ok_or(EINVAL)?;

        let mut dma = self.bics_dma_begin()?;

        // Ensure DMA engine for this block is idle before starting.
        let mut dma_idle = false;
        for _ in 0..1500 {
            if kernel::current!().signal_pending() {
                return Err(EINTR);
            }
            if self.bics_abort.load(Ordering::Acquire) {
                return Err(ENODEV);
            }
            let st = self.bics_poll_dma_status(tags, block_id)?;
            if st == 0 {
                dma_idle = true;
                break;
            }
            if st != 5 {
                return Err(EIO);
            }
            fsleep(Delta::from_millis(20));
        }
        if !dma_idle {
            return Err(ETIMEDOUT);
        }
        // No transfer of this block is running any more.
        dma.abandoned.retain(|(id, _)| *id != block_id);

        let mut data = KVVec::with_capacity(exact_size as usize, GFP_KERNEL)?;
        let buf = DcpBuffer::alloc(self.ops.clone(), mapped_size)?;
        let dva = buf.dva();

        let mut start_req = [0u8; 0x18];
        start_req[0..8].copy_from_slice(&1u64.to_le_bytes());
        start_req[8..12].copy_from_slice(&block_id.to_le_bytes());
        start_req[12..20].copy_from_slice(&dva.to_le_bytes());
        start_req[20..24].copy_from_slice(&(mapped_size as u32).to_le_bytes());

        let start_res = {
            let txn = self.txn.lock();
            self.call_bics::<_, Le32>(
                &txn,
                tags.start_dma_read,
                "IOMFB::bics_a495",
                &start_req,
            )
        };
        let (start_resp, buf) = dma.finish(block_id, buf, start_res)?;
        let start_status = start_resp.get();
        if start_status != 0 {
            pr_warn!(
                "appledrm: engine {} BICS A495(blk={}) failed: {:#x}\n",
                self.ops.engine_id().0,
                block_id,
                start_status
            );
            return Err(EIO);
        }

        // Firmware now writes to `buf` until it reports completion.
        let res = self.bics_wait_dma_read(tags, block_id);
        let ((), buf) = dma.finish(block_id, buf, res)?;
        // SAFETY: `buf` is valid for `mapped_size >= exact_size` bytes and
        // firmware has finished writing to it.
        let src = unsafe { core::slice::from_raw_parts(buf.cpu_ptr(), exact_size as usize) };
        data.extend_from_slice(src, GFP_KERNEL)?;
        Ok(data)
    }

    /// Polls `A497` until the transfer started by `A495` has finished (`D453`
    /// arrives inline on the final poll).
    fn bics_wait_dma_read(&self, tags: crate::hw::BicsRpcTags, block_id: u32) -> Result<()> {
        for _ in 0..1500 {
            if kernel::current!().signal_pending() {
                return Err(EINTR);
            }
            if self.bics_abort.load(Ordering::Acquire) {
                return Err(ENODEV);
            }
            let st = self.bics_poll_dma_status(tags, block_id)?;
            if st == 0 {
                return Ok(());
            }
            if st != 5 {
                pr_warn!(
                    "appledrm: engine {} BICS A497(blk={}) error: {:#x}\n",
                    self.ops.engine_id().0,
                    block_id,
                    st
                );
                return Err(EIO);
            }
            fsleep(Delta::from_millis(20));
        }
        Err(ETIMEDOUT)
    }

    /// Executes a single `A492` (`get_block`) RPC, returning `(status, copied_len)`.
    pub(crate) fn bics_get_block(
        &self,
        block_id: u32,
        sub: u32,
        params: &[u64],
        req_len: usize,
        out: &mut [u8],
    ) -> Result<(u32, usize)> {
        let tags = self.bics_tags()?;
        if params.len() > 8 || req_len > 0x1000 {
            return Err(EINVAL);
        }
        let mut req = [0xaa_u8; 0x5c];
        req[0x00..0x08].copy_from_slice(&1u64.to_le_bytes());
        req[0x08..0x0c].copy_from_slice(&block_id.to_le_bytes());
        req[0x0c..0x10].copy_from_slice(&sub.to_le_bytes());
        for (i, &p) in params.iter().enumerate() {
            let off = 0x10 + i * 8;
            req[off..off + 8].copy_from_slice(&p.to_le_bytes());
        }
        req[0x50..0x54].copy_from_slice(&(params.len() as u32).to_le_bytes());
        req[0x54..0x5c].copy_from_slice(&(req_len as u64).to_le_bytes());

        let mut reply = KVec::with_capacity(0x1004, GFP_KERNEL)?;
        reply.resize(0x1004, 0u8, GFP_KERNEL)?;
        {
            let txn = self.txn.lock();
            self.call_bics_into(&txn, tags.get_block, "IOMFB::bics_a492", &req, &mut reply)?;
        }
        let status = u32::from_le_bytes([reply[0x1000], reply[0x1001], reply[0x1002], reply[0x1003]]);
        let copy_len = req_len.min(out.len());
        if copy_len > 0 {
            out[..copy_len].copy_from_slice(&reply[..copy_len]);
        }
        Ok((status, copy_len))
    }

    /// Runs the full `A492` `fetch_machine` state machine (e.g. `save_bic` on
    /// `block_id=13`): retries while `status == 5` (busy), handles `pending == 1`
    /// handoff + `xfer_id`, and reads all `idx = 0..ceil(nwords/1000)-1` chunks.
    pub(crate) fn bics_fetch_machine(
        &self,
        block_id: u32,
        sub: u32,
        params: &[u64],
        req_len: usize,
    ) -> Result<(u32, KVec<u8>)> {
        let req_len = if req_len == 0 { 0xfbc } else { req_len };
        if req_len <= 0x1c || req_len > 0x1000 {
            return Err(EINVAL);
        }
        let max_chunk_data = req_len - 0x1c;
        let mut p = [0u64; 5];
        for i in 0..params.len().min(5) {
            p[i] = params[i];
        }
        let idx_flags = p[0] & !0x00ff_ffffu64;

        let mut chunk = KVec::with_capacity(req_len, GFP_KERNEL)?;
        chunk.resize(req_len, 0u8, GFP_KERNEL)?;

        // Phase 1: kickoff / busy-poll until pending == 1 or immediate data.
        let mut xfer_id = p[3];
        let mut initiated = false;
        for _ in 0..60 {
            if kernel::current!().signal_pending() {
                return Err(EINTR);
            }
            let (st, _) = self.bics_get_block(block_id, sub, &p, req_len, &mut chunk)?;
            if st == 5 {
                fsleep(Delta::from_millis(1000));
                continue;
            }
            if st != 0 {
                return Ok((st, KVec::new()));
            }
            let pending = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            xfer_id = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]) as u64;
            if pending != 0 {
                initiated = true;
                fsleep(Delta::from_millis(1000));
                break;
            }
            initiated = true;
            break;
        }
        if !initiated {
            return Err(ETIMEDOUT);
        }

        // Phase 2: chunked read idx = 0..total_chunks.
        let mut out = KVec::new();
        let mut total_bytes: usize = 0;
        let mut total_chunks: u64 = 1;
        let mut idx: u64 = 0;

        while idx < total_chunks {
            p[0] = idx_flags | idx;
            p[3] = xfer_id;

            let mut got_chunk = false;
            for _ in 0..60 {
                if kernel::current!().signal_pending() {
                    return Err(EINTR);
                }
                let (st, _) = self.bics_get_block(block_id, sub, &p, req_len, &mut chunk)?;
                if st == 5 {
                    fsleep(Delta::from_millis(1000));
                    continue;
                }
                if st != 0 {
                    return Ok((st, KVec::new()));
                }
                let pending = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                if pending != 0 {
                    fsleep(Delta::from_millis(1000));
                    continue;
                }
                got_chunk = true;
                break;
            }
            if !got_chunk {
                return Err(ETIMEDOUT);
            }

            if idx == 0 {
                let nwords = u32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]) as usize;
                total_bytes = nwords.checked_mul(4).ok_or(EINVAL)?;
                if total_bytes == 0 || total_bytes > 16 * 1024 * 1024 {
                    return Err(EINVAL);
                }
                out.reserve(total_bytes, GFP_KERNEL)?;
                total_chunks = total_bytes.div_ceil(max_chunk_data) as u64;
            }

            let rem = total_bytes.saturating_sub(out.len());
            let take = rem.min(max_chunk_data);
            if take > 0 {
                out.extend_from_slice(&chunk[0x1c..0x1c + take], GFP_KERNEL)?;
            }
            idx += 1;
        }

        Ok((0, out))
    }
}

#[pinned_drop]
impl PinnedDrop for IomfbCore {
    fn drop(self: Pin<&mut Self>) {
        let mut st = self.state.lock();
        // Unmap any active PIODMA mappings before freeing coherent DMA buffers.
        st.cb.mem.clear();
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
    host.deferred_cb = Some((DeferredCbKind::Boot1, KVec::new()));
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
                host.vrr_caps_changed = true;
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
    _raw_out: &mut [u8],
) -> Result<CallbackAction> {
    let mut input = KVec::with_capacity(raw_in.len(), GFP_KERNEL)?;
    input.extend_from_slice(raw_in, GFP_KERNEL)?;
    host.deferred_cb = Some((DeferredCbKind::AllocateBuffer, input));
    Ok(CallbackAction::DeferAck)
}

fn cb_bics_dma_complete(
    host: &mut CbHost<'_>,
    _tag: u16,
    _raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    if raw_out.len() >= 4 {
        raw_out[..4].copy_from_slice(&0x0000_000eu32.to_le_bytes());
    }
    host.notify_wq = true;
    Ok(CallbackAction::AckNow)
}

fn cb_sr_get_property_data(
    host: &mut CbHost<'_>,
    _tag: u16,
    raw_in: &[u8],
    raw_out: &mut [u8],
) -> Result<CallbackAction> {
    // Wire layout (`0x4c` in -> `0xc04` out):
    //   in:  u32 obj ('VORP'/'DORP'), char key[0x40], u64 max_len
    //   out: u8 data[0xc00], u32 actual_len
    let mut actual_len = 0usize;
    if raw_in.len() >= 0x4c && raw_out.len() >= 4 {
        let key_field = &raw_in[0x04..0x44];
        let key_end = key_field
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(key_field.len());
        let key = core::str::from_utf8(&key_field[..key_end]).unwrap_or("");
        let req_max = u64::from_le_bytes([
            raw_in[0x44],
            raw_in[0x45],
            raw_in[0x46],
            raw_in[0x47],
            raw_in[0x48],
            raw_in[0x49],
            raw_in[0x4a],
            raw_in[0x4b],
        ]);
        let cap = (raw_out.len() - 4).min(usize::try_from(req_max).unwrap_or(usize::MAX));
        if !key.is_empty() && cap > 0 {
            if let Ok(len) = host.ops.read_dt_prop(key, &mut raw_out[..cap]) {
                actual_len = len;
            } else if key == "coverglass-serial-number" {
                if let Ok(len) = host
                    .ops
                    .read_dt_prop("apple,coverglass-serial", &mut raw_out[..cap])
                {
                    actual_len = len;
                } else if !host.st.coverglass_serial.is_empty() {
                    let len = host.st.coverglass_serial.len().min(cap);
                    raw_out[..len].copy_from_slice(&host.st.coverglass_serial[..len]);
                    actual_len = len;
                }
            }
        }
        let len_off = raw_out.len() - 4;
        raw_out[len_off..].copy_from_slice(&(actual_len as u32).to_le_bytes());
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
    let mut ok = false;
    if raw_in.len() >= 4 {
        let id = u32::from_le_bytes([raw_in[0], raw_in[1], raw_in[2], raw_in[3]]);
        if let Ok(buf) = host.st.mem.take(id) {
            host.deferred_drop = Some(buf);
            ok = true;
        }
    }
    if raw_out.len() >= 4 {
        let reply: u32 = if ok { 0x0003_0e01 } else { 0 };
        raw_out[..4].copy_from_slice(&reply.to_le_bytes());
    } else if let Some(b) = raw_out.first_mut() {
        *b = u8::from(ok);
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
    let (id, iova) = host.st.mem.map_piodma(req.buffer.get())?;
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
    if raw_in.len() < core::mem::size_of::<UnmapPiodmaReqV26>() {
        return Err(EINVAL);
    }
    let req = UnmapPiodmaReqV26::read_from_slice(
        &raw_in[..core::mem::size_of::<UnmapPiodmaReqV26>()],
    )?;
    host.st
        .mem
        .unmap_piodma(req.buffer.get(), req.dva.get())?;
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

fn apply_property_dict(host: &mut CbHost<'_>, key_field: &[u8], dict_bytes: &[u8]) {
    let key_nul = key_field.iter().position(|&b| b == 0).unwrap_or(key_field.len());
    let key = &key_field[..key_nul];
    if key == b"IOMFBDisplayRefresh" {
        if let Some(intervals) = parse_refresh_intervals(dict_bytes) {
            host.vrr_caps_changed |= host.st.refresh_intervals != intervals;
            host.st.refresh_intervals = intervals;
            host.timing_changed = true;
        }
    } else if key == b"M3TimingParameters" {
        if let Some(m3) = parse_m3_timing_params(dict_bytes) {
            host.st.m3_timing = m3;
            host.timing_changed = true;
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
        host.notify_wq = true;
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
        raw_cb(400, "IOMFB_AP::sr_get_property_data", cb_sr_get_property_data),
        raw_cb(401, "IOMFB_AP::get_uint_prop", cb_get_uint_prop),
        const_cb_nop(406, "IOMFB_AP::set_fx_prop"),
        raw_cb(408, "IOMFB_AP::get_frequency", cb_get_frequency),
        raw_cb(411, "IOMFB_AP::map_reg", cb_map_reg),
        raw_cb(413, "IOMFB_AP::sr_set_property_dict", cb_sr_set_property_dict),
        const_cb_true(414, "IOMFB_AP::sr_set_property_int"),
        const_cb_true(415, "IOMFB_AP::sr_set_property_bool"),
        raw_cb(451, "IOMFB_AP::allocate_buffer", cb_allocate_buffer),
        raw_cb(453, "IOMFB_AP::bics_dma_complete", cb_bics_dma_complete),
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
        raw_cb(400, "IOMFB_AP::sr_get_property_data", cb_sr_get_property_data),
        raw_cb(401, "IOMFB_AP::get_uint_prop", cb_get_uint_prop),
        const_cb_nop(405, "IOMFB_AP::unk_405"),
        const_cb_nop(406, "IOMFB_AP::set_fx_prop"),
        raw_cb(408, "IOMFB_AP::get_frequency", cb_get_frequency),
        raw_cb(413, "IOMFB_AP::sr_set_property_dict", cb_sr_set_property_dict),
        const_cb_true(414, "IOMFB_AP::sr_set_property_int"),
        const_cb_true(415, "IOMFB_AP::sr_set_property_bool"),
        raw_cb(451, "IOMFB_AP::allocate_buffer", cb_allocate_buffer),
        raw_cb(453, "IOMFB_AP::bics_dma_complete", cb_bics_dma_complete),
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
