// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Zero-trust IOMFB shared-memory RPC engine.
//!
//! Manages the 6 IOMFB RPC contexts (`CB`, `CMD`, `ASYNC`, `OOBCB`, `OOBCMD`,
//! `OOBASYNC`), up to 8 nested call-stack frames per channel, strict shared
//! memory bounds validation, single-copy deserialization out of WC shmem
//! (eliminating firmware TOCTOU / double-fetch bugs), and typed outbound/inbound
//! dispatch tables with human-readable C++ method and callback names.

use core::mem::size_of;
use kernel::prelude::*;

use crate::wire::{parse_cb_tag, reverse_tag, IomfbMethod, Le32, WireRead, WireWrite};

/// Fixed IOMFB shared memory window size (1 MiB).
pub(crate) const SHMEM_SIZE: usize = 0x10_0000;

/// Packet offset alignment inside each IOMFB shmem context region.
pub(crate) const PACKET_ALIGNMENT: usize = 0x40;

/// Maximum nested RPC call depth on a single channel.
pub(crate) const MAX_CALL_DEPTH: usize = 8;

/// Size of each half-region inside `SHMEM_SIZE` (`0x8000` bytes).
pub(crate) const REGION_SIZE: usize = 0x8000;

/// IOMFB RTKit endpoint message types (bits 3..0).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u8)]
pub(crate) enum MessageType {
    /// Host -> FW: register shmem DVA.
    SetShmem = 0,
    /// Bidirectional: RPC message or ACK.
    Msg = 2,
}

/// IOMFB RPC execution contexts (bits 11..8).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u8)]
pub(crate) enum ContextId {
    /// Callback context.
    Cb = 0,
    /// Synchronous command context.
    Cmd = 2,
    /// Asynchronous callback context.
    Async = 3,
    /// Out-of-band callback context.
    OobCb = 4,
    /// Out-of-band command context.
    OobCmd = 6,
    /// Out-of-band asynchronous callback context.
    OobAsync = 7,
}

impl ContextId {
    /// Decodes a raw 4-bit context field from an RTKit message.
    pub(crate) const fn from_raw(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Cb),
            2 => Some(Self::Cmd),
            3 => Some(Self::Async),
            4 => Some(Self::OobCb),
            6 => Some(Self::OobCmd),
            7 => Some(Self::OobAsync),
            _ => None,
        }
    }

    /// Human-readable short context label for call-stack traces.

    /// TX shmem base offset for host-submitted calls on this context.
    pub(crate) const fn tx_offset(self) -> Option<usize> {
        match self {
            Self::Cb | Self::Cmd => Some(0x00000),
            Self::OobCb | Self::OobCmd => Some(0x08000),
            Self::Async | Self::OobAsync => None,
        }
    }

    /// RX shmem base offset for firmware-initiated callbacks / ACKs.
    pub(crate) const fn rx_offset(self) -> usize {
        match self {
            Self::Async => 0x40000,
            Self::OobAsync => 0x48000,
            Self::Cb => 0x60000,
            Self::OobCb => 0x68000,
            Self::Cmd => 0x00000,
            Self::OobCmd => 0x08000,
        }
    }

    /// Dense array index `0..6` for channel tables.
    pub(crate) const fn idx(self) -> usize {
        match self {
            Self::Cb => 0,
            Self::Cmd => 1,
            Self::Async => 2,
            Self::OobCb => 3,
            Self::OobCmd => 4,
            Self::OobAsync => 5,
        }
    }
}

/// Decoded 64-bit RTKit message on `IOMFB_ENDPOINT` (`0x37`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum IomfbRtkitMsg {
    /// Firmware signaled IOMFB is initialized and ready for startup.
    Initialized,
    /// RPC callback or ACK referencing a shmem slice.
    Rpc {
        /// Context channel.
        ctx: ContextId,
        /// Byte offset within the context's shmem region.
        offset: u16,
        /// Byte length of the packet (`header + in_len + out_len`).
        length: u32,
        /// `true` for ACK of a host call; `false` for firmware->host callback.
        ack: bool,
    },
}

