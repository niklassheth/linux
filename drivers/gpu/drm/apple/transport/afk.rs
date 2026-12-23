// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Rust AFK / EPIC ringbuffer endpoint transport built directly on
//! `kernel::soc::apple::afk`.
//!
//! Supports M4/M5 compact fragmented EPIC framing (including compact
//! service-start `0x12`, wraparound dummy queue entries, synchronous
//! `EpicServiceCall` RPCs, inbound AP-call reply framing, and retained
//! idle/resume control handshakes).

use core::mem::size_of;
use core::ptr;
use core::sync::atomic::{fence, AtomicU32, Ordering};

use kernel::prelude::*;
use kernel::soc::apple::afk::{
    CompactEpicDesc, CompactEpicSubHdr, CompactFragmentState, EpicCategory, EpicServiceCall,
    EpicSubtype, FragmentProgress, Le16, Le32, LegacyEpicCmd, LegacyEpicHdr, LegacyEpicSubHdr,
    QeHeader, RbepMessage, RbepOpcode, RingLayout, COMPACT_FRAGMENT_SIZE, EPIC_SERVICE_CALL_MAGIC,
    MAX_CHANNELS, QE_MAGIC_POI,
};
use kernel::sync::{Arc, CondVar, Mutex};
use kernel::time::msecs_to_jiffies;

use crate::engine::os_parser::parse_epic_announce;
use crate::engine::EngineTransportBridge;

/// Maximum coherent AFK ring DMA buffer size accepted from firmware (1 MiB).
pub(crate) const AFK_MAX_RING_BYTES: usize = 1024 * 1024;

/// Compact interface-0 transport control opcodes.
const CTRL_IDLE_REQ: u32 = 2;
const CTRL_IDLE_ACK: u8 = 3;
const CTRL_RESUME_REQ: u32 = 4;
const CTRL_RESUME_ACK: u8 = 5;

/// Bounded timeouts for AFK transport handshakes and RPCs.
const AFK_HANDSHAKE_TIMEOUT_MS: u32 = 1000;
const AFK_RPC_TIMEOUT_MS: u32 = 5000;
const AFK_TX_SPACE_TIMEOUT_MS: u32 = 400;
const AFK_TX_DRAIN_TIMEOUT_MS: u32 = 500;

/// Descriptor for a DMA-coherent ring buffer backing one AFK endpoint.
pub(crate) struct AfkRingBuffer {
    /// CPU virtual pointer (coherent DMA allocation).
    pub(crate) cpu_ptr: *mut u8,
    /// Device IOVA visible to DCP via `dcp_dart`.
    pub(crate) iova: u64,
    /// Allocation size in bytes.
    pub(crate) size: usize,
    /// Opaque host release cookie (device pointer for `dma_free_coherent`).
    pub(crate) dev_raw: *mut core::ffi::c_void,
}

// SAFETY: `AfkRingBuffer` is only accessed under the endpoint's synchronized
// ring mutex and freed once on reset/Drop.
unsafe impl Send for AfkRingBuffer {}
unsafe impl Sync for AfkRingBuffer {}

impl AfkRingBuffer {
    /// Reads a volatile `u32` at byte offset `off` inside the ring buffer.
    #[inline]
    pub(crate) fn read_u32(&self, off: usize) -> Result<u32> {
        let end = off.checked_add(4).ok_or(EINVAL)?;
        if end > self.size {
            return Err(EINVAL);
        }
        // SAFETY: bounds checked above against coherent DMA buffer size.
        Ok(unsafe { ptr::read_volatile(self.cpu_ptr.add(off).cast::<u32>()) })
    }

    /// Writes a volatile `u32` at byte offset `off` inside the ring buffer.
    #[inline]
    pub(crate) fn write_u32(&self, off: usize, val: u32) -> Result<()> {
        let end = off.checked_add(4).ok_or(EINVAL)?;
        if end > self.size {
            return Err(EINVAL);
        }
        // SAFETY: bounds checked above against coherent DMA buffer size.
        unsafe { ptr::write_volatile(self.cpu_ptr.add(off).cast::<u32>(), val) };
        Ok(())
    }

    /// Copies contiguous bytes out of the ring data region starting at `ring_off`.
    pub(crate) fn read_linear(
        &self,
        layout: &RingLayout,
        ring_off: usize,
        dst: &mut [u8],
    ) -> Result<()> {
        let end = ring_off.checked_add(dst.len()).ok_or(EMSGSIZE)?;
        if end > layout.data_size || layout.data_offset + layout.data_size > self.size {
            return Err(EMSGSIZE);
        }
        // SAFETY: bounds checked above.
        unsafe {
            ptr::copy_nonoverlapping(
                self.cpu_ptr.add(layout.data_offset + ring_off),
                dst.as_mut_ptr(),
                dst.len(),
            );
        }
        Ok(())
    }

    /// Copies contiguous bytes into the ring data region starting at `ring_off`.
    pub(crate) fn write_linear(
        &self,
        layout: &RingLayout,
        ring_off: usize,
        src: &[u8],
    ) -> Result<()> {
        let end = ring_off.checked_add(src.len()).ok_or(EMSGSIZE)?;
        if end > layout.data_size || layout.data_offset + layout.data_size > self.size {
            return Err(EMSGSIZE);
        }
        // SAFETY: bounds checked above.
        unsafe {
            ptr::copy_nonoverlapping(
                src.as_ptr(),
                self.cpu_ptr.add(layout.data_offset + ring_off),
                src.len(),
            );
        }
        Ok(())
    }
}

/// Decoded service announcement metadata received over AFK/EPIC.
#[derive(Clone, Debug)]
pub(crate) struct AnnouncedService {
    /// Logical EPIC channel (legacy) or compact interface ID.
    pub(crate) channel: u32,
    /// Unit index (e.g. DPTX port 0/1; `-1` if none).
    pub(crate) unit: i64,
    /// Service name bytes (ASCII, NUL-trimmed).
    pub(crate) name: [u8; 64],
    /// Length of valid bytes in `name`.
    pub(crate) name_len: usize,
    /// Whether this endpoint uses compact EPIC framing.
    pub(crate) compact: bool,
}

impl AnnouncedService {
    /// Returns the service name as a UTF-8 string slice.
    pub(crate) fn name_str(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len]).unwrap_or("")
    }
}

/// Incoming EPIC call or asynchronous report routed to a registered service.
pub(crate) struct IncomingEpic<'a> {
    /// Optional command group & index if wrapped in [`EpicServiceCall`].
    pub(crate) group: u16,
    /// Command index within `group`.
    pub(crate) command: u32,
    /// Request tag / compact descriptor status echoed back on reply.
    pub(crate) tag: u32,
    /// Payload slice.
    pub(crate) payload: &'a [u8],
}

/// Callback trait implemented by each DCP endpoint consumer (`system`, `dptx`,
/// `av`, `dpavserv`, `iboot`, and generic compact aux endpoints).
pub(crate) trait AfkEndpointHandler: Send + Sync {
    /// Called when firmware announces a service on this endpoint.
    ///
    /// Return `true` to automatically send compact service start (`0x12`) for
    /// this service, or `false` to defer starting it (`defer_start`).
    fn on_announce(&self, svc: &AnnouncedService) -> bool {
        let _ = svc;
        true
    }

