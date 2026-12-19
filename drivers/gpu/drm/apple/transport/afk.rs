// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Rust AFK / EPIC ringbuffer endpoint transport built directly on
//! `kernel::soc::apple::afk`.
//!
//! Supports both legacy EPIC and M4/M5 compact fragmented EPIC framing
//! (including compact service-start `0x12`, wraparound dummy queue entries,
//! synchronous `EpicServiceCall` RPCs, and inbound AP-call reply framing).

use core::mem::size_of;
use core::ptr;
use core::sync::atomic::{fence, AtomicBool, AtomicU16, AtomicU32, Ordering};

use kernel::prelude::*;
use kernel::soc::apple::afk::{
    CompactEpicDesc, CompactEpicSubHdr, CompactFragmentState, EpicCategory, EpicServiceCall,
    EpicSubtype, EpicType, FragmentProgress, Le16, Le32, Le64, LegacyEpicCmd, LegacyEpicHdr,
    LegacyEpicSubHdr, QeHeader, RbepMessage, RbepOpcode, RingLayout, COMPACT_FRAGMENT_SIZE,
    EPIC_SERVICE_CALL_MAGIC, MAX_CHANNELS, QE_MAGIC_POI,
};
use kernel::sync::{Arc, CondVar, CondVarTimeoutResult, Mutex};
use kernel::time::msecs_to_jiffies;

use crate::engine::os_parser::parse_epic_announce;
use crate::shim;

/// Maximum coherent AFK ring DMA buffer size accepted from firmware (1 MiB).
pub const AFK_MAX_RING_BYTES: usize = 1024 * 1024;

/// Maximum logical EPIC channel / interface slots tracked per endpoint.
pub const AFK_MAX_SERVICES: usize = 32;

/// Descriptor for a DMA-coherent ring buffer backing one AFK endpoint.
pub struct AfkRingBuffer {
    /// CPU virtual pointer (coherent DMA allocation).
    pub cpu_ptr: *mut u8,
    /// Device IOVA visible to DCP via `dcp_dart`.
    pub iova: u64,
    /// Allocation size in bytes.
    pub size: usize,
    /// Opaque host release cookie (device pointer for `dma_free_coherent`).
    pub dev_raw: *mut core::ffi::c_void,
}

// SAFETY: `AfkRingBuffer` is only accessed under the endpoint's synchronized
// ring mutex and freed once on Drop.
unsafe impl Send for AfkRingBuffer {}
unsafe impl Sync for AfkRingBuffer {}

impl AfkRingBuffer {
    /// Reads a volatile `u32` at byte offset `off` inside the ring buffer.
    #[inline]
    pub fn read_u32(&self, off: usize) -> Result<u32> {
        let end = off.checked_add(4).ok_or(EINVAL)?;
        if end > self.size {
            return Err(EINVAL);
        }
        // SAFETY: bounds checked above against coherent DMA buffer size.
        Ok(unsafe { ptr::read_volatile(self.cpu_ptr.add(off).cast::<u32>()) })
    }

    /// Writes a volatile `u32` at byte offset `off` inside the ring buffer.
    #[inline]
    pub fn write_u32(&self, off: usize, val: u32) -> Result<()> {
        let end = off.checked_add(4).ok_or(EINVAL)?;
        if end > self.size {
            return Err(EINVAL);
        }
        // SAFETY: bounds checked above against coherent DMA buffer size.
        unsafe { ptr::write_volatile(self.cpu_ptr.add(off).cast::<u32>(), val) };
        Ok(())
    }

