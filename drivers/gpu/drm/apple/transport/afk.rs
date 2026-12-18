// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Rust AFK / EPIC ringbuffer endpoint transport built directly on
//! `kernel::soc::apple::afk`.
//!
//! Replaces the 2,165-line C `afk.c` with bounds-checked, single-copy ring
//! operations supporting both legacy EPIC and compact fragmented EPIC framing.

use core::mem::size_of;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};

use kernel::prelude::*;
use kernel::soc::apple::afk::{
    CompactEpicDesc, CompactEpicHdr, CompactEpicSubHdr, CompactFragmentState, EpicCategory,
    EpicServiceCall, EpicSubtype, EpicType, FragmentProgress, Le16, Le32, Le64, LegacyEpicCmd,
    LegacyEpicHdr, LegacyEpicSubHdr, QeHeader, RbepMessage, RbepOpcode, RingLayout,
    COMPACT_FRAGMENT_SIZE, EPIC_SERVICE_CALL_MAGIC, MAX_CHANNELS, QE_MAGIC_POI,
};
use kernel::sync::{Arc, CondVar, Mutex};

use crate::engine::os_parser::parse_epic_announce;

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

    /// Copies bytes out of the circular ring data region starting at `ring_off`.
    pub fn read_ring(&self, layout: &RingLayout, ring_off: usize, dst: &mut [u8]) -> Result<()> {
        if dst.len() > layout.data_size {
            return Err(EMSGSIZE);
        }
        let start = ring_off % layout.data_size;
        let first = core::cmp::min(dst.len(), layout.data_size - start);
        let base = layout.data_offset;
        if base + layout.data_size > self.size {
            return Err(EINVAL);
        }
        // SAFETY: bounds checked against `layout.data_size` and `self.size`.
        unsafe {
            ptr::copy_nonoverlapping(self.cpu_ptr.add(base + start), dst.as_mut_ptr(), first);
            if first < dst.len() {
                ptr::copy_nonoverlapping(
                    self.cpu_ptr.add(base),
                    dst.as_mut_ptr().add(first),
                    dst.len() - first,
                );
            }
        }
        Ok(())
    }

    /// Copies bytes into the circular ring data region starting at `ring_off`.
    pub fn write_ring(&self, layout: &RingLayout, ring_off: usize, src: &[u8]) -> Result<()> {
        if src.len() > layout.data_size {
            return Err(EMSGSIZE);
        }
        let start = ring_off % layout.data_size;
        let first = core::cmp::min(src.len(), layout.data_size - start);
        let base = layout.data_offset;
        if base + layout.data_size > self.size {
            return Err(EINVAL);
        }
        // SAFETY: bounds checked against `layout.data_size` and `self.size`.
        unsafe {
            ptr::copy_nonoverlapping(src.as_ptr(), self.cpu_ptr.add(base + start), first);
            if first < src.len() {
                ptr::copy_nonoverlapping(
                    src.as_ptr().add(first),
                    self.cpu_ptr.add(base),
                    src.len() - first,
                );
            }
        }
        Ok(())
    }
}

/// Decoded service announcement metadata received over AFK/EPIC.
#[derive(Clone, Debug)]
pub struct AnnouncedService {
    /// Logical EPIC channel (legacy) or compact interface ID.
    pub channel: u32,
    /// Unit index (e.g. DPTX port 0/1).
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
    /// Request tag echoed back on reply.
    pub tag: u32,
    /// Payload slice.
    pub payload: &'a [u8],
}