    /// Called when firmware tears down a previously announced service.
    fn on_teardown(&self, channel: u32) {
        let _ = channel;
    }

    /// Called when firmware sends an inbound synchronous service call.
    ///
    /// Write reply bytes into `reply_out` (same size as `msg.payload` for
    /// compact calls) and return the reply length.
    fn on_call(&self, msg: &IncomingEpic<'_>, reply_out: &mut [u8]) -> Result<usize> {
        let _ = (msg, reply_out);
        Err(EOPNOTSUPP)
    }

    /// Called when firmware sends an asynchronous report or notification.
    fn on_report(&self, msg: &IncomingEpic<'_>) -> Result<()> {
        let _ = msg;
        Ok(())
    }
}

/// Explicit lifecycle state of an [`AfkEndpoint`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum EpState {
    /// Not yet started or reset for cold boot.
    Down,
    /// RBEP handshake in progress (`Init`/`GetBuf`/`InitTx`/`InitRx`/`Start`).
    Handshake,
    /// `StartAck` received; ring active and accepting TX/RX.
    Ready,
    /// Quiesced for retained engine sleep (`control 2 -> 3`); TX blocked except resume.
    Idle,
    /// Unrecoverable ring/protocol error or engine crash; all waiters woken.
    Dead,
}

struct PendingReply {
    channel: u32,
    req_tag: u32,
    group: u16,
    command: u32,
    completed: bool,
    /// Reply `IOReturn` / status word (word 1 of `CompactEpicDesc`; `0` = success).
    reply_status: u32,
    /// Transport or allocation error observed while receiving the reply.
    err: Option<Error>,
    data: KVec<u8>,
}

/// Internal ring + reassembly state guarded by [`AfkEndpoint::state`].
struct AfkRingState {
    ep_state: EpState,
    buf: Option<AfkRingBuffer>,
    buf_tag: u16,
    tx_layout: Option<RingLayout>,
    rx_layout: Option<RingLayout>,
    /// Host-owned shadow of the TX write pointer (never trusted back from shmem).
    tx_wptr: usize,
    /// Host-owned shadow of the RX read pointer (never trusted back from shmem).
    rx_rptr: usize,
    compact: bool,
    start_sent: bool,
    compact_tx_seq: u8,
    frag_state: CompactFragmentState,
    frag_buf: Option<KVec<u8>>,
    pending_replies: KVec<PendingReply>,
    control_reply: Option<u32>,
}

impl AfkRingState {
    fn fail_all_waiters(&mut self, err: Error) {
        for p in self.pending_replies.iter_mut() {
            if !p.completed {
                p.err = Some(err);
                p.completed = true;
            }
        }
        self.control_reply = None;
    }

    /// Marks the endpoint dead; returns whether it was still alive.
    fn mark_dead(&mut self) -> bool {
        let first = self.ep_state != EpState::Dead;
        self.ep_state = EpState::Dead;
        self.fail_all_waiters(EIO);
        first
    }
}

/// One RTKit AFK/EPIC application endpoint (e.g. `0x20`, `0x24`, `0x29`, `0x2a`).
#[pin_data(PinnedDrop)]
pub(crate) struct AfkEndpoint {
    /// RTKit endpoint number (`0x20..=0x3f`).
    pub(crate) ep: u8,
    /// The engine cannot drive its output without this endpoint, so its failure
    /// is the engine's failure. Any other endpoint fails alone.
    critical: bool,
    /// Whether multi-fragment compact TX packets must wait for ring drain.
    drain_compact_fragments: bool,
    /// Monotonic command tag generator (shifted `<< 8` for compact status).
    next_tag: AtomicU32,
    /// Transport sink back to owning `DcpEngine`.
    tx: Arc<EngineTransportBridge>,
    /// Endpoint-specific service handler.
    handler: Arc<dyn AfkEndpointHandler>,
    /// Serializes multi-fragment compact TX messages so fragments never interleave.
    #[pin]
    tx_lock: Mutex<()>,
    /// Synchronized ringbuffer and framing state.
    #[pin]
    state: Mutex<AfkRingState>,
    /// Woken on state transitions, `SpaceAvailable`, control replies, or RPC replies.
    #[pin]
    waitq: CondVar,
}

impl AfkEndpoint {
    /// Creates a new AFK endpoint bound to `ep`, `tx`, and `handler`.
    pub(crate) fn new(
        ep: u8,
        critical: bool,
        drain_compact_fragments: bool,
        tx: Arc<EngineTransportBridge>,
        handler: Arc<dyn AfkEndpointHandler>,
    ) -> Result<Arc<Self>> {
        let state = AfkRingState {
            ep_state: EpState::Down,
            buf: None,
            buf_tag: 0,
            tx_layout: None,
            rx_layout: None,
            tx_wptr: 0,
            rx_rptr: 0,
            compact: true,
            start_sent: false,
            compact_tx_seq: 0,
            frag_state: CompactFragmentState::new(),
            frag_buf: None,
            pending_replies: KVec::new(),
            control_reply: None,
        };
        Arc::pin_init(
            try_pin_init!(Self {
                ep,
                critical,
                drain_compact_fragments,
                next_tag: AtomicU32::new(1),
                tx,
                handler,
                tx_lock <- kernel::new_mutex!((), "dcp_afk_tx"),
                state <- kernel::new_mutex!(state, "dcp_afk_ep"),
                waitq <- kernel::new_condvar!("dcp_afk_wq"),
            }),
            GFP_KERNEL,
        )
    }

    /// Returns whether this endpoint has completed RBEP `StartAck` and is active.
    #[inline]
    pub(crate) fn is_ready(&self) -> bool {
        self.state.lock().ep_state == EpState::Ready
    }

    /// Returns whether this endpoint is speaking compact EPIC framing.
    pub(crate) fn is_compact(&self) -> bool {
        self.state.lock().compact
    }

    /// Marks the endpoint dead (e.g. on RTKit crash or unrecoverable ring error)
    /// and immediately wakes all blocked waiters.
    pub(crate) fn mark_dead(&self) {
        self.state.lock().mark_dead();
        self.waitq.notify_all();
    }

    /// Returns whether the engine depends on this endpoint.
    pub(crate) fn is_critical(&self) -> bool {
        self.critical
    }

    /// Marks the endpoint dead after an unrecoverable transport error found on
    /// the host side. This also kills the engine if the endpoint is critical;
    /// otherwise the endpoint stays dead and the engine keeps running.
    ///
    /// Must be called without `self.state`. `self.tx_lock` may be held: the
    /// escalation path does not send on AFK endpoints.
    fn fail(&self) {
        let first = self.state.lock().mark_dead();
        self.waitq.notify_all();
        if !first {
            return;
        }
        if self.critical {
            self.tx.on_endpoint_dead();
        } else {
            pr_err!(
                "appledrm: engine {} auxiliary AFK[ep:{:#04x}] failed; continuing without it\n",
                self.tx.engine_id().0,
                self.ep
            );
        }
    }

