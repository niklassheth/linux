// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! `/dev/apple-dcp-bics` misc chardev bridge for OLED BICS engines.

use core::ffi::{c_int, c_void};

use kernel::prelude::*;
use kernel::sync::Arc;

use crate::engine::iomfb::IomfbCore;
use crate::shim::{self, BicsCopyCb, BicsOps};

/// RAII handle owning a registered `/dev/apple-dcp-bics` miscdevice and the
/// `Arc<IomfbCore>` reference backing its ioctl callbacks.
pub(crate) struct BicsDevice {
    bdev_raw: *mut c_void,
    iomfb_raw: *const IomfbCore,
}

// SAFETY: `BicsDevice` is created in `DcpEngineDriver::probe` and destroyed in
// `Drop`; `appledrm_bics_unregister` deregisters the miscdevice, takes
// `bdev->rwsem` for writing to drain all in-flight ioctls, and clears `ctx`
// before `iomfb_raw` is released.
unsafe impl Send for BicsDevice {}
unsafe impl Sync for BicsDevice {}

impl BicsDevice {
    pub(crate) fn register(iomfb: Arc<IomfbCore>) -> Result<Self> {
        let iomfb_raw = Arc::into_raw(iomfb);
        let ops = BicsOps {
            cmd: bics_cmd,
            upload_inline: bics_upload_inline,
            upload_tbics: bics_upload_tbics,
            upload_chunk: bics_upload_chunk,
            get_block: bics_get_block,
            fetch_machine: bics_fetch_machine,
            query_dma_size: bics_query_dma_size,
            dma_read: bics_dma_read,
            read_tbics: bics_read_tbics,
            set_serial: bics_set_serial,
        };
        // SAFETY: `iomfb_raw` remains valid until `appledrm_bics_unregister`
        // returns, after which `ctx` is cleared under `rwsem` and no ioctl
        // callback can observe it.
        let bdev_raw = unsafe { shim::appledrm_bics_register(iomfb_raw.cast_mut().cast(), &ops) };
        if bdev_raw.is_null() {
            // SAFETY: registration failed; reclaim the `Arc` reference.
            unsafe {
                let _ = Arc::from_raw(iomfb_raw);
            }
            return Err(ENOMEM);
        }
        pr_info!("appledrm: registered /dev/apple-dcp-bics\n");
        Ok(Self {
            bdev_raw,
            iomfb_raw,
        })
    }
}

impl Drop for BicsDevice {
    fn drop(&mut self) {
        // SAFETY: `appledrm_bics_unregister` calls `misc_deregister`, acquires
        // `bdev->rwsem` for writing to drain all active ioctls and clear `ctx`,
        // and drops its kref (leaving `bdev` alive until all open fds close).
        // Once it returns, no callback can access `iomfb_raw`, so releasing the
        // `Arc<IomfbCore>` reference is sound.
        unsafe {
            shim::appledrm_bics_unregister(self.bdev_raw);
            let _ = Arc::from_raw(self.iomfb_raw);
        }
    }
}

#[inline]
unsafe fn iomfb_ref<'a>(ctx: *mut c_void) -> &'a IomfbCore {
    // SAFETY: `ctx` is the `Arc::into_raw` pointer owned by `BicsDevice`;
    // `bics_shim.c` holds `bdev->rwsem` for reading across every callback after
    // checking `bdev->ctx != NULL`, so `iomfb_raw` cannot be dropped while this
    // reference is live.
    unsafe { &*ctx.cast::<IomfbCore>() }
}

unsafe extern "C" fn bics_cmd(
    ctx: *mut c_void,
    cmd: u32,
    argc: u32,
    args: *const u64,
    status_out: *mut u32,
) -> c_int {
    // SAFETY: `bics_shim.c` validates `argc <= 4` and non-null pointers.
    let iomfb = unsafe { iomfb_ref(ctx) };
    let arg_slice = if argc > 0 {
        unsafe { core::slice::from_raw_parts(args, argc as usize) }
    } else {
        &[]
    };
    match iomfb.bics_command(cmd, arg_slice) {
        Ok(st) => {
            unsafe { *status_out = st };
            0
        }
        Err(e) => e.to_errno(),
    }
}

unsafe extern "C" fn bics_upload_inline(
    ctx: *mut c_void,
    block_id: u32,
    sub: u32,
    pcnt: u32,
    params: *const u64,
    data: *const u8,
    len: usize,
    status_out: *mut u32,
) -> c_int {
    let iomfb = unsafe { iomfb_ref(ctx) };
    let p_slice = if pcnt > 0 {
        unsafe { core::slice::from_raw_parts(params, pcnt as usize) }
    } else {
        &[]
    };
    let d_slice = if len > 0 && !data.is_null() {
        unsafe { core::slice::from_raw_parts(data, len) }
    } else {
        &[]
    };
    match iomfb.bics_upload_block(block_id, sub, p_slice, d_slice, None) {
        Ok(st) => {
            unsafe { *status_out = st };
            0
        }
        Err(e) => e.to_errno(),
    }
}