impl IomfbRtkitMsg {
    /// Encodes `IOMFB_MESSAGE_TYPE_SET_SHMEM` (`flag=4`, DVA in bits 63..16).
    #[inline]
    pub(crate) const fn encode_set_shmem(dart_va: u64) -> u64 {
        (MessageType::SetShmem as u64) | (4u64 << 4) | (dart_va << 16)
    }

    /// Encodes an RPC command notification word.
    #[inline]
    pub(crate) const fn encode_msg(ctx: ContextId, length: u32, offset: u16) -> u64 {
        (MessageType::Msg as u64)
            | ((ctx as u64) << 8)
            | ((offset as u64) << 16)
            | ((length as u64) << 32)
    }

    /// Encodes an RPC callback acknowledgement word.
    #[inline]
    pub(crate) const fn encode_ack(ctx: ContextId) -> u64 {
        Self::encode_msg(ctx, 0, 0) | (1u64 << 6)
    }

    /// Decodes an untrusted 64-bit RTKit message from firmware.
    pub(crate) fn decode(raw: u64) -> Result<Self> {
        let ty = (raw & 0xf) as u8;
        match ty {
            1 => Ok(Self::Initialized),
            2 => {
                let ctx = ContextId::from_raw(((raw >> 8) & 0xf) as u8).ok_or(EPROTO)?;
                let ack = ((raw >> 6) & 1) != 0;
                let offset = ((raw >> 16) & 0xffff) as u16;
                let length = (raw >> 32) as u32;
                Ok(Self::Rpc {
                    ctx,
                    offset,
                    length,
                    ack,
                })
            }
            _ => Err(EPROTO),
        }
    }
}

/// 12-byte IOMFB packet header placed at the start of every shmem RPC frame.
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct PacketHeader {
    /// Fourcc tag in reversed wire byte order (e.g. `b"704A"` for `"A407"`).
    pub(crate) tag: [u8; 4],
    /// Input payload length in bytes.
    pub(crate) in_len: Le32,
    /// Output payload length in bytes.
    pub(crate) out_len: Le32,
}

const _: () = assert!(size_of::<PacketHeader>() == 12);

unsafe impl WireRead for PacketHeader {}
unsafe impl WireWrite for PacketHeader {}

/// Transport-level quirks parameterized per chip backend (no `#ifdef`s).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct RpcQuirks {
    /// On Neo (`t8140`) 26.6, ACKs repeat the context with `offset = 0`; the
    /// reply pointer must be recovered from the saved TX stack entry rather
    /// than `rx_base + offset + header + in_len`.
    pub(crate) ack_uses_saved_output_ptr: bool,
    /// Callback tags whose shmem output buffer must NOT be zeroed prior to
    /// invoking the handler (e.g. Neo `D575` hotplug notification).
    pub(crate) preserve_out_tags: &'static [u16],
}

impl RpcQuirks {
    /// Standard IOMFB transport behavior.
    pub(crate) const STANDARD: Self = Self {
        ack_uses_saved_output_ptr: false,
        preserve_out_tags: &[],
    };

    /// A18 Pro / MacBook Neo (`t8140`) 26.6.2 quirks.
    pub(crate) const T8140: Self = Self {
        ack_uses_saved_output_ptr: true,
        preserve_out_tags: &[575],
    };

    /// Returns `true` if `tag` must keep its incoming output bytes untouched.
    pub(crate) fn preserves_output(&self, tag: u16) -> bool {
        self.preserve_out_tags.contains(&tag)
    }
}

/// Action returned by an inbound callback handler.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum CallbackAction {
    /// Immediately send `dcpep_ack(ctx)` and pop this callback frame.
    AckNow,
    /// Handler initiated a nested outbound RPC and will ACK once it unwinds.
    DeferAck,
}