    /// Copies contiguous bytes out of the ring data region starting at `ring_off`.
    pub fn read_linear(&self, layout: &RingLayout, ring_off: usize, dst: &mut [u8]) -> Result<()> {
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
    pub fn write_linear(&self, layout: &RingLayout, ring_off: usize, src: &[u8]) -> Result<()> {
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
pub struct AnnouncedService {
    /// Logical EPIC channel (legacy) or compact interface ID.
    pub channel: u32,
    /// Unit index (e.g. DPTX port 0/1; `-1` if none).
    pub unit: i64,
    /// Service name bytes (ASCII, NUL-trimmed).
    pub name: [u8; 64],
    /// Length of valid bytes in `name`.
    pub name_len: usize,
    /// Whether this endpoint uses compact EPIC framing.
    pub compact: bool,
}

impl AnnouncedService {
    /// Returns the service name as a UTF-8 string slice.
    pub fn name_str(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len]).unwrap_or("")
    }
}

/// Incoming EPIC call or asynchronous report routed to a registered service.
pub struct IncomingEpic<'a> {
    /// Logical channel / compact interface ID.
    pub channel: u32,
    /// EPIC category (`Report`, `Notify`, `Command`, `Reply`).
    pub category: u8,
    /// EPIC subtype (e.g. `EpicSubtype::StdService` = `0xc0`).
    pub subtype: u16,
    /// Optional command group & index if wrapped in [`EpicServiceCall`].
    pub group: u16,
    /// Command index within `group`.
    pub command: u32,
    /// Request tag / compact descriptor status echoed back on reply.
    pub tag: u32,
    /// Payload slice.
    pub payload: &'a [u8],
}

/// Callback trait implemented by each DCP endpoint consumer (`system`, `dptx`,
/// `av`, `dpavserv`, `iboot`, and generic compact aux endpoints).
pub trait AfkEndpointHandler: Send + Sync {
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

/// Outbound mailbox sink used by [`AfkEndpoint`] to transmit 64-bit RTKit words.
pub trait RtkitTx: Send + Sync {
    /// Sends a 64-bit message on RTKit endpoint `ep`.
    fn send(&self, ep: u8, msg: u64) -> Result<()>;
    /// Allocates a coherent DMA ring buffer of `size` bytes for an AFK endpoint.
    fn alloc_ring(&self, size: usize) -> Result<AfkRingBuffer>;
    /// Frees a previously allocated coherent DMA ring buffer.
    fn free_ring(&self, buf: AfkRingBuffer);
}

struct PendingReply {
    channel: u32,
    req_status: u32,
    service_call: bool,
    group: u16,
    command: u32,
    completed: bool,
    retcode: u32,
    data: KVec<u8>,
}

/// Internal ring + reassembly state guarded by [`AfkEndpoint::state`].
struct AfkRingState {
    buf: Option<AfkRingBuffer>,
    buf_tag: u16,
    tx_layout: Option<RingLayout>,
    rx_layout: Option<RingLayout>,
    compact: bool,
    started: bool,
    compact_tx_seq: u8,
    frag_state: CompactFragmentState,
    frag_buf: Option<KVec<u8>>,
    pending_reply: Option<PendingReply>,
    control_reply: Option<u32>,
}

/// One RTKit AFK/EPIC application endpoint (e.g. `0x20`, `0x24`, `0x29`, `0x2a`).
#[pin_data(PinnedDrop)]
pub struct AfkEndpoint {
    /// RTKit endpoint number (`0x20..=0x3f`).
    pub ep: u8,
    /// Whether multi-fragment compact TX packets must wait for ring drain.
    drain_compact_fragments: bool,
    /// Whether endpoint has received `StartAck`.
    ready: AtomicBool,
    /// Monotonic command tag generator (shifted `<< 8` for compact status).
    next_tag: AtomicU32,
    /// Cached sequence counter for legacy headers.
    next_seq: AtomicU16,
    /// Transport sink back to owning `DcpEngine`.
    tx: Arc<dyn RtkitTx>,
    /// Endpoint-specific service handler.
    handler: Arc<dyn AfkEndpointHandler>,
    /// Serializes multi-fragment compact TX messages so fragments never interleave.
    #[pin]
    tx_lock: Mutex<()>,
    /// Synchronized ringbuffer and framing state.
    #[pin]
    state: Mutex<AfkRingState>,
    /// Woken when `ready` transitions or a pending synchronous reply completes.
    #[pin]
    waitq: CondVar,
}

impl AfkEndpoint {
    /// Creates a new AFK endpoint bound to `ep`, `tx`, and `handler`.
    pub fn new(
        ep: u8,
        drain_compact_fragments: bool,
        tx: Arc<dyn RtkitTx>,
        handler: Arc<dyn AfkEndpointHandler>,
    ) -> Result<Arc<Self>> {
        let state = AfkRingState {
            buf: None,
            buf_tag: 0,
            tx_layout: None,
            rx_layout: None,
            compact: false,
            started: false,
            compact_tx_seq: 0,
            frag_state: CompactFragmentState::new(),
            frag_buf: None,
            pending_reply: None,
            control_reply: None,
        };
        Arc::pin_init(
            try_pin_init!(Self {
                ep,
                drain_compact_fragments,
                ready: AtomicBool::new(false),
                next_tag: AtomicU32::new(1),
                next_seq: AtomicU16::new(1),
                tx,
                handler,
                tx_lock <- kernel::new_mutex!((), "dcp_afk_tx"),
                state <- kernel::new_mutex!(state, "dcp_afk_ep"),
                waitq <- kernel::new_condvar!("dcp_afk_wq"),
            }),
            GFP_KERNEL,
        )
    }