unsafe extern "C" fn bics_upload_tbics(
    ctx: *mut c_void,
    block_id: u32,
    data: *const u8,
    len: usize,
    status_out: *mut u32,
) -> c_int {
    let iomfb = unsafe { iomfb_ref(ctx) };
    let d_slice = unsafe { core::slice::from_raw_parts(data, len) };
    match iomfb.bics_upload_tbics(block_id, d_slice) {
        Ok(st) => {
            unsafe { *status_out = st };
            0
        }
        Err(e) => e.to_errno(),
    }
}

unsafe extern "C" fn bics_upload_chunk(
    ctx: *mut c_void,
    block_id: u32,
    sub: u32,
    chunk_idx: u64,
    scale_x: u64,
    scale_y: u64,
    total_nwords: u32,
    chunk_data: *const u8,
    chunk_len: usize,
    status_out: *mut u32,
) -> c_int {
    let iomfb = unsafe { iomfb_ref(ctx) };
    let d_slice = unsafe { core::slice::from_raw_parts(chunk_data, chunk_len) };
    match iomfb.bics_upload_chunk(
        block_id,
        sub,
        chunk_idx,
        scale_x,
        scale_y,
        total_nwords,
        d_slice,
    ) {
        Ok(st) => {
            unsafe { *status_out = st };
            0
        }
        Err(e) => e.to_errno(),
    }
}

unsafe extern "C" fn bics_get_block(
    ctx: *mut c_void,
    block_id: u32,
    sub: u32,
    pcnt: u32,
    params: *const u64,
    req_len: u32,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
    status_out: *mut u32,
) -> c_int {
    let iomfb = unsafe { iomfb_ref(ctx) };
    let p_slice = if pcnt > 0 {
        unsafe { core::slice::from_raw_parts(params, pcnt as usize) }
    } else {
        &[]
    };
    let out_slice = unsafe { core::slice::from_raw_parts_mut(out_buf, out_cap) };
    match iomfb.bics_get_block(block_id, sub, p_slice, req_len as usize, out_slice) {
        Ok((st, n)) => {
            unsafe {
                *out_len = n;
                *status_out = st;
            }
            0
        }
        Err(e) => e.to_errno(),
    }
}

unsafe extern "C" fn bics_fetch_machine(
    ctx: *mut c_void,
    block_id: u32,
    sub: u32,
    pcnt: u32,
    params: *const u64,
    req_len: u32,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
    status_out: *mut u32,
) -> c_int {
    let iomfb = unsafe { iomfb_ref(ctx) };
    let p_slice = if pcnt > 0 {
        unsafe { core::slice::from_raw_parts(params, pcnt as usize) }
    } else {
        &[]
    };
    match iomfb.bics_fetch_machine(block_id, sub, p_slice, req_len as usize) {
        Ok((st, data)) => {
            if st == 0 {
                if data.len() > out_cap {
                    return ENOSPC.to_errno();
                }
                let out_slice = unsafe { core::slice::from_raw_parts_mut(out_buf, data.len()) };
                out_slice.copy_from_slice(&data);
                unsafe { *out_len = data.len() };
            } else {
                unsafe { *out_len = 0 };
            }
            unsafe { *status_out = st };
            0
        }
        Err(e) => e.to_errno(),
    }
}

unsafe extern "C" fn bics_query_dma_size(
    ctx: *mut c_void,
    block_id: u32,
    size_out: *mut u64,
) -> c_int {
    let iomfb = unsafe { iomfb_ref(ctx) };
    match iomfb.bics_query_dma_size(block_id) {
        Ok(sz) => {
            unsafe { *size_out = sz };
            0
        }
        Err(e) => e.to_errno(),
    }
}

unsafe extern "C" fn bics_dma_read(
    ctx: *mut c_void,
    block_id: u32,
    copy_cb: BicsCopyCb,
    user_ctx: *mut c_void,
    len_out: *mut u64,
) -> c_int {
    let iomfb = unsafe { iomfb_ref(ctx) };
    match iomfb.bics_read_dma(block_id) {
        Ok((buf, exact_len)) => {
            // SAFETY: `buf.cpu_ptr()` is valid for `buf.mapped_size() >= exact_len` bytes.
            let rc = unsafe { copy_cb(user_ctx, buf.cpu_ptr(), exact_len) };
            drop(buf);
            if rc == 0 {
                unsafe { *len_out = exact_len as u64 };
            }
            rc
        }
        Err(e) => e.to_errno(),
    }
}

unsafe extern "C" fn bics_read_tbics(
    ctx: *mut c_void,
    block_id: u32,
    out_buf: *mut u8,
    len: usize,
    status_out: *mut u32,
) -> c_int {
    let iomfb = unsafe { iomfb_ref(ctx) };
    let out_slice = unsafe { core::slice::from_raw_parts_mut(out_buf, len) };
    match iomfb.bics_read_tbics(block_id, out_slice) {
        Ok(st) => {
            unsafe { *status_out = st };
            0
        }
        Err(e) => e.to_errno(),
    }
}

unsafe extern "C" fn bics_set_serial(
    ctx: *mut c_void,
    serial: *const u8,
    len: usize,
) -> c_int {
    let iomfb = unsafe { iomfb_ref(ctx) };
    let s = if len > 0 && !serial.is_null() {
        unsafe { core::slice::from_raw_parts(serial, len) }
    } else {
        &[]
    };
    match iomfb.bics_set_coverglass_serial(s) {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}