/// Entry in a chip backend's internal `Dxxx` callback dispatch table.
pub(crate) struct CallbackEntry<H> {
    /// Numeric callback ID (`0..=999`, e.g. `452` for `"D452"`).
    pub(crate) tag: u16,
    /// Human-readable C++ callback name (e.g. `"IOMFB_AP::map_physical"`).
    pub(crate) name: &'static str,
    /// Handler receiving `(host, tag, in_bytes, out_bytes)`.
    pub(crate) invoke: fn(&mut H, u16, &[u8], &mut [u8]) -> Result<CallbackAction>,
}

impl<H> Copy for CallbackEntry<H> {}
impl<H> Clone for CallbackEntry<H> {
    fn clone(&self) -> Self {
        *self
    }
}

/// Creates a typed, zero-trust callback entry that:
/// 1. Validates `raw_in.len() == size_of::<Req>()` and `raw_out.len() == size_of::<Resp>()`,
/// 2. Copies `Req` out of shared memory in a single pass (preventing TOCTOU),
/// 3. Invokes `f(host, req) -> Result<Resp>`, and
/// 4. Serializes `Resp` into `raw_out` and returns [`CallbackAction::AckNow`].
#[macro_export]
macro_rules! typed_cb {
    ($tag:expr, $name:expr, $req:ty => $resp:ty, $handler:path) => {
        $crate::iomfb_rpc::CallbackEntry {
            tag: $tag,
            name: $name,
            invoke: |host, _tag, raw_in, raw_out| {
                let req = <$req as $crate::wire::WireRead>::read_from_slice(raw_in)?;
                let resp: $resp = $handler(host, req)?;
                <$resp as $crate::wire::WireWrite>::write_to_slice(&resp, raw_out)?;
                Ok($crate::iomfb_rpc::CallbackAction::AckNow)
            },
        }
    };
}

/// Creates a callback entry for handlers that inspect raw slices and may defer
/// ACK to run nested outbound calls (e.g. `D121` `boot_1`, `D582` `create_dfb`).
pub(crate) const fn raw_cb<H>(
    tag: u16,
    name: &'static str,
    invoke: fn(&mut H, u16, &[u8], &mut [u8]) -> Result<CallbackAction>,
) -> CallbackEntry<H> {
    CallbackEntry { tag, name, invoke }
}

/// Stub callback that ACKs immediately leaving output zeroed (`trampoline_nop`).
pub(crate) const fn const_cb_nop<H>(tag: u16, name: &'static str) -> CallbackEntry<H> {
    CallbackEntry {
        tag,
        name,
        invoke: |_host, _tag, _raw_in, _raw_out| Ok(CallbackAction::AckNow),
    }
}

/// Stub callback returning `u8(1)` (`trampoline_true`).
pub(crate) const fn const_cb_true<H>(tag: u16, name: &'static str) -> CallbackEntry<H> {
    CallbackEntry {
        tag,
        name,
        invoke: |_host, _tag, _raw_in, raw_out| {
            if let Some(first) = raw_out.first_mut() {
                *first = 1;
            }
            Ok(CallbackAction::AckNow)
        },
    }
}

/// Stub callback returning `u8(0)` (`trampoline_false`).
pub(crate) const fn const_cb_false<H>(tag: u16, name: &'static str) -> CallbackEntry<H> {
    CallbackEntry {
        tag,
        name,
        invoke: |_host, _tag, _raw_in, raw_out| {
            if let Some(first) = raw_out.first_mut() {
                *first = 0;
            }
            Ok(CallbackAction::AckNow)
        },
    }
}

/// Stub callback returning `u32(0)` (`trampoline_zero`).
pub(crate) const fn const_cb_zero<H>(tag: u16, name: &'static str) -> CallbackEntry<H> {
    CallbackEntry {
        tag,
        name,
        invoke: |_host, _tag, _raw_in, raw_out| {
            let n = raw_out.len().min(4);
            raw_out[..n].fill(0);
            Ok(CallbackAction::AckNow)
        },
    }
}