/// Callback trait implemented by each DCP endpoint consumer (`system`, `dptx`,
/// `av`, `dpavserv`, `iboot`, and generic compact aux endpoints).
pub trait AfkEndpointHandler: Send + Sync {
    /// Called when firmware announces a service on this endpoint.
    ///
    /// Return `true` to automatically send `Start` for this service (normal case),
    /// or `false` to leave it announced-but-unstarted (`defer_start`).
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
    /// Write any reply bytes into `reply_out` and return the reply length.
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

/// Internal ring + reassembly state guarded by [`AfkEndpoint::state`].
struct AfkRingState {
    buf: Option<AfkRingBuffer>,
    buf_tag: u16,
    tx_layout: Option<RingLayout>,
    rx_layout: Option<RingLayout>,
    compact: bool,
    started: bool,
    tx_seq: u16,
    compact_tx_seq: u8,
    frag_state: CompactFragmentState,
    frag_buf: Option<KVec<u8>>,
    /// Active reply waiter slot (channel, expected_tag, reply payload).
    pending_reply: Option<PendingReply>,
}

struct PendingReply {
    channel: u32,
    tag: u32,
    completed: bool,
    status: u32,
    data: KVec<u8>,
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
    /// Monotonic command tag generator.
    next_tag: AtomicU32,
    /// Cached sequence counter for legacy headers.
    next_seq: AtomicU16,
    /// Transport sink back to owning `DcpEngine`.
    tx: Arc<dyn RtkitTx>,
    /// Endpoint-specific service handler.
    handler: Arc<dyn AfkEndpointHandler>,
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
            tx_seq: 0,
            compact_tx_seq: 0,
            frag_state: CompactFragmentState::new(),
            frag_buf: None,
            pending_reply: None,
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

    /// Initiates the RBEP handshake (`RBEP_INIT`) after `rtkit.start_endpoint(ep)`.
    pub fn start(&self) -> Result<()> {
        self.tx.send(self.ep, RbepOpcode::Init.encode(0))
    }

    /// Requests graceful RBEP shutdown (`RBEP_SHUTDOWN`) prior to engine retirement.
    pub fn shutdown(&self) -> Result<()> {
        self.ready.store(false, Ordering::Release);
        self.tx.send(self.ep, RbepOpcode::Shutdown.encode(0))
    }

    /// Dispatches one 64-bit RTKit message received on `self.ep`.
    pub fn handle_rtkit_msg(&self, raw: u64) -> Result<()> {
        // Firmware replies `RBEP_INIT_ACK` (`0xa0`) to our `RBEP_INIT` (`0x80`).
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
                let mut st = self.state.lock();
                let (buf, rx) = match (st.buf.as_ref(), st.rx_layout) {
                    (Some(b), Some(r)) => (b, r),
                    _ => return Ok(()),
                };
                let rptr = buf.read_u32(rx.rptr_offset)? as usize;
                let wptr = buf.read_u32(rx.wptr_offset)? as usize;
                if rptr == wptr {
                    return Ok(());
                }
                if rptr >= rx.data_size || wptr >= rx.data_size {
                    return Err(EPROTO);
                }

                // Read 16-byte queue entry header cleanly in one copy.
                let mut qeh_bytes = [0u8; size_of::<QeHeader>()];
                buf.read_ring(&rx, rptr, &mut qeh_bytes)?;
                // SAFETY: `QeHeader` is `#[repr(C)]` of `Le32` fields (all bit patterns valid).
                let qeh: QeHeader = unsafe { ptr::read_unaligned(qeh_bytes.as_ptr().cast()) };

                if qeh.magic.get() != QE_MAGIC_POI {
                    return Err(EPROTO);
                }
                let payload_len = qeh.size.get() as usize;
                let entry_size = rx.aligned_entry_size(payload_len)?;
                if entry_size > rx.data_size {
                    return Err(EMSGSIZE);
                }

                let mut payload = KVec::with_capacity(payload_len, GFP_KERNEL)?;
                payload.resize(payload_len, 0, GFP_KERNEL)?;
                buf.read_ring(&rx, rptr + size_of::<QeHeader>(), &mut payload)?;

                let next_rptr = (rptr + entry_size) % rx.data_size;
                buf.write_u32(rx.rptr_offset, next_rptr as u32)?;

                let channel = qeh.channel.get();
                let ty = qeh.ty.get();
                if ty == 0 && payload_len >= size_of::<CompactEpicHdr>() {
                    // Detect compact EPIC endpoints from incoming compact header layout.
                    if channel >= 0x1000_0000 {
                        st.compact = true;
                    }
                }
                (channel, ty, payload, st.compact)
            };