    /// Returns whether this endpoint has completed RBEP `StartAck`.
    #[inline]
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Returns whether this endpoint is speaking compact EPIC framing.
    pub fn is_compact(&self) -> bool {
        self.state.lock().compact
    }

    /// Initiates the RBEP handshake (`RBEP_INIT`) after `rtkit.start_endpoint(ep)`.
    pub fn start(&self) -> Result<()> {
        self.tx.send(self.ep, RbepOpcode::Init.encode(0))
    }

    /// Sends compact service start (`type=0x12, category=0, unk=1`) for `channel`.
    pub fn start_service(&self, channel: u32) -> Result<()> {
        if !self.is_compact() {
            return Ok(());
        }
        self.send_compact(channel as u16, 0x12, 0, &[])
    }

    /// Requests graceful RBEP shutdown (`RBEP_SHUTDOWN`) prior to full teardown.
    pub fn shutdown(&self) -> Result<()> {
        self.ready.store(false, Ordering::Release);
        self.tx.send(self.ep, RbepOpcode::Shutdown.encode(0))
    }

    /// Waits up to `timeout_ms` for `StartAck` after `start()` was sent.
    pub fn wait_ready(&self, timeout_ms: u32) -> Result<()> {
        if self.is_ready() {
            return Ok(());
        }
        let mut st = self.state.lock();
        let mut rem = msecs_to_jiffies(timeout_ms);
        while !self.is_ready() {
            match self.waitq.wait_interruptible_timeout(&mut st, rem) {
                CondVarTimeoutResult::Woken { jiffies } => rem = jiffies,
                CondVarTimeoutResult::Timeout => {
                    if self.is_ready() {
                        return Ok(());
                    }
                    return Err(ETIMEDOUT);
                }
                CondVarTimeoutResult::Signal { .. } => return Err(ERESTARTSYS),
            }
        }
        Ok(())
    }