/// Metadata recorded on the per-channel RPC call stack for one in-flight frame.
#[derive(Copy, Clone)]
pub(crate) struct CallFrame {
    /// Human-order ASCII tag (`b"A407"`, `b"D452"`, etc.).
    pub(crate) tag: [u8; 4],
    /// End offset of this packet inside its shmem region (aligned to 0x40).
    pub(crate) end_offset: u16,
    /// Byte offset inside `SHMEM_SIZE` where this frame's output payload lives.
    pub(crate) output_shmem_offset: usize,
    /// Expected output byte length for ACK verification.
    pub(crate) expected_out_len: usize,
}

impl CallFrame {
    const EMPTY: Self = Self {
        tag: [0; 4],
        end_offset: 0,
        output_shmem_offset: 0,
        expected_out_len: 0,
    };
}

/// Per-context call stack (depth up to [`MAX_CALL_DEPTH`]).
pub(crate) struct ChannelStack {
    frames: [CallFrame; MAX_CALL_DEPTH],
    depth: u8,
}

impl ChannelStack {
    /// Creates an empty call stack.
    pub(crate) const fn new() -> Self {
        Self {
            frames: [CallFrame::EMPTY; MAX_CALL_DEPTH],
            depth: 0,
        }
    }

    /// Returns `true` if a command is currently in flight on this channel.
    #[inline]
    pub(crate) const fn is_busy(&self) -> bool {
        self.depth != 0
    }

    /// Returns the starting byte offset for the next packet pushed onto this channel.
    #[inline]
    pub(crate) fn next_packet_offset(&self) -> u16 {
        if self.depth == 0 {
            0
        } else {
            self.frames[(self.depth - 1) as usize].end_offset
        }
    }

    /// Pushes a new frame onto the stack, rejecting overflow cleanly.
    pub(crate) fn push(&mut self, frame: CallFrame) -> Result<u8> {
        let d = self.depth as usize;
        if d >= MAX_CALL_DEPTH {
            return Err(EBUSY);
        }
        self.frames[d] = frame;
        self.depth += 1;
        Ok(d as u8)
    }

    /// Pops the top frame from the stack.
    pub(crate) fn pop(&mut self) -> Result<CallFrame> {
        if self.depth == 0 {
            return Err(EPROTO);
        }
        self.depth -= 1;
        let d = self.depth as usize;
        let frame = self.frames[d];
        self.frames[d] = CallFrame::EMPTY;
        Ok(frame)
    }

    /// Returns the innermost in-flight frame without removing it.
    pub(crate) fn top(&self) -> Option<&CallFrame> {
        match self.depth {
            0 => None,
            d => Some(&self.frames[(d - 1) as usize]),
        }
    }
}

/// Validated byte ranges for a single packet inside `SHMEM_SIZE`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct ValidatedPacket {
    /// Numeric callback tag `0..=999` (if `Dxxx`).
    pub(crate) cb_tag: Option<u16>,
    /// Raw wire tag bytes.
    pub(crate) wire_tag: [u8; 4],
    /// Offset of input payload inside `SHMEM_SIZE`.
    pub(crate) in_offset: usize,
    /// Input payload byte length.
    pub(crate) in_len: usize,
    /// Offset of output payload inside `SHMEM_SIZE`.
    pub(crate) out_offset: usize,
    /// Output payload byte length.
    pub(crate) out_len: usize,
    /// Aligned end offset within the context's `0x8000`-byte region.
    pub(crate) next_region_offset: u16,
}