    /// Marks the endpoint terminally dead and frees its DMA ring allocation
    /// while the coprocessor is stopped (dead-engine teardown or unbind).
    pub(crate) fn free_ring(&self) {
        let old_buf = {
            let mut st = self.state.lock();
            st.fail_all_waiters(ENODEV);
            st.pending_replies.clear();
            st.ep_state = EpState::Dead;
            st.frag_buf = None;
            st.control_reply = None;
            st.buf.take()
        };
        if let Some(buf) = old_buf {
            self.tx.free_ring(buf);
        }
        self.waitq.notify_all();
    }

    /// Initiates the RBEP handshake (`RBEP_INIT`) after `rtkit.start_endpoint(ep)`.
    pub(crate) fn start(&self) -> Result<()> {
        {
            let mut st = self.state.lock();
            if st.ep_state == EpState::Dead {
                return Err(EIO);
            }
            st.ep_state = EpState::Handshake;
            st.start_sent = false;
        }
        self.tx.send(self.ep, RbepOpcode::Init.encode(0))
    }

    /// Sends compact service start (`type=0x12, category=0, unk=1`) for `channel`.
    pub(crate) fn start_service(&self, channel: u32) -> Result<()> {
        if !self.is_compact() {
            return Ok(());
        }
        self.send_compact(channel as u16, 0x12, 0, &[])
    }

    /// Waits uninterruptibly up to `timeout_ms` for `StartAck` after `start()`.
    pub(crate) fn wait_ready(&self, timeout_ms: u32) -> Result<()> {
        let mut st = self.state.lock();
        let mut rem = msecs_to_jiffies(timeout_ms);
        loop {
            match st.ep_state {
                EpState::Ready => return Ok(()),
                EpState::Dead => return Err(EIO),
                EpState::Down => return Err(ENODEV),
                EpState::Handshake | EpState::Idle => {}
            }
            if rem == 0 {
                return Err(ETIMEDOUT);
            }
            rem = self.waitq.wait_timeout(&mut st, rem);
        }
    }

    /// Executes a 4-byte compact interface-0 transport control handshake
    /// (`CTRL_IDLE_REQ -> CTRL_IDLE_ACK` or `CTRL_RESUME_REQ -> CTRL_RESUME_ACK`).
    fn retained_control(
        &self,
        request: u32,
        expect_low_byte: u8,
        allow_from_idle: bool,
        target_state: EpState,
    ) -> Result<()> {
        {
            let mut st = self.state.lock();
            match st.ep_state {
                // Endpoint never started on this firmware (e.g. optional aux EP).
                EpState::Down => return Ok(()),
                // The engine parks and resumes without a failed auxiliary endpoint.
                EpState::Dead if !self.critical => return Ok(()),
                EpState::Dead => return Err(EIO),
                EpState::Idle if !allow_from_idle => return Ok(()),
                EpState::Ready if allow_from_idle => return Ok(()),
                EpState::Handshake => {
                    drop(st);
                    self.wait_ready(AFK_HANDSHAKE_TIMEOUT_MS)?;
                    let mut st2 = self.state.lock();
                    if st2.ep_state != EpState::Ready {
                        return Err(EIO);
                    }
                    st2.control_reply = None;
                }
                EpState::Ready | EpState::Idle => {
                    st.control_reply = None;
                }
            }
        }

        {
            let _tx_guard = self.tx_lock.lock();
            let req_bytes = request.to_le_bytes();
            self.send_compact_fragment_blocking(0, &req_bytes, 4, allow_from_idle)?;
        }

        let reply = {
            let mut st = self.state.lock();
            let mut rem = msecs_to_jiffies(AFK_HANDSHAKE_TIMEOUT_MS);
            loop {
                if let Some(val) = st.control_reply.take() {
                    break val;
                }
                if st.ep_state == EpState::Dead {
                    return Err(EIO);
                }
                if rem == 0 {
                    pr_warn!(
                        "appledrm: AFK[ep:{:#04x}] retained control {} timed out\n",
                        self.ep,
                        request
                    );
                    return Err(ETIMEDOUT);
                }
                rem = self.waitq.wait_timeout(&mut st, rem);
            }
        };

        if (reply & 0xff) as u8 != expect_low_byte {
            pr_warn!(
                "appledrm: AFK[ep:{:#04x}] retained control {} unexpected reply {:#x}\n",
                self.ep,
                request,
                reply
            );
            return Err(EPROTO);
        }

        {
            let mut st = self.state.lock();
            if st.ep_state == EpState::Dead {
                return Err(EIO);
            }
            st.ep_state = target_state;
        }
        self.waitq.notify_all();
        Ok(())
    }

    /// Quiesces this compact AFK ring for retained engine sleep (`control 2 -> 3`)
    /// without destroying ring allocations or announced service channels.
    pub(crate) fn retained_idle(&self) -> Result<()> {
        self.retained_control(CTRL_IDLE_REQ, CTRL_IDLE_ACK, false, EpState::Idle)
    }

    /// Reconnects this compact AFK ring after retained engine wake (`control 4 -> 5`).
    pub(crate) fn retained_resume(&self) -> Result<()> {
        self.retained_control(CTRL_RESUME_REQ, CTRL_RESUME_ACK, true, EpState::Ready)
    }