            self.dispatch_qe(entry.0, entry.1, &entry.2, entry.3)?;
        }
    }

    fn dispatch_qe(&self, channel: u32, _ty: u32, payload: &[u8], compact: bool) -> Result<()> {
        if compact {
            return self.dispatch_compact(channel, payload);
        }
        self.dispatch_legacy(channel, payload)
    }

    fn dispatch_legacy(&self, channel: u32, payload: &[u8]) -> Result<()> {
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
            if let Some(svc) = parse_announcement(channel, body, false) {
                let _auto_start = self.handler.on_announce(&svc);
            }
            return Ok(());
        }
        if subtype == EpicSubtype::Teardown as u16 {
            self.handler.on_teardown(channel);
            return Ok(());
        }
        self.route_service_message(channel, category, subtype, tag, body)
    }

    fn dispatch_compact(&self, channel: u32, payload: &[u8]) -> Result<()> {
        if payload.len() < 8 {
            return Err(EPROTO);
        }
        let seq = payload[0];
        let intf_id = u16::from_le_bytes([payload[2], payload[3]]);
        let total = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
        let frag_payload = &payload[8..];

        let assembled = {
            let mut st = self.state.lock();
            let prog = st
                .frag_state
                .accept(intf_id, seq, total, frag_payload.len() as u32)?;
            if st.frag_buf.is_none() {
                let mut v = KVec::with_capacity(total as usize, GFP_KERNEL)?;
                v.extend_from_slice(frag_payload, GFP_KERNEL)?;
                st.frag_buf = Some(v);
            } else if let Some(v) = st.frag_buf.as_mut() {
                v.extend_from_slice(frag_payload, GFP_KERNEL)?;
            }
            match prog {
                FragmentProgress::Collecting => return Ok(()),
                FragmentProgress::Complete => {
                    st.frag_state.reset();
                    st.frag_buf.take().ok_or(EPROTO)?
                }
            }
        };

        // First 8 bytes of logical compact message are timestamp, followed by CompactEpicSubHdr.
        let hdr_len = 8 + size_of::<CompactEpicSubHdr>();
        if assembled.len() < hdr_len {
            return Err(EPROTO);
        }
        // SAFETY: `CompactEpicSubHdr` is byte-aligned `u8`/`Le32`.
        let sub: CompactEpicSubHdr =
            unsafe { ptr::read_unaligned(assembled.as_ptr().add(8).cast()) };
        let body = &assembled[hdr_len..];
        let subtype = sub.ty as u16;
        let category = sub.category;

        // Compact EPIC categories (M4 26.6 / M5 27.3):
        //   cat=0, ty=0x11 -> service announce (init)
        //   cat=1, ty=0xc0 -> inbound std-service call (reply uses cat=2)
        //   cat=2          -> reply to host command
        //   cat=0, ty=0xc0 -> asynchronous report
        if category == 0 && subtype == 0x11 {
            if let Some(svc) = parse_announcement(channel, body, true) {
                let _auto_start = self.handler.on_announce(&svc);
            }
            return Ok(());
        }
        if category == 0 && subtype == EpicSubtype::Teardown as u16 {
            self.handler.on_teardown(channel);
            return Ok(());
        }

        if category == 2 {
            let mut st = self.state.lock();
            if let Some(waiter) = st.pending_reply.as_mut() {
                if waiter.channel == channel {
                    waiter.data.clear();
                    waiter.data.extend_from_slice(body, GFP_KERNEL)?;
                    waiter.status = 0;
                    waiter.completed = true;
                }
            }
            drop(st);
            self.waitq.notify_all();
            return Ok(());
        }

        let (tag, inner) = if body.len() >= size_of::<CompactEpicDesc>() {
            // SAFETY: `CompactEpicDesc` is byte-aligned `Le32` fields.
            let desc: CompactEpicDesc = unsafe { ptr::read_unaligned(body.as_ptr().cast()) };
            let len = desc.length.get() as usize;
            let rest = &body[size_of::<CompactEpicDesc>()..];
            let slice = if len <= rest.len() { &rest[..len] } else { rest };
            (desc.status.get(), slice)
        } else {
            (0, body)
        };

        let mapped_cat = if category == 1 {
            EpicCategory::Command as u8
        } else {
            EpicCategory::Report as u8
        };
        self.route_service_message(channel, mapped_cat, subtype, tag, inner)
    }

    fn route_service_message(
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
                if waiter.channel == channel && (waiter.tag == 0 || waiter.tag == tag) {
                    waiter.data.clear();
                    waiter.data.extend_from_slice(body, GFP_KERNEL)?;
                    waiter.status = 0;
                    waiter.completed = true;
                }
            }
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

        if category == EpicCategory::Command as u8 {
            let mut reply = KVec::with_capacity(256, GFP_KERNEL)?;
            reply.resize(256, 0, GFP_KERNEL)?;
            if let Ok(reply_len) = self.handler.on_call(&incoming, &mut reply) {
                let _ = self.send_raw_qe(
                    channel,
                    EpicType::Reply as u32,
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

    /// Sends a standard `EpicServiceCall` command on `channel`.
    pub fn send_service_call(
        &self,
        channel: u32,
        group: u16,
        command: u32,
        payload: &[u8],
    ) -> Result<u32> {
        let mut call = EpicServiceCall::default();
        call.group = Le16::new(group);
        call.command = Le32::new(command);
        call.data_len = Le32::new(payload.len() as u32);

        let mut buf = KVec::with_capacity(size_of::<EpicServiceCall>() + payload.len(), GFP_KERNEL)?;
        // SAFETY: `EpicServiceCall` is fully initialized with no padding holes.
        let hdr_bytes = unsafe {
            core::slice::from_raw_parts(
                (&call as *const EpicServiceCall).cast::<u8>(),
                size_of::<EpicServiceCall>(),
            )
        };
        buf.extend_from_slice(hdr_bytes, GFP_KERNEL)?;
        buf.extend_from_slice(payload, GFP_KERNEL)?;

        let tag = self.next_tag.fetch_add(1, Ordering::Relaxed);
        self.send_raw_qe(
            channel,
            EpicType::Command as u32,
            EpicCategory::Command as u8,
            EpicSubtype::StdService as u16,
            tag,
            &buf,
        )?;
        Ok(tag)
    }

    /// Writes a framed packet into the TX ring and notifies DCP via `RBEP_SEND`.
    pub fn send_raw_qe(
        &self,
        channel: u32,
        qe_type: u32,
        category: u8,
        subtype: u16,
        tag: u32,
        payload: &[u8],
    ) -> Result<()> {
        let new_wptr = {
            let mut st = self.state.lock();
            let compact = st.compact;
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);

            let mut frame = KVec::new();
            if compact {
                let logical_len = 8 + size_of::<CompactEpicSubHdr>() + size_of::<CompactEpicDesc>() + payload.len();
                let cseq = st.compact_tx_seq;
                st.compact_tx_seq = cseq.wrapping_add(1);
                let hdr = CompactEpicHdr {
                    seq: cseq,
                    flags: 0,
                    intf_id: Le16::new(channel as u16),
                    length: Le32::new(logical_len as u32),
                    timestamp: Le64::new(0),
                };
                let sub = CompactEpicSubHdr {
                    ty: subtype as u8,
                    category,
                    unk: 0,
                    flags: 0,
                    reserved: Le32::new(0),
                };
                let desc = CompactEpicDesc {
                    status: Le32::new(tag),
                    length: Le32::new(payload.len() as u32),
                };
                // SAFETY: all compact headers are fully initialized packed wire structs.
                unsafe {
                    frame.extend_from_slice(
                        core::slice::from_raw_parts((&hdr as *const CompactEpicHdr).cast::<u8>(), size_of::<CompactEpicHdr>()),
                        GFP_KERNEL,
                    )?;
                    frame.extend_from_slice(
                        core::slice::from_raw_parts((&sub as *const CompactEpicSubHdr).cast::<u8>(), size_of::<CompactEpicSubHdr>()),
                        GFP_KERNEL,
                    )?;
                    frame.extend_from_slice(
                        core::slice::from_raw_parts((&desc as *const CompactEpicDesc).cast::<u8>(), size_of::<CompactEpicDesc>()),
                        GFP_KERNEL,
                    )?;
                }
                frame.extend_from_slice(payload, GFP_KERNEL)?;
                let _ = (COMPACT_FRAGMENT_SIZE, self.drain_compact_fragments);
            } else {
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
                // SAFETY: legacy headers are fully initialized packed wire structs.
                unsafe {
                    frame.extend_from_slice(
                        core::slice::from_raw_parts((&hdr as *const LegacyEpicHdr).cast::<u8>(), size_of::<LegacyEpicHdr>()),
                        GFP_KERNEL,
                    )?;
                    frame.extend_from_slice(
                        core::slice::from_raw_parts((&sub as *const LegacyEpicSubHdr).cast::<u8>(), size_of::<LegacyEpicSubHdr>()),
                        GFP_KERNEL,
                    )?;
                }
                frame.extend_from_slice(payload, GFP_KERNEL)?;
            }

            let (buf, tx) = match (st.buf.as_ref(), st.tx_layout) {
                (Some(b), Some(t)) => (b, t),
                _ => return Err(ENODEV),
            };
            let entry_size = tx.aligned_entry_size(frame.len())?;
            if entry_size >= tx.data_size {
                return Err(EMSGSIZE);
            }

            let rptr = buf.read_u32(tx.rptr_offset)? as usize;
            let wptr = buf.read_u32(tx.wptr_offset)? as usize;
            let used = if wptr >= rptr {
                wptr - rptr
            } else {
                tx.data_size - rptr + wptr
            };
            if tx.data_size - used <= entry_size {
                return Err(ENOSPC);
            }

            let qeh = QeHeader {
                magic: Le32::new(QE_MAGIC_POI),
                size: Le32::new(frame.len() as u32),
                channel: Le32::new(channel),
                ty: Le32::new(qe_type),
            };
            // SAFETY: `QeHeader` is 16 bytes of initialized `Le32`.
            let qeh_bytes = unsafe {
                core::slice::from_raw_parts((&qeh as *const QeHeader).cast::<u8>(), size_of::<QeHeader>())
            };
            buf.write_ring(&tx, wptr, qeh_bytes)?;
            buf.write_ring(&tx, wptr + size_of::<QeHeader>(), &frame)?;

            let next_wptr = (wptr + entry_size) % tx.data_size;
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

/// Extracts service metadata from a standard (`0xd3` dict) or ASCII AFK announcement blob.
fn parse_announcement(channel: u32, body: &[u8], compact: bool) -> Option<AnnouncedService> {
    // First try DCP's standard `0xd3` serialized dictionary (`EPICName` / `EPICUnit`).
    if let Ok(parsed) = parse_epic_announce(body) {
        return Some(AnnouncedService {
            channel,
            unit: parsed.unit,
            name: parsed.name,
            name_len: parsed.name_len,
            compact,
        });
    }
    // Fallback for plain ASCII announcements (32-byte NUL-terminated name).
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
        compact,
    })
}

/// Keep unused legacy command struct import visible for follow-up legacy DMA commands if needed.
const _: usize = size_of::<LegacyEpicCmd>() + MAX_CHANNELS;