/// Validates an incoming shmem packet header and computes safe bounds inside
/// `SHMEM_SIZE` without ever trusting firmware lengths or offsets.
pub(crate) fn validate_rx_packet(
    shmem: &[u8],
    ctx: ContextId,
    offset: u16,
    length: u32,
) -> Result<ValidatedPacket> {
    if shmem.len() < SHMEM_SIZE {
        return Err(EINVAL);
    }
    let region_base = ctx.rx_offset();
    let off = offset as usize;
    let len = length as usize;

    // Must lie strictly inside this context's 0x8000-byte region.
    let region_end = off.checked_add(len).ok_or(EPROTO)?;
    if len < size_of::<PacketHeader>() || region_end > REGION_SIZE {
        return Err(EPROTO);
    }

    let pkt_start = region_base.checked_add(off).ok_or(EPROTO)?;
    let hdr_end = pkt_start + size_of::<PacketHeader>();
    let hdr = PacketHeader::read_from_slice(&shmem[pkt_start..hdr_end])?;

    let in_len = hdr.in_len.get() as usize;
    let out_len = hdr.out_len.get() as usize;
    let payload_total = size_of::<PacketHeader>()
        .checked_add(in_len)
        .and_then(|v| v.checked_add(out_len))
        .ok_or(EPROTO)?;
    if payload_total > len {
        return Err(EPROTO);
    }

    let in_offset = hdr_end;
    let out_offset = in_offset.checked_add(in_len).ok_or(EPROTO)?;
    let aligned_len = (len + PACKET_ALIGNMENT - 1) & !(PACKET_ALIGNMENT - 1);
    let next_end = off.checked_add(aligned_len).ok_or(EPROTO)?;
    if next_end > REGION_SIZE {
        return Err(EPROTO);
    }

    Ok(ValidatedPacket {
        cb_tag: parse_cb_tag(hdr.tag),
        wire_tag: hdr.tag,
        in_offset,
        in_len,
        out_offset,
        out_len,
        next_region_offset: next_end as u16,
    })
}

/// Serializes an outbound raw-bytes IOMFB RPC packet into `shmem` and returns
/// `(ctx, offset, total_len, depth)` ready to ring the RTKit doorbell.
pub(crate) fn prepare_tx_raw(
    shmem: &mut [u8],
    channels: &mut [ChannelStack; 6],
    oob: bool,
    tag: &[u8; 4],
    in_bytes: &[u8],
    out_len: usize,
) -> Result<(ContextId, u16, u32, u8)> {
    if shmem.len() < SHMEM_SIZE {
        return Err(EINVAL);
    }

    // Rule matching iomfb.c: use CB/OOBCB context when replying inside a call
    // stack (CMD depth > 0), otherwise CMD/OOBCMD.
    let cmd_ctx = if oob { ContextId::OobCmd } else { ContextId::Cmd };
    let ctx = if channels[cmd_ctx.idx()].is_busy() {
        if oob {
            ContextId::OobCb
        } else {
            ContextId::Cb
        }
    } else {
        cmd_ctx
    };

    let tx_base = ctx.tx_offset().ok_or(EINVAL)?;
    let ch = &mut channels[ctx.idx()];
    let offset = ch.next_packet_offset();
    let in_len = in_bytes.len();
    let data_len = size_of::<PacketHeader>()
        .checked_add(in_len)
        .and_then(|v| v.checked_add(out_len))
        .ok_or(EMSGSIZE)?;
    let aligned_len = (data_len + PACKET_ALIGNMENT - 1) & !(PACKET_ALIGNMENT - 1);
    let end_offset = (offset as usize).checked_add(aligned_len).ok_or(EMSGSIZE)?;
    if end_offset > REGION_SIZE {
        return Err(ENOSPC);
    }

    let pkt_start = tx_base + (offset as usize);
    let hdr = PacketHeader {
        tag: reverse_tag(*tag),
        in_len: Le32::new(in_len as u32),
        out_len: Le32::new(out_len as u32),
    };
    hdr.write_to_slice(&mut shmem[pkt_start..pkt_start + size_of::<PacketHeader>()])?;

    let in_start = pkt_start + size_of::<PacketHeader>();
    let out_start = in_start + in_len;
    if in_len > 0 {
        shmem[in_start..out_start].copy_from_slice(in_bytes);
    }
    if out_len > 0 {
        shmem[out_start..out_start + out_len].fill(0);
    }

    let frame = CallFrame {
        tag: *tag,
        end_offset: end_offset as u16,
        output_shmem_offset: out_start,
        expected_out_len: out_len,
    };
    let depth = ch.push(frame)?;
    Ok((ctx, offset, data_len as u32, depth))
}