    /// Dispatches one 64-bit RTKit message received on `self.ep`.
    pub(crate) fn handle_rtkit_msg(&self, raw: u64) -> Result<()> {
        if (raw >> 48) == (RbepOpcode::InitAck as u64) {
            return Ok(());
        }
        // A dead endpoint is never revived. If the engine outlived it, firmware
        // may keep sending to it.
        if self.state.lock().ep_state == EpState::Dead {
            return Ok(());
        }
        let msg = RbepMessage::decode(raw)?;
        match msg {
            RbepMessage::Init => {
                self.tx.send(self.ep, RbepOpcode::InitAck.encode(0))?;
            }
            RbepMessage::GetBuf { size, tag } => {
                if size == 0 || size > AFK_MAX_RING_BYTES {
                    return Err(EMSGSIZE);
                }
                let ring_buf = self.tx.alloc_ring(size)?;
                let iova = ring_buf.iova;
                let old = {
                    let mut st = self.state.lock();
                    if st.ep_state == EpState::Dead {
                        drop(st);
                        self.tx.free_ring(ring_buf);
                        return Err(EIO);
                    }
                    let prev = st.buf.take();
                    st.buf = Some(ring_buf);
                    st.buf_tag = tag;
                    st.tx_layout = None;
                    st.rx_layout = None;
                    st.tx_wptr = 0;
                    st.rx_rptr = 0;
                    st.start_sent = false;
                    st.compact_tx_seq = 0;
                    st.frag_state.reset();
                    st.frag_buf = None;
                    st.ep_state = EpState::Handshake;
                    prev
                };
                if let Some(old_buf) = old {
                    self.tx.free_ring(old_buf);
                }
                self.tx.send(self.ep, RbepMessage::encode_getbuf_ack(iova))?;
            }
            RbepMessage::InitTx { offset, size, tag } => {
                let mut st = self.state.lock();
                if tag != st.buf_tag {
                    return Err(EPROTO);
                }
                let buf = st.buf.as_ref().ok_or(EPROTO)?;
                let bufsz = buf.read_u32(offset)?;
                let layout = RingLayout::validate(buf.size, offset, size, bufsz)?;
                st.tx_layout = Some(layout);
                st.tx_wptr = 0;
                if st.tx_layout.is_some() && st.rx_layout.is_some() && !st.start_sent {
                    st.start_sent = true;
                    drop(st);
                    self.tx.send(self.ep, RbepOpcode::Start.encode(0))?;
                }
            }
            RbepMessage::InitRx { offset, size, tag } => {
                let mut st = self.state.lock();
                if tag != st.buf_tag {
                    return Err(EPROTO);
                }
                let buf = st.buf.as_ref().ok_or(EPROTO)?;
                let bufsz = buf.read_u32(offset)?;
                let layout = RingLayout::validate(buf.size, offset, size, bufsz)?;
                st.rx_layout = Some(layout);
                st.rx_rptr = 0;
                if st.tx_layout.is_some() && st.rx_layout.is_some() && !st.start_sent {
                    st.start_sent = true;
                    drop(st);
                    self.tx.send(self.ep, RbepOpcode::Start.encode(0))?;
                }
            }
            RbepMessage::InitUnk => {}
            RbepMessage::StartAck => {
                {
                    let mut st = self.state.lock();
                    if st.ep_state != EpState::Dead {
                        st.ep_state = EpState::Ready;
                    }
                }
                self.waitq.notify_all();
            }
            RbepMessage::ShutdownAck => {
                {
                    let mut st = self.state.lock();
                    if st.ep_state != EpState::Dead {
                        st.ep_state = EpState::Down;
                    }
                    st.fail_all_waiters(ENODEV);
                }
                self.waitq.notify_all();
            }
            RbepMessage::Recv => {
                self.drain_rx()?;
            }
            RbepMessage::SpaceAvailable => {
                self.waitq.notify_all();
            }
            RbepMessage::WaitForSpace => {
                self.tx
                    .send(self.ep, RbepOpcode::SpaceAvailable.encode(0))?;
            }
        }
        Ok(())
    }

    /// Drains all available queue entries from the RX ring and dispatches them.
    ///
    /// Ring-structure corruption marks the endpoint `Dead` once (waking all
    /// waiters) so the ring cannot stall in a warning loop; per-message errors
    /// after `rptr` advances are logged and draining continues.
    fn drain_rx(&self) -> Result<()> {
        loop {
            let entry = {
                let mut st = self.state.lock();
                if st.ep_state == EpState::Dead {
                    return Err(EIO);
                }
                let (buf, rx) = match (st.buf.as_ref(), st.rx_layout) {
                    (Some(b), Some(r)) => (b, r),
                    _ => return Ok(()),
                };

                let mut rptr = st.rx_rptr;
                let wptr = buf.read_u32(rx.wptr_offset)? as usize;
                if wptr >= rx.data_size || (wptr % rx.block_size) != 0 {
                    pr_err!(
                        "appledrm: AFK[ep:{:#04x}] invalid RX wptr={:#x} (data_size={:#x}, blk={:#x}); marking dead\n",
                        self.ep,
                        wptr,
                        rx.data_size,
                        rx.block_size
                    );
                    drop(st);
                    self.fail();
                    return Err(EPROTO);
                }
                if rptr == wptr {
                    return Ok(());
                }
                if rptr > rx.data_size.saturating_sub(size_of::<QeHeader>()) {
                    drop(st);
                    self.fail();
                    return Err(EPROTO);
                }
                fence(Ordering::SeqCst);

                let mut qeh_bytes = [0u8; size_of::<QeHeader>()];
                buf.read_linear(&rx, rptr, &mut qeh_bytes)?;
                // SAFETY: `QeHeader` is 16 bytes of `Le32`.
                let mut qeh: QeHeader = unsafe { ptr::read_unaligned(qeh_bytes.as_ptr().cast()) };
                if qeh.magic.get() != QE_MAGIC_POI {
                    pr_err!(
                        "appledrm: AFK[ep:{:#04x}] bad RX QE magic={:#x} at rptr={:#x}; marking dead\n",
                        self.ep,
                        qeh.magic.get(),
                        rptr
                    );
                    drop(st);
                    self.fail();
                    return Err(EPROTO);
                }
                let mut payload_len = qeh.size.get() as usize;

                // Handle wraparound dummy queue entry inserted by coprocessor.
                if rptr + size_of::<QeHeader>() + payload_len > rx.data_size {
                    rptr = 0;
                    buf.read_linear(&rx, 0, &mut qeh_bytes)?;
                    // SAFETY: `QeHeader` is 16 bytes of `Le32`.
                    qeh = unsafe { ptr::read_unaligned(qeh_bytes.as_ptr().cast()) };
                    if qeh.magic.get() != QE_MAGIC_POI {
                        pr_err!(
                            "appledrm: AFK[ep:{:#04x}] bad wrapped RX QE magic={:#x}; marking dead\n",
                            self.ep,
                            qeh.magic.get()
                        );
                        drop(st);
                        self.fail();
                        return Err(EPROTO);
                    }
                    payload_len = qeh.size.get() as usize;
                    buf.write_u32(rx.rptr_offset, 0)?;
                }

                if rptr + size_of::<QeHeader>() + payload_len > rx.data_size {
                    pr_err!(
                        "appledrm: AFK[ep:{:#04x}] oversized RX QE payload={} at rptr={:#x}; marking dead\n",
                        self.ep,
                        payload_len,
                        rptr
                    );
                    drop(st);
                    self.fail();
                    return Err(EMSGSIZE);
                }

                let mut payload = KVec::with_capacity(payload_len, GFP_KERNEL)?;
                payload.resize(payload_len, 0, GFP_KERNEL)?;
                buf.read_linear(&rx, rptr + size_of::<QeHeader>(), &mut payload)?;

                let entry_size = rx.aligned_entry_size(payload_len)?;
                let mut next_rptr = rptr + entry_size;
                if next_rptr >= rx.data_size {
                    next_rptr = 0;
                }
                fence(Ordering::SeqCst);
                buf.write_u32(rx.rptr_offset, next_rptr as u32)?;
                st.rx_rptr = next_rptr;

                (qeh.channel.get(), qeh.ty.get(), payload)
            };

            if let Err(e) = self.dispatch_qe(entry.0, entry.1, &entry.2) {
                pr_warn!(
                    "appledrm: AFK[ep:{:#04x}] RX dispatch ch={} ty={} len={} err {:?}\n",
                    self.ep,
                    entry.0,
                    entry.1,
                    entry.2.len(),
                    e
                );
            }
        }
    }