    /// Executes a 4-byte compact interface-0 transport control handshake
    /// (`2 -> 3` for retained idle, `4 -> 5` for retained resume).
    fn retained_control(&self, request: u32, expect_low_byte: u8) -> Result<()> {
        {
            let mut st = self.state.lock();
            if !st.started && !self.is_ready() {
                return Ok(());
            }
            st.control_reply = None;
        }

        self.wait_ready(1000)?;

        {
            let _tx_guard = self.tx_lock.lock();
            let req_bytes = request.to_le_bytes();
            let mut attempts = 0u32;
            loop {
                match self.send_compact_fragment(0, &req_bytes, 4) {
                    Ok(()) => break,
                    Err(e) if e == EAGAIN && attempts < 200 => {
                        attempts += 1;
                        // SAFETY: brief sleep while DCP drains TX ring.
                        unsafe { shim::appledrm_subsys_msleep(2) };
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        let reply = {
            let mut st = self.state.lock();
            let mut rem = msecs_to_jiffies(1000);
            loop {
                if let Some(val) = st.control_reply.take() {
                    break val;
                }
                match self.waitq.wait_interruptible_timeout(&mut st, rem) {
                    CondVarTimeoutResult::Woken { jiffies } => rem = jiffies,
                    CondVarTimeoutResult::Timeout => {
                        if let Some(val) = st.control_reply.take() {
                            break val;
                        }
                        pr_warn!(
                            "appledrm: AFK[ep:{:#04x}] retained control {} timed out\n",
                            self.ep,
                            request
                        );
                        return Err(ETIMEDOUT);
                    }
                    CondVarTimeoutResult::Signal { .. } => return Err(ERESTARTSYS),
                }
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
        Ok(())
    }

    /// Quiesces this compact AFK ring for retained engine sleep (`control 2 -> 3`)
    /// without destroying ring allocations or announced service channels.
    pub fn retained_idle(&self) -> Result<()> {
        self.retained_control(2, 3)
    }

    /// Reconnects this compact AFK ring after retained engine wake (`control 4 -> 5`).
    pub fn retained_resume(&self) -> Result<()> {
        self.retained_control(4, 5)
    }

    /// Dispatches one 64-bit RTKit message received on `self.ep`.
    pub fn handle_rtkit_msg(&self, raw: u64) -> Result<()> {
        if (raw >> 48) == (RbepOpcode::InitAck as u64) {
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
                {
                    let mut st = self.state.lock();
                    if let Some(old) = st.buf.take() {
                        self.tx.free_ring(old);
                    }
                    st.buf = Some(ring_buf);
                    st.buf_tag = tag;
                    st.tx_layout = None;
                    st.rx_layout = None;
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
                if st.tx_layout.is_some() && st.rx_layout.is_some() && !st.started {
                    st.started = true;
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
                if st.tx_layout.is_some() && st.rx_layout.is_some() && !st.started {
                    st.started = true;
                    drop(st);
                    self.tx.send(self.ep, RbepOpcode::Start.encode(0))?;
                }
            }
            RbepMessage::InitUnk => {}
            RbepMessage::StartAck => {
                self.ready.store(true, Ordering::Release);
                self.waitq.notify_all();
            }
            RbepMessage::ShutdownAck => {
                self.ready.store(false, Ordering::Release);
            }
            RbepMessage::Recv => {
                self.drain_rx()?;
            }
            RbepMessage::SpaceAvailable => {}
            RbepMessage::WaitForSpace => {
                self.tx
                    .send(self.ep, RbepOpcode::SpaceAvailable.encode(0))?;
            }
        }
        Ok(())
    }

    /// Drains all available queue entries from the RX ring and dispatches them.
    fn drain_rx(&self) -> Result<()> {
        loop {
            let entry = {
                let st = self.state.lock();
                let (buf, rx) = match (st.buf.as_ref(), st.rx_layout) {
                    (Some(b), Some(r)) => (b, r),
                    _ => return Ok(()),
                };
                let mut rptr = buf.read_u32(rx.rptr_offset)? as usize;
                let wptr = buf.read_u32(rx.wptr_offset)? as usize;
                if rptr == wptr {
                    return Ok(());
                }
                if rptr > rx.data_size.saturating_sub(size_of::<QeHeader>()) {
                    return Err(EPROTO);
                }
                fence(Ordering::SeqCst);

                let mut qeh_bytes = [0u8; size_of::<QeHeader>()];
                buf.read_linear(&rx, rptr, &mut qeh_bytes)?;
                // SAFETY: `QeHeader` is 16 bytes of `Le32`.
                let mut qeh: QeHeader = unsafe { ptr::read_unaligned(qeh_bytes.as_ptr().cast()) };
                if qeh.magic.get() != QE_MAGIC_POI {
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
                        return Err(EPROTO);
                    }
                    payload_len = qeh.size.get() as usize;
                    buf.write_u32(rx.rptr_offset, 0)?;
                }

                if rptr + size_of::<QeHeader>() + payload_len > rx.data_size {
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

                (qeh.channel.get(), qeh.ty.get(), payload)
            };

            self.dispatch_qe(entry.0, entry.1, &entry.2)?;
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
                channel: intf_id as u32,
                category: EpicCategory::Report as u8,
                subtype,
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
        let desc_status = desc.status.get();
        let inner = &body[size_of::<CompactEpicDesc>()..];

        let mut call_meta: Option<(u16, u32)> = None;
        if inner.len() >= size_of::<EpicServiceCall>() {
            // SAFETY: `EpicServiceCall` is byte-aligned.
            let call: EpicServiceCall = unsafe { ptr::read_unaligned(inner.as_ptr().cast()) };
            if call.magic.get() == EPIC_SERVICE_CALL_MAGIC {
                call_meta = Some((call.group.get(), call.command.get()));
            }
        }

        let mut st = self.state.lock();
        if let Some(waiter) = st.pending_reply.as_mut() {
            let call_ok = if waiter.service_call {
                call_meta == Some((waiter.group, waiter.command))
            } else {
                true
            };
            if waiter.channel == intf_id as u32 && waiter.req_status == desc_status && call_ok {
                waiter.data.clear();
                let _ = waiter.data.extend_from_slice(inner, GFP_KERNEL);
                waiter.retcode = desc_status;
                waiter.completed = true;
            }
        }
        drop(st);
        self.waitq.notify_all();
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
        // Copy request descriptor status (bytes 0..4) + EpicServiceCall header (bytes 8..72).
        // Leave descriptor word 1 (bytes 4..8) zero — firmware treats it as reply status/IOReturn!
        reply[..4].copy_from_slice(&body[..4]);
        reply[size_of::<CompactEpicDesc>()..min_len]
            .copy_from_slice(&body[size_of::<CompactEpicDesc>()..min_len]);

        let incoming = IncomingEpic {
            channel: intf_id as u32,
            category: EpicCategory::Command as u8,
            subtype: EpicSubtype::StdService as u16,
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
            reply[..4].copy_from_slice(&err_u32);
        }

        let in_n = core::cmp::min(call_size, 32);
        pr_info!(
            "appledrm: AFK[ep:{:#04x}] call intf={} {}:{} status={:#x} sz={} in={:02x?} out={:02x?}\n",
            self.ep,
            intf_id,
            incoming.group,
            incoming.command,
            incoming.tag,
            call_size,
            &call_in[..in_n],
            &reply[min_len..min_len + in_n]
        );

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
            let mut st = self.state.lock();
            if let Some(waiter) = st.pending_reply.as_mut() {
                if waiter.channel == channel && (waiter.req_status == 0 || waiter.req_status == tag)
                {
                    waiter.data.clear();
                    let _ = waiter.data.extend_from_slice(body, GFP_KERNEL);
                    waiter.retcode = 0;
                    waiter.completed = true;
                }
            }
            drop(st);
            self.waitq.notify_all();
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
            channel,
            category,
            subtype,
            group,
            command,
            tag,
            payload,
        };

        if category == EpicCategory::Command as u8 || category == EpicCategory::Notify as u8 {
            let mut reply = KVec::with_capacity(256, GFP_KERNEL)?;
            reply.resize(256, 0, GFP_KERNEL)?;
            if let Ok(reply_len) = self.handler.on_call(&incoming, &mut reply) {
                let _ = self.send_legacy_qe(
                    channel,
                    EpicType::NotifyAck as u32,
                    EpicCategory::Reply as u8,
                    subtype,
                    tag,
                    &reply[..reply_len],
                );
            }
            return Ok(());
        }

        self.handler.on_report(&incoming)
    }

    /// Sends a synchronous `EpicServiceCall` with explicit wire padding (matching
    /// `afk_service_call`) and returns the response payload slice after the 64B header.
    pub fn send_service_call_padded(
        &self,
        channel: u32,
        group: u16,
        command: u32,
        data: &[u8],
        data_pad: usize,
        out_len: usize,
        out_pad: usize,
    ) -> Result<KVec<u8>> {
        let payload_wire = data.len() + data_pad;
        let out_wire = out_len + out_pad;
        let bfr_len = core::cmp::max(payload_wire, out_wire) + size_of::<EpicServiceCall>();

        let mut call = EpicServiceCall::default();
        call.group = Le16::new(group);
        call.command = Le32::new(command);
        call.data_len = Le32::new(payload_wire as u32);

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

        if self.is_compact() {
            let req_status = self.next_tag.fetch_add(1, Ordering::Relaxed) << 8;
            let mut wrapped =
                KVec::with_capacity(size_of::<CompactEpicDesc>() + bfr_len, GFP_KERNEL)?;
            let desc = CompactEpicDesc {
                status: Le32::new(req_status),
                length: Le32::new(bfr_len as u32),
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
                st.pending_reply = Some(PendingReply {
                    channel,
                    req_status,
                    service_call: true,
                    group,
                    command,
                    completed: false,
                    retcode: 0,
                    data: KVec::new(),
                });
            }

            if let Err(e) = self.send_compact(
                channel as u16,
                EpicSubtype::StdService as u8,
                1,
                &wrapped,
            ) {
                self.state.lock().pending_reply = None;
                return Err(e);
            }

            let mut st = self.state.lock();
            let mut rem = msecs_to_jiffies(5000);
            while !st.pending_reply.as_ref().map(|p| p.completed).unwrap_or(true) {
                match self.waitq.wait_interruptible_timeout(&mut st, rem) {
                    CondVarTimeoutResult::Woken { jiffies } => rem = jiffies,
                    CondVarTimeoutResult::Timeout => {
                        st.pending_reply = None;
                        return Err(ETIMEDOUT);
                    }
                    CondVarTimeoutResult::Signal { .. } => {
                        st.pending_reply = None;
                        return Err(ERESTARTSYS);
                    }
                }
            }
            let reply = st.pending_reply.take().ok_or(EIO)?;
            if reply.retcode != req_status {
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
            return Ok(out);
        }

        // Legacy fallback.
        let tag = self.next_tag.fetch_add(1, Ordering::Relaxed);
        self.send_legacy_qe(
            channel,
            EpicType::Command as u32,
            EpicCategory::Command as u8,
            EpicSubtype::StdService as u16,
            tag,
            &bfr,
        )?;
        Ok(KVec::new())
    }

    /// Sends a standard `EpicServiceCall` command on `channel`.
    pub fn send_service_call(
        &self,
        channel: u32,
        group: u16,
        command: u32,
        payload: &[u8],
    ) -> Result<u32> {
        let _ = self.send_service_call_padded(channel, group, command, payload, 0, 0, 0)?;
        Ok(0)
    }

    /// Sends a framed compact EPIC logical message (automatically fragmenting into
    /// `COMPACT_FRAGMENT_SIZE`-byte chunks with optional TX ring drain pacing).
    fn send_compact(&self, intf_id: u16, ty: u8, category: u8, payload: &[u8]) -> Result<()> {
        let total = 8 + size_of::<CompactEpicSubHdr>() + payload.len();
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

            let mut attempts = 0u32;
            loop {
                match self.send_compact_fragment(intf_id, chunk, total as u32) {
                    Ok(()) => break,
                    Err(e) if e == EAGAIN && attempts < 200 => {
                        attempts += 1;
                        // SAFETY: sleep briefly while DCP drains TX ring.
                        unsafe { shim::appledrm_subsys_msleep(2) };
                    }
                    Err(e) => return Err(e),
                }
            }
            offset += chunk_len;

            if self.drain_compact_fragments && offset < total {
                for _ in 0..500 {
                    if self.tx_ring_drained() {
                        break;
                    }
                    // SAFETY: sleep briefly for DCP to consume fragment.
                    unsafe { shim::appledrm_subsys_msleep(1) };
                }
            }
        }
        Ok(())
    }

    fn tx_ring_drained(&self) -> bool {
        let st = self.state.lock();
        let (Some(buf), Some(tx)) = (st.buf.as_ref(), st.tx_layout) else {
            return true;
        };
        fence(Ordering::SeqCst);
        let rptr = buf.read_u32(tx.rptr_offset).unwrap_or(0);
        let wptr = buf.read_u32(tx.wptr_offset).unwrap_or(0);
        rptr == wptr
    }

    fn send_compact_fragment(&self, intf_id: u16, chunk: &[u8], total: u32) -> Result<()> {
        let msg_size = 8 + chunk.len();
        let mut msg = KVec::with_capacity(msg_size, GFP_KERNEL)?;
        msg.resize(msg_size, 0, GFP_KERNEL)?;
        msg[2..4].copy_from_slice(&intf_id.to_le_bytes());
        msg[4..8].copy_from_slice(&total.to_le_bytes());
        msg[8..].copy_from_slice(chunk);

        let notify_word = {
            let mut st = self.state.lock();
            let cseq = st.compact_tx_seq;
            let (buf, tx) = match (st.buf.as_ref(), st.tx_layout) {
                (Some(b), Some(t)) => (b, t),
                _ => return Err(ENODEV),
            };
            fence(Ordering::SeqCst);
            let rptr = buf.read_u32(tx.rptr_offset)? as usize;
            let mut wptr = buf.read_u32(tx.wptr_offset)? as usize;
            let old_wptr = wptr;
            let advance = tx.aligned_entry_size(msg_size)?;

            if advance > tx.data_size {
                return Err(EMSGSIZE);
            }
            if wptr < rptr && advance >= rptr - wptr {
                return Err(EAGAIN);
            }
            if wptr >= rptr {
                let fits_above = advance < tx.data_size - wptr
                    || (advance == tx.data_size - wptr && rptr != 0);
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
            if msg_size > tx.data_size - wptr {
                buf.write_linear(&tx, 0, qeh_bytes)?;
                wptr = size_of::<QeHeader>();
            }
            buf.write_linear(&tx, wptr, &msg)?;

            let end = wptr + msg_size;
            let rem = end % tx.block_size;
            let mut next_wptr = if rem == 0 { end } else { end + (tx.block_size - rem) };
            if next_wptr >= tx.data_size {
                next_wptr = 0;
            }

            fence(Ordering::SeqCst);
            buf.write_u32(tx.wptr_offset, next_wptr as u32)?;
            fence(Ordering::SeqCst);
            st.compact_tx_seq = cseq.wrapping_add(1);

            let payload_bits = (((rptr & 0xffff) as u64) << 32)
                | (((next_wptr & 0xffff) as u64) << 16)
                | ((old_wptr & 0xffff) as u64);
            RbepOpcode::Recv.encode(payload_bits)
        };

        self.tx.send(self.ep, notify_word)
    }

    /// Writes a legacy EPIC packet into the TX ring and notifies DCP via `RBEP_SEND`.
    fn send_legacy_qe(
        &self,
        channel: u32,
        qe_type: u32,
        category: u8,
        subtype: u16,
        tag: u32,
        payload: &[u8],
    ) -> Result<()> {
        let new_wptr = {
            let st = self.state.lock();
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
            let hdr = LegacyEpicHdr {
                version: 2,
                seq: Le16::new(seq),
                pad: 0,
                unk: Le32::new(0),
                timestamp: Le64::new(0),
            };
            let sub = LegacyEpicSubHdr {
                length: Le32::new(payload.len() as u32),
                version: 4,
                category,
                ty: Le16::new(subtype),
                timestamp: Le64::new(0),
                tag: Le16::new(tag as u16),
                unk: Le16::new(0),
                inline_len: Le32::new(payload.len() as u32),
            };
            let mut frame = KVec::with_capacity(
                size_of::<LegacyEpicHdr>() + size_of::<LegacyEpicSubHdr>() + payload.len(),
                GFP_KERNEL,
            )?;
            // SAFETY: legacy headers are fully initialized packed wire structs.
            unsafe {
                frame.extend_from_slice(
                    core::slice::from_raw_parts(
                        (&hdr as *const LegacyEpicHdr).cast::<u8>(),
                        size_of::<LegacyEpicHdr>(),
                    ),
                    GFP_KERNEL,
                )?;
                frame.extend_from_slice(
                    core::slice::from_raw_parts(
                        (&sub as *const LegacyEpicSubHdr).cast::<u8>(),
                        size_of::<LegacyEpicSubHdr>(),
                    ),
                    GFP_KERNEL,
                )?;
            }
            frame.extend_from_slice(payload, GFP_KERNEL)?;

            let (buf, tx) = match (st.buf.as_ref(), st.tx_layout) {
                (Some(b), Some(t)) => (b, t),
                _ => return Err(ENODEV),
            };
            let mut wptr = buf.read_u32(tx.wptr_offset)? as usize;
            let qeh = QeHeader {
                magic: Le32::new(QE_MAGIC_POI),
                size: Le32::new(frame.len() as u32),
                channel: Le32::new(channel),
                ty: Le32::new(qe_type),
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
            if frame.len() > tx.data_size - wptr {
                buf.write_linear(&tx, 0, qeh_bytes)?;
                wptr = size_of::<QeHeader>();
            }
            buf.write_linear(&tx, wptr, &frame)?;
            let end = wptr + frame.len();
            let rem = end % tx.block_size;
            let mut next_wptr = if rem == 0 { end } else { end + (tx.block_size - rem) };
            if next_wptr >= tx.data_size {
                next_wptr = 0;
            }
            fence(Ordering::SeqCst);
            buf.write_u32(tx.wptr_offset, next_wptr as u32)?;
            next_wptr as u32
        };

        self.tx.send(self.ep, RbepMessage::encode_send(new_wptr))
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