/// Serializes an outbound typed IOMFB packet with an explicit method tag into
/// `shmem` and returns `(ctx, offset, total_len, depth)`.
pub(crate) fn prepare_tx_typed<Req: WireWrite, Resp: WireRead>(
    shmem: &mut [u8],
    channels: &mut [ChannelStack; 6],
    oob: bool,
    tag: &[u8; 4],
    req: &Req,
) -> Result<(ContextId, u16, u32, u8)> {
    let in_len = size_of::<Req>();
    // SAFETY: `Req: WireWrite` guarantees all bytes are initialized wire data.
    let in_bytes = unsafe { core::slice::from_raw_parts((req as *const Req).cast::<u8>(), in_len) };
    prepare_tx_raw(shmem, channels, oob, tag, in_bytes, size_of::<Resp>())
}

/// Serializes an outbound typed [`IomfbMethod`] packet into `shmem` and returns
/// `(ctx, offset, total_len, CallFrame)` ready to ring the RTKit doorbell.
#[allow(dead_code)]
pub(crate) fn prepare_tx_packet<M: IomfbMethod>(
    shmem: &mut [u8],
    channels: &mut [ChannelStack; 6],
    oob: bool,
    req: &M::Req,
) -> Result<(ContextId, u16, u32, u8)> {
    prepare_tx_typed::<M::Req, M::Resp>(shmem, channels, oob, &M::TAG, req)
}

/// Looks up a callback tag in a chip's registered dispatch table.
pub(crate) fn lookup_callback<H>(table: &[CallbackEntry<H>], tag: u16) -> Option<&CallbackEntry<H>> {
    table.iter().find(|entry| entry.tag == tag)
}

/// Dispatches one incoming firmware callback against `table` with full bounds
/// validation, bounce-buffered input snapshot, and optional output-buffer zeroing.
///
/// The incoming payload is copied out of coprocessor-visible shmem via
/// `read_volatile` into `bounce_in` before invoking the handler so handlers
/// operate on a CPU-private `&[u8]` slice that cannot be mutated concurrently.
/// The output payload is cleared before the handler lookup, so a callback
/// without a handler is acknowledged with an all-zero reply.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_rx_callback<H>(
    host: &mut H,
    table: &[CallbackEntry<H>],
    quirks: RpcQuirks,
    shmem: &mut [u8],
    bounce_in: &mut KVec<u8>,
    channels: &mut [ChannelStack; 6],
    ctx: ContextId,
    offset: u16,
    length: u32,
) -> Result<(u16, &'static str, CallbackAction)> {
    let pkt = validate_rx_packet(shmem, ctx, offset, length)?;
    let tag = pkt.cb_tag.ok_or(EPROTO)?;

    if pkt.out_len > 0 && !quirks.preserves_output(tag) {
        shmem[pkt.out_offset..pkt.out_offset + pkt.out_len].fill(0);
    }

    let Some(entry) = lookup_callback(table, tag) else {
        pr_warn!(
            "IOMFB callback D{:03} has no handler (in={:#x} out={:#x})\n",
            tag,
            pkt.in_len,
            pkt.out_len
        );
        return Err(ENOENT);
    };

    bounce_in.clear();
    if pkt.in_len > 0 {
        bounce_in.resize(pkt.in_len, 0u8, GFP_KERNEL)?;
        let src_ptr = shmem.as_ptr().wrapping_add(pkt.in_offset);
        for i in 0..pkt.in_len {
            // SAFETY: `validate_rx_packet` guarantees `pkt.in_offset + pkt.in_len <= shmem.len()`.
            bounce_in[i] = unsafe { core::ptr::read_volatile(src_ptr.add(i)) };
        }
    }

    let ch = &mut channels[ctx.idx()];
    let _depth = ch.push(CallFrame {
        tag: reverse_tag(pkt.wire_tag),
        end_offset: pkt.next_region_offset,
        output_shmem_offset: pkt.out_offset,
        expected_out_len: pkt.out_len,
    })?;

    let raw_out = &mut shmem[pkt.out_offset..pkt.out_offset + pkt.out_len];
    let action = (entry.invoke)(host, tag, bounce_in.as_slice(), raw_out);

    match action {
        Ok(CallbackAction::AckNow) => {
            let _ = ch.pop();
            Ok((tag, entry.name, CallbackAction::AckNow))
        }
        Ok(CallbackAction::DeferAck) => Ok((tag, entry.name, CallbackAction::DeferAck)),
        Err(e) => {
            let _ = ch.pop();
            Err(e)
        }
    }
}