    fn dispatch_qe(&self, channel: u32, ty: u32, payload: &[u8]) -> Result<()> {
        // Compact EPIC carries channel=0, ty=0 and an 8-byte fragment header.
        if channel == 0 && ty == 0 && payload.len() >= 8 {
            if self.try_dispatch_compact(payload)? {
                return Ok(());
            }
        }
        self.dispatch_legacy(channel, ty, payload)
    }

    fn dispatch_legacy(&self, channel: u32, _ty: u32, payload: &[u8]) -> Result<()> {
        let min_hdr = size_of::<LegacyEpicHdr>() + size_of::<LegacyEpicSubHdr>();
        if payload.len() < min_hdr {
            return Err(EPROTO);
        }
        // SAFETY: `LegacyEpicSubHdr` contains only byte-aligned `u8`/`Le*` fields.
        let sub: LegacyEpicSubHdr = unsafe {
            ptr::read_unaligned(payload.as_ptr().add(size_of::<LegacyEpicHdr>()).cast())
        };
        let body = &payload[min_hdr..];
        let subtype = sub.ty.get();
        let category = sub.category;
        let tag = sub.tag.get() as u32;

        if subtype == EpicSubtype::Announce as u16 {
            if let Some(svc) = parse_legacy_announcement(channel, body) {
                let _ = self.handler.on_announce(&svc);
            }
            return Ok(());
        }
        if subtype == EpicSubtype::Teardown as u16 {
            self.handler.on_teardown(channel);
            return Ok(());
        }
        self.route_legacy_service_message(channel, category, subtype, tag, body)
    }

    fn try_dispatch_compact(&self, payload: &[u8]) -> Result<bool> {
        let seq = payload[0];
        let intf_id = u16::from_le_bytes([payload[2], payload[3]]);
        let total = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
        let frag_payload = &payload[8..];

        // 4-byte / 8-byte transport control packets on interface 0 (idle/resume ACK).
        {
            let mut st = self.state.lock();
            if st.frag_state.received() == 0 && intf_id == 0 && (total == 4 || total == 8) {
                if frag_payload.len() == total as usize {
                    st.compact = true;
                    if total == 4 {
                        st.control_reply = Some(u32::from_le_bytes([
                            frag_payload[0],
                            frag_payload[1],
                            frag_payload[2],
                            frag_payload[3],
                        ]));
                    }
                    drop(st);
                    self.waitq.notify_all();
                    return Ok(true);
                }
            }
        }

        let assembled = {
            let mut st = self.state.lock();
            let offset = st.frag_state.received();
            let prog = match st
                .frag_state
                .accept(intf_id, seq, total, frag_payload.len() as u32)
            {
                Ok(p) => p,
                Err(_) => {
                    if !st.compact && offset == 0 {
                        return Ok(false);
                    }
                    st.frag_state.reset();
                    st.frag_buf = None;
                    return Ok(true);
                }
            };
            st.compact = true;

            if offset == 0 && prog == FragmentProgress::Complete {
                st.frag_state.reset();
                let mut v = KVec::with_capacity(frag_payload.len(), GFP_KERNEL)?;
                v.extend_from_slice(frag_payload, GFP_KERNEL)?;
                v
            } else {
                if offset == 0 {
                    let mut v = KVec::with_capacity(total as usize, GFP_KERNEL)?;
                    v.extend_from_slice(frag_payload, GFP_KERNEL)?;
                    st.frag_buf = Some(v);
                } else if let Some(v) = st.frag_buf.as_mut() {
                    v.extend_from_slice(frag_payload, GFP_KERNEL)?;
                }
                match prog {
                    FragmentProgress::Collecting => return Ok(true),
                    FragmentProgress::Complete => {
                        st.frag_state.reset();
                        st.frag_buf.take().ok_or(EPROTO)?
                    }
                }
            }
        };

        let hdr_len = 8 + size_of::<CompactEpicSubHdr>();
        if assembled.len() < hdr_len {
            return Ok(true);
        }
        // SAFETY: `CompactEpicSubHdr` is byte-aligned `u8`/`Le32`.
        let sub: CompactEpicSubHdr =
            unsafe { ptr::read_unaligned(assembled.as_ptr().add(8).cast()) };
        let body = &assembled[hdr_len..];
        let subtype = sub.ty as u16;
        let category = sub.category;

        // Compact service announcement (`cat=0, ty=0x11`).
        if category == 0 && subtype == 0x11 {
            if let Some(svc) = parse_compact_announcement(intf_id, body) {
                pr_info!(
                    "appledrm: AFK[ep:{:#04x}] compact announce '{}' intf={} unit={}\n",
                    self.ep,
                    svc.name_str(),
                    intf_id,
                    svc.unit
                );
                let auto_start = self.handler.on_announce(&svc);
                if auto_start {
                    let _ = self.send_compact(intf_id, 0x12, 0, &[]);
                }
            }
            return Ok(true);
        }

        // Compact service teardown (`cat=0, ty=0x32`).
        if category == 0 && subtype == EpicSubtype::Teardown as u16 {
            self.handler.on_teardown(intf_id as u32);
            return Ok(true);
        }

        // Compact reply to host command (`cat=2`).
        if category == 2 {
            self.handle_compact_reply(intf_id, body)?;
            return Ok(true);
        }

        // Inbound compact AP call from firmware (`cat=1, ty=0xc0`).
        if category == 1 && subtype == EpicSubtype::StdService as u16 {
            self.handle_compact_call(intf_id, body)?;
            return Ok(true);
        }

        // Asynchronous compact report / notification (`cat=0`).
        if category == 0 {
            let incoming = IncomingEpic {
                group: 0,
                command: 0,
                tag: 0,
                payload: body,
            };
            let _ = self.handler.on_report(&incoming);
        }
        Ok(true)
    }

    fn handle_compact_reply(&self, intf_id: u16, body: &[u8]) -> Result<()> {
        if body.len() < size_of::<CompactEpicDesc>() {
            return Ok(());
        }
        // SAFETY: `CompactEpicDesc` is 8 bytes of `Le32`.
        let desc: CompactEpicDesc = unsafe { ptr::read_unaligned(body.as_ptr().cast()) };
        let desc_tag = desc.status.get();
        let reply_status = desc.length.get();
        let inner = &body[size_of::<CompactEpicDesc>()..];

        let mut call_meta: Option<(u16, u32)> = None;
        if inner.len() >= size_of::<EpicServiceCall>() {
            // SAFETY: `EpicServiceCall` is byte-aligned.
            let call: EpicServiceCall = unsafe { ptr::read_unaligned(inner.as_ptr().cast()) };
            if call.magic.get() == EPIC_SERVICE_CALL_MAGIC {
                call_meta = Some((call.group.get(), call.command.get()));
            }
        }

        let mut woke = false;
        {
            let mut st = self.state.lock();
            if let Some(waiter) = st
                .pending_replies
                .iter_mut()
                .find(|w| !w.completed && w.channel == intf_id as u32 && w.req_tag == desc_tag)
            {
                if call_meta != Some((waiter.group, waiter.command)) {
                    waiter.err = Some(EPROTO);
                } else {
                    waiter.data.clear();
                    if let Err(e) = waiter.data.extend_from_slice(inner, GFP_KERNEL) {
                        waiter.err = Some(e.into());
                    } else {
                        waiter.reply_status = reply_status;
                    }
                }
                waiter.completed = true;
                woke = true;
            }
        }
        if woke {
            self.waitq.notify_all();
        }
        Ok(())
    }

    fn handle_compact_call(&self, intf_id: u16, body: &[u8]) -> Result<()> {
        let min_len = size_of::<CompactEpicDesc>() + size_of::<EpicServiceCall>();
        if body.len() < min_len {
            return Ok(());
        }
        // SAFETY: `CompactEpicDesc` & `EpicServiceCall` are byte-aligned.
        let req_desc: CompactEpicDesc = unsafe { ptr::read_unaligned(body.as_ptr().cast()) };
        let call: EpicServiceCall = unsafe {
            ptr::read_unaligned(body.as_ptr().add(size_of::<CompactEpicDesc>()).cast())
        };
        if call.magic.get() != EPIC_SERVICE_CALL_MAGIC {
            return Ok(());
        }
        let call_size = call.data_len.get() as usize;
        if body.len() < min_len + call_size {
            return Ok(());
        }
        let call_in = &body[min_len..min_len + call_size];

        let mut reply = KVec::with_capacity(body.len(), GFP_KERNEL)?;
        reply.resize(body.len(), 0, GFP_KERNEL)?;
        // Echo request descriptor tag (bytes 0..4) + EpicServiceCall header (bytes 8..72).
        // Word 1 (bytes 4..8) carries reply status/IOReturn (0 on success).
        reply[..4].copy_from_slice(&body[..4]);
        reply[size_of::<CompactEpicDesc>()..min_len]
            .copy_from_slice(&body[size_of::<CompactEpicDesc>()..min_len]);

        let incoming = IncomingEpic {
            group: call.group.get(),
            command: call.command.get(),
            tag: req_desc.status.get(),
            payload: call_in,
        };

        if let Err(e) = self
            .handler
            .on_call(&incoming, &mut reply[min_len..min_len + call_size])
        {
            let err_u32 = (e.to_errno() as u32).to_le_bytes();
            reply[4..8].copy_from_slice(&err_u32);
        }

        let _ = self.send_compact(intf_id, EpicSubtype::StdService as u8, 2, &reply);
        Ok(())
    }

    fn route_legacy_service_message(
        &self,
        channel: u32,
        category: u8,
        subtype: u16,
        tag: u32,
        body: &[u8],
    ) -> Result<()> {
        if category == EpicCategory::Reply as u8 {
            return Ok(());
        }
        let (group, command, payload) = if subtype == EpicSubtype::StdService as u16
            && body.len() >= size_of::<EpicServiceCall>()
        {
            // SAFETY: `EpicServiceCall` is byte-aligned `u8`/`Le*`.
            let call: EpicServiceCall = unsafe { ptr::read_unaligned(body.as_ptr().cast()) };
            if call.magic.get() == EPIC_SERVICE_CALL_MAGIC {
                let dlen = call.data_len.get() as usize;
                let rest = &body[size_of::<EpicServiceCall>()..];
                let slice = if dlen <= rest.len() { &rest[..dlen] } else { rest };
                (call.group.get(), call.command.get(), slice)
            } else {
                (0, 0, body)
            }
        } else {
            (0, 0, body)
        };

        let incoming = IncomingEpic {
            group,
            command,
            tag,
            payload,
        };
        let _ = channel;
        self.handler.on_report(&incoming)
    }

    /// Sends a synchronous compact `EpicServiceCall` with explicit wire padding
    /// and returns the response payload slice after the 64B header.
    ///
    /// Concurrent callers on the same endpoint are tracked independently by
    /// unique `req_tag`, and waits are uninterruptible with a bounded timeout.
    pub(crate) fn send_service_call_padded(
        &self,
        channel: u32,
        group: u16,
        command: u32,
        data: &[u8],
        data_pad: usize,
        out_len: usize,
        out_pad: usize,
    ) -> Result<KVec<u8>> {
        if !self.is_compact() {
            return Err(EOPNOTSUPP);
        }

        let payload_wire = data.len().checked_add(data_pad).ok_or(EMSGSIZE)?;
        let out_wire = out_len.checked_add(out_pad).ok_or(EMSGSIZE)?;
        let bfr_len = core::cmp::max(payload_wire, out_wire)
            .checked_add(size_of::<EpicServiceCall>())
            .ok_or(EMSGSIZE)?;
        let payload_wire_u32 = u32::try_from(payload_wire).map_err(|_| EMSGSIZE)?;
        let bfr_len_u32 = u32::try_from(bfr_len).map_err(|_| EMSGSIZE)?;

        let mut call = EpicServiceCall::default();
        call.group = Le16::new(group);
        call.command = Le32::new(command);
        call.data_len = Le32::new(payload_wire_u32);

        let mut bfr = KVec::with_capacity(bfr_len, GFP_KERNEL)?;
        bfr.resize(bfr_len, 0, GFP_KERNEL)?;
        // SAFETY: `EpicServiceCall` is 64 bytes with no uninitialized padding.
        let hdr_bytes = unsafe {
            core::slice::from_raw_parts(
                (&call as *const EpicServiceCall).cast::<u8>(),
                size_of::<EpicServiceCall>(),
            )
        };
        bfr[..size_of::<EpicServiceCall>()].copy_from_slice(hdr_bytes);
        if !data.is_empty() {
            bfr[size_of::<EpicServiceCall>()..size_of::<EpicServiceCall>() + data.len()]
                .copy_from_slice(data);
        }

        let req_tag = self.next_tag.fetch_add(1, Ordering::Relaxed) << 8;
        let mut wrapped = KVec::with_capacity(size_of::<CompactEpicDesc>() + bfr_len, GFP_KERNEL)?;
        let desc = CompactEpicDesc {
            status: Le32::new(req_tag),
            length: Le32::new(bfr_len_u32),
        };
        // SAFETY: `CompactEpicDesc` is 8 bytes of `Le32`.
        let desc_bytes = unsafe {
            core::slice::from_raw_parts(
                (&desc as *const CompactEpicDesc).cast::<u8>(),
                size_of::<CompactEpicDesc>(),
            )
        };
        wrapped.extend_from_slice(desc_bytes, GFP_KERNEL)?;
        wrapped.extend_from_slice(&bfr, GFP_KERNEL)?;

        {
            let mut st = self.state.lock();
            if st.ep_state != EpState::Ready {
                return Err(if st.ep_state == EpState::Dead {
                    EIO
                } else {
                    ENODEV
                });
            }
            st.pending_replies.push(
                PendingReply {
                    channel,
                    req_tag,
                    group,
                    command,
                    completed: false,
                    reply_status: 0,
                    err: None,
                    data: KVec::new(),
                },
                GFP_KERNEL,
            )?;
        }

        if let Err(e) =
            self.send_compact(channel as u16, EpicSubtype::StdService as u8, 1, &wrapped)
        {
            let mut st = self.state.lock();
            if let Some(idx) = st.pending_replies.iter().position(|p| p.req_tag == req_tag) {
                st.pending_replies.swap_remove(idx);
            }
            return Err(e);
        }

        let reply = {
            let mut st = self.state.lock();
            let mut rem = msecs_to_jiffies(AFK_RPC_TIMEOUT_MS);
            loop {
                let done = st
                    .pending_replies
                    .iter()
                    .find(|p| p.req_tag == req_tag)
                    .map(|p| p.completed)
                    .unwrap_or(true);
                if done {
                    break;
                }
                if st.ep_state != EpState::Ready {
                    if let Some(idx) = st.pending_replies.iter().position(|p| p.req_tag == req_tag)
                    {
                        st.pending_replies.swap_remove(idx);
                    }
                    return Err(EIO);
                }
                if rem == 0 {
                    if let Some(idx) = st.pending_replies.iter().position(|p| p.req_tag == req_tag)
                    {
                        st.pending_replies.swap_remove(idx);
                    }
                    pr_warn!(
                        "appledrm: AFK[ep:{:#04x}] RPC ch={} {}:{} tag={:#x} timed out\n",
                        self.ep,
                        channel,
                        group,
                        command,
                        req_tag
                    );
                    return Err(ETIMEDOUT);
                }
                rem = self.waitq.wait_timeout(&mut st, rem);
            }
            let idx = st
                .pending_replies
                .iter()
                .position(|p| p.req_tag == req_tag)
                .ok_or(EIO)?;
            st.pending_replies.swap_remove(idx)
        };

        if let Some(err) = reply.err {
            return Err(err);
        }
        if reply.reply_status != 0 {
            pr_warn!(
                "appledrm: AFK[ep:{:#04x}] RPC ch={} {}:{} firmware status={:#x}\n",
                self.ep,
                channel,
                group,
                command,
                reply.reply_status
            );
            return Err(EIO);
        }

        let mut out = KVec::new();
        if reply.data.len() > size_of::<EpicServiceCall>() {
            let slice = &reply.data[size_of::<EpicServiceCall>()..];
            let copy_len = core::cmp::min(out_len, slice.len());
            if copy_len > 0 {
                out.extend_from_slice(&slice[..copy_len], GFP_KERNEL)?;
            }
        }
        Ok(out)
    }