/// Resolves an ACK packet's output slice inside `shmem` according to `quirks`.
///
/// The ACK is validated against the innermost in-flight frame of `ctx` before
/// that frame is removed: a reply that does not describe the outstanding call
/// leaves the call stack untouched and is reported as a protocol error.
pub(crate) fn resolve_rx_ack<'a>(
    quirks: RpcQuirks,
    shmem: &'a [u8],
    channels: &mut [ChannelStack; 6],
    ctx: ContextId,
    offset: u16,
    length: u32,
) -> Result<(CallFrame, &'a [u8])> {
    let ch = &mut channels[ctx.idx()];
    let frame = *ch.top().ok_or(EPROTO)?;
    let (start, len) = if quirks.ack_uses_saved_output_ptr || length == 0 {
        (frame.output_shmem_offset, frame.expected_out_len)
    } else {
        let pkt = validate_rx_packet(shmem, ctx, offset, length)?;
        // Command contexts are acknowledged in place: the packet named by the
        // ACK is the one the host wrote, so it must still describe the call.
        // Calls nested in a callback context are answered through that
        // context's own receive region and can only be bounds-checked.
        if ctx.tx_offset() == Some(ctx.rx_offset())
            && (reverse_tag(pkt.wire_tag) != frame.tag || pkt.out_len != frame.expected_out_len)
        {
            return Err(EPROTO);
        }
        (pkt.out_offset, pkt.out_len)
    };
    let end = start.checked_add(len).ok_or(EPROTO)?;
    if end > shmem.len() {
        return Err(EPROTO);
    }
    let _ = ch.pop();
    Ok((frame, &shmem[start..end]))
}

/// Copies a slice from raw untrusted shmem pointer safely into a `KVec<u8>`.
///
/// # Safety
/// `base` must point to a valid `SHMEM_SIZE`-byte mapped shmem buffer.
#[inline]
pub(crate) unsafe fn shmem_as_slice<'a>(base: *const u8) -> &'a [u8] {
    // SAFETY: Caller guarantees `base` points to `SHMEM_SIZE` readable bytes.
    unsafe { core::slice::from_raw_parts(base, SHMEM_SIZE) }
}

/// Mutable slice view of raw shmem pointer.
///
/// # Safety
/// `base` must point to a valid, exclusively accessible `SHMEM_SIZE`-byte buffer.
#[inline]
pub(crate) unsafe fn shmem_as_mut_slice<'a>(base: *mut u8) -> &'a mut [u8] {
    // SAFETY: Caller guarantees exclusive access to `SHMEM_SIZE` bytes at `base`.
    unsafe { core::slice::from_raw_parts_mut(base, SHMEM_SIZE) }
}