    /// Sends a framed compact EPIC logical message (automatically fragmenting into
    /// `COMPACT_FRAGMENT_SIZE`-byte chunks with optional TX ring drain pacing).
    ///
    /// If an unrecoverable error occurs after at least one fragment was written,
    /// the endpoint is marked `Dead` so the firmware reassembler is never left
    /// desynchronized mid-message.
    fn send_compact(&self, intf_id: u16, ty: u8, category: u8, payload: &[u8]) -> Result<()> {
        let total = 8 + size_of::<CompactEpicSubHdr>() + payload.len();
        let total_u32 = u32::try_from(total).map_err(|_| EMSGSIZE)?;
        let mut body = KVec::with_capacity(total, GFP_KERNEL)?;
        body.resize(total, 0, GFP_KERNEL)?;

        let sub = CompactEpicSubHdr {
            ty,
            category,
            unk: u8::from(ty == 0x12),
            flags: 0,
            reserved: Le32::new(0),
        };
        // SAFETY: `CompactEpicSubHdr` is 8 bytes of `u8`/`Le32`.
        let sub_bytes = unsafe {
            core::slice::from_raw_parts(
                (&sub as *const CompactEpicSubHdr).cast::<u8>(),
                size_of::<CompactEpicSubHdr>(),
            )
        };
        body[8..8 + size_of::<CompactEpicSubHdr>()].copy_from_slice(sub_bytes);
        if !payload.is_empty() {
            body[8 + size_of::<CompactEpicSubHdr>()..].copy_from_slice(payload);
        }

        let _tx_guard = self.tx_lock.lock();
        let mut offset = 0usize;
        while offset < total {
            let chunk_len = core::cmp::min(total - offset, COMPACT_FRAGMENT_SIZE);
            let chunk = &body[offset..offset + chunk_len];

            if let Err(e) = self.send_compact_fragment_blocking(intf_id, chunk, total_u32, false) {
                if offset > 0 {
                    pr_err!(
                        "appledrm: AFK[ep:{:#04x}] mid-message TX failure at {}/{} ({:?}); marking dead\n",
                        self.ep,
                        offset,
                        total,
                        e
                    );
                    drop(_tx_guard);
                    self.fail();
                }
                return Err(e);
            }
            offset += chunk_len;

            if self.drain_compact_fragments && offset < total {
                if let Err(e) = self.wait_tx_ring_drained(AFK_TX_DRAIN_TIMEOUT_MS) {
                    pr_err!(
                        "appledrm: AFK[ep:{:#04x}] TX drain failed at {}/{} ({:?}); marking dead\n",
                        self.ep,
                        offset,
                        total,
                        e
                    );
                    drop(_tx_guard);
                    self.fail();
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    fn send_compact_fragment_blocking(
        &self,
        intf_id: u16,
        chunk: &[u8],
        total: u32,
        allow_idle: bool,
    ) -> Result<()> {
        let mut rem_jiffies = msecs_to_jiffies(AFK_TX_SPACE_TIMEOUT_MS);
        let step_jiffies = msecs_to_jiffies(2).max(1);
        loop {
            match self.send_compact_fragment(intf_id, chunk, total, allow_idle) {
                Ok(()) => return Ok(()),
                Err(e) if e == EAGAIN => {
                    if rem_jiffies == 0 {
                        return Err(ETIMEDOUT);
                    }
                    let wait = core::cmp::min(rem_jiffies, step_jiffies);
                    let mut st = self.state.lock();
                    if st.ep_state == EpState::Dead {
                        return Err(EIO);
                    }
                    let left = self.waitq.wait_timeout(&mut st, wait);
                    let elapsed = wait.saturating_sub(left).max(1);
                    rem_jiffies = rem_jiffies.saturating_sub(elapsed);
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn wait_tx_ring_drained(&self, timeout_ms: u32) -> Result<()> {
        let mut rem_jiffies = msecs_to_jiffies(timeout_ms);
        let step_jiffies = msecs_to_jiffies(1).max(1);
        loop {
            let mut st = self.state.lock();
            if st.ep_state == EpState::Dead {
                return Err(EIO);
            }
            let (Some(buf), Some(tx)) = (st.buf.as_ref(), st.tx_layout) else {
                return Err(ENODEV);
            };
            fence(Ordering::SeqCst);
            let rptr = buf.read_u32(tx.rptr_offset)? as usize;
            if rptr >= tx.data_size || (rptr % tx.block_size) != 0 {
                drop(st);
                self.fail();
                return Err(EPROTO);
            }
            if rptr == st.tx_wptr {
                return Ok(());
            }
            if rem_jiffies == 0 {
                return Err(ETIMEDOUT);
            }
            let wait = core::cmp::min(rem_jiffies, step_jiffies);
            let left = self.waitq.wait_timeout(&mut st, wait);
            let elapsed = wait.saturating_sub(left).max(1);
            rem_jiffies = rem_jiffies.saturating_sub(elapsed);
        }
    }

    fn send_compact_fragment(
        &self,
        intf_id: u16,
        chunk: &[u8],
        total: u32,
        allow_idle: bool,
    ) -> Result<()> {
        let msg_size = 8 + chunk.len();
        let mut msg = KVec::with_capacity(msg_size, GFP_KERNEL)?;
        msg.resize(msg_size, 0, GFP_KERNEL)?;
        msg[2..4].copy_from_slice(&intf_id.to_le_bytes());
        msg[4..8].copy_from_slice(&total.to_le_bytes());
        msg[8..].copy_from_slice(chunk);

        let notify_word = {
            let mut st = self.state.lock();
            match st.ep_state {
                EpState::Ready => {}
                EpState::Idle if allow_idle => {}
                EpState::Dead => return Err(EIO),
                EpState::Down | EpState::Handshake | EpState::Idle => return Err(ENODEV),
            }
            let cseq = st.compact_tx_seq;
            let (buf, tx) = match (st.buf.as_ref(), st.tx_layout) {
                (Some(b), Some(t)) => (b, t),
                _ => return Err(ENODEV),
            };
            fence(Ordering::SeqCst);
            let rptr = buf.read_u32(tx.rptr_offset)? as usize;
            if rptr >= tx.data_size || (rptr % tx.block_size) != 0 {
                pr_err!(
                    "appledrm: AFK[ep:{:#04x}] invalid TX rptr={:#x} (data_size={:#x}, blk={:#x}); marking dead\n",
                    self.ep,
                    rptr,
                    tx.data_size,
                    tx.block_size
                );
                drop(st);
                self.fail();
                return Err(EPROTO);
            }

            let mut wptr = st.tx_wptr;
            let old_wptr = wptr;
            let advance = tx.aligned_entry_size(msg_size)?;

            if advance > tx.data_size {
                return Err(EMSGSIZE);
            }
            if wptr < rptr && advance >= rptr - wptr {
                return Err(EAGAIN);
            }
            if wptr >= rptr {
                let tail = tx.data_size.saturating_sub(wptr);
                let fits_above = advance < tail || (advance == tail && rptr != 0);
                if !fits_above && advance >= rptr {
                    return Err(EAGAIN);
                }
            }

            msg[0] = cseq;
            let qeh = QeHeader {
                magic: Le32::new(QE_MAGIC_POI),
                size: Le32::new(msg_size as u32),
                channel: Le32::new(0),
                ty: Le32::new(0),
            };
            // SAFETY: `QeHeader` is 16 bytes of `Le32`.
            let qeh_bytes = unsafe {
                core::slice::from_raw_parts(
                    (&qeh as *const QeHeader).cast::<u8>(),
                    size_of::<QeHeader>(),
                )
            };

            buf.write_linear(&tx, wptr, qeh_bytes)?;
            wptr += size_of::<QeHeader>();
            if msg_size > tx.data_size.saturating_sub(wptr) {
                buf.write_linear(&tx, 0, qeh_bytes)?;
                wptr = size_of::<QeHeader>();
            }
            buf.write_linear(&tx, wptr, &msg)?;

            let end = wptr + msg_size;
            let rem = end % tx.block_size;
            let mut next_wptr = if rem == 0 {
                end
            } else {
                end + (tx.block_size - rem)
            };
            if next_wptr >= tx.data_size {
                next_wptr = 0;
            }

            fence(Ordering::SeqCst);
            buf.write_u32(tx.wptr_offset, next_wptr as u32)?;
            fence(Ordering::SeqCst);
            st.tx_wptr = next_wptr;
            st.compact_tx_seq = cseq.wrapping_add(1);

            let payload_bits = (((rptr & 0xffff) as u64) << 32)
                | (((next_wptr & 0xffff) as u64) << 16)
                | ((old_wptr & 0xffff) as u64);
            RbepOpcode::Recv.encode(payload_bits)
        };

        self.tx.send(self.ep, notify_word)
    }
}

#[pinned_drop]
impl PinnedDrop for AfkEndpoint {
    fn drop(self: Pin<&mut Self>) {
        let mut st = self.state.lock();
        if let Some(buf) = st.buf.take() {
            self.tx.free_ring(buf);
        }
    }
}

/// Parses a compact service announcement (`wire_name[32]` = `[prefix:]name[:unit]`).
fn parse_compact_announcement(intf_id: u16, body: &[u8]) -> Option<AnnouncedService> {
    if body.len() < 32 {
        return None;
    }
    let mut raw_len = 0usize;
    while raw_len < 32 && body[raw_len] != 0 {
        raw_len += 1;
    }
    let wire = core::str::from_utf8(&body[..raw_len]).ok()?;
    // Strip optional leading `<prefix>:` (e.g. `disp0:dcpdptx-port-epic:0`).
    let after_prefix = match wire.find(':') {
        Some(pos) => &wire[pos + 1..],
        None => wire,
    };
    // Strip optional trailing `:<unit>` decimal suffix (or empty trailing `:`).
    let (svc_name, unit) = match after_prefix.rfind(':') {
        Some(pos) => {
            let tail = &after_prefix[pos + 1..];
            if tail.is_empty() {
                (&after_prefix[..pos], -1)
            } else if let Ok(u) = tail.parse::<i64>() {
                (&after_prefix[..pos], u)
            } else {
                (after_prefix, -1)
            }
        }
        None => (after_prefix, -1),
    };
    if svc_name.is_empty() {
        return None;
    }
    let mut name = [0u8; 64];
    let n = core::cmp::min(svc_name.len(), name.len());
    name[..n].copy_from_slice(&svc_name.as_bytes()[..n]);
    Some(AnnouncedService {
        channel: intf_id as u32,
        unit,
        name,
        name_len: n,
        compact: true,
    })
}

/// Extracts service metadata from a legacy (`0xd3` dict) or ASCII AFK announcement blob.
fn parse_legacy_announcement(channel: u32, body: &[u8]) -> Option<AnnouncedService> {
    if let Ok(parsed) = parse_epic_announce(body) {
        return Some(AnnouncedService {
            channel,
            unit: parsed.unit,
            name: parsed.name,
            name_len: parsed.name_len,
            compact: false,
        });
    }
    let mut name = [0u8; 64];
    let mut name_len = 0usize;
    let max_scan = core::cmp::min(body.len(), 64);
    for &b in &body[..max_scan] {
        if b == 0 {
            break;
        }
        if b.is_ascii_graphic() || b == b'-' || b == b'_' {
            name[name_len] = b;
            name_len += 1;
        } else if name_len > 0 {
            break;
        }
    }
    if name_len == 0 {
        return None;
    }
    Some(AnnouncedService {
        channel,
        unit: 0,
        name,
        name_len,
        compact: false,
    })
}

/// Keep unused legacy command struct import visible for follow-up legacy DMA commands if needed.
const _: usize = size_of::<LegacyEpicCmd>() + MAX_CHANNELS;
