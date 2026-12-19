// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Multi-plane (`1..=4`) DRM plane validator and `SurfaceModern` wire builder.
//!
//! Replaces `plane.c` with a clean, capability-driven Rust implementation
//! parameterized by [`PlaneCaps`] from [`ChipConfig`]:
//! - Supports `XRGB8888`, `ARGB8888`, `XRGB2101010`, `ARGB2101010`,
//!   `ABGR16161616F`, `NV12`, `P010`, `P030`
//! - Supports linear scanout and `DRM_FORMAT_MOD_APPLE_INTERCHANGE` tiled
//!   compressed buffers (up to `PlaneCaps::max_interchange_planes`)
//! - Enforces hardware minimum clipped destination size (`PlaneCaps::min_plane_dim`,
//!   32x32 px) to prevent firmware crashes on tiny cursor/overlay clips.

use core::mem::size_of;
use core::ptr;

use kernel::prelude::*;

use crate::config::PlaneCaps;
use crate::hw::wire_common::{SurfaceModern, DCP_SURFACE_BASE_SIZE};
use crate::iface::Rect;

/// DRM FourCC helper matching `<drm/drm_fourcc.h>`.
#[inline]
pub const fn fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
    (a as u32) | ((b as u32) << 8) | ((c as u32) << 16) | ((d as u32) << 24)
}

/// Standard DRM pixel formats supported by Apple M4+ display pipes.
pub mod drm_fmt {
    use super::fourcc;
    pub const XRGB8888: u32 = fourcc(b'X', b'R', b'2', b'4');
    pub const ARGB8888: u32 = fourcc(b'A', b'R', b'2', b'4');
    pub const XBGR8888: u32 = fourcc(b'X', b'B', b'2', b'4');
    pub const ABGR8888: u32 = fourcc(b'A', b'B', b'2', b'4');
    pub const XRGB2101010: u32 = fourcc(b'X', b'R', b'3', b'0');
    pub const ARGB2101010: u32 = fourcc(b'A', b'R', b'3', b'0');
    pub const ABGR16161616F: u32 = fourcc(b'A', b'B', b'4', b'H');
    pub const NV12: u32 = fourcc(b'N', b'V', b'1', b'2');
    pub const P010: u32 = fourcc(b'P', b'0', b'1', b'0');
    pub const P030: u32 = fourcc(b'P', b'0', b'3', b'0');
}

/// DCP wire pixel format codes (matching `iomfb_plane.h`).
pub mod dcp_fmt {
    use super::fourcc;
    pub const BGRA: u32 = fourcc(b'A', b'R', b'G', b'B');
    pub const RGBA: u32 = fourcc(b'A', b'B', b'G', b'R');
    pub const AHGR: u32 = fourcc(b'A', b'h', b'G', b'R');
    pub const W30R: u32 = fourcc(b'r', b'0', b'3', b'w');
    pub const L10R: u32 = fourcc(b'r', b'0', b'1', b'l');
    pub const Y420V: u32 = fourcc(b'v', b'0', b'2', b'4');
    pub const Y420F: u32 = fourcc(b'f', b'0', b'2', b'4');
    pub const X420: u32 = fourcc(b'0', b'2', b'4', b'x');
    pub const XF20: u32 = fourcc(b'0', b'2', b'f', b'x');
    pub const P420: u32 = fourcc(b'0', b'2', b'4', b'p');
    pub const PF20: u32 = fourcc(b'0', b'2', b'f', b'p');
}

/// DRM format modifiers supported for scanout.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// `DRM_FORMAT_MOD_APPLE_GPU_TILED` vendor prefix (`0x0c`).
pub const DRM_FORMAT_MOD_VENDOR_APPLE: u64 = 0x0c;
/// Interchange compressed/tiled layout (`FOURCC_MOD_APPLE_INTERCHANGE` family).
pub const DRM_FORMAT_MOD_APPLE_INTERCHANGE_MASK: u64 = 0xff00_0000_0000_0000;

/// DCP colorspace wire IDs.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u8)]
pub enum DcpColorspace {
    BgSrgb = 0,
    Bt601 = 1,
    Bt709 = 2,
    BgBt2020 = 9,
    Native = 12,
}

/// DCP transfer function wire IDs.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u8)]
pub enum DcpXferFunc {
    Bt601 = 1,
    Bt1886 = 2,
    Sdr = 13,
    Hdr = 16,
}

/// Plane framebuffer geometry passed from KMS atomic state.
#[derive(Copy, Clone, Debug)]
pub struct PlaneFrameDesc {
    /// Plane index on the CRTC (`0..max_planes`).
    pub plane_idx: u8,
    /// DRM FourCC (`drm_fmt::*`).
    pub drm_format: u32,
    /// DRM format modifier (`0` = linear).
    pub modifier: u64,
    /// Framebuffer pixel dimensions.
    pub fb_width: u32,
    pub fb_height: u32,
    /// Source rectangle in integer pixels.
    pub src: Rect,
    /// Destination rectangle on CRTC in integer pixels.
    pub dst: Rect,
    /// Number of color planes (`1` for RGB, `2` for NV12/P010/P030).
    pub num_planes: u8,
    /// Per-plane byte strides.
    pub pitches: [u32; 3],
    /// Per-plane byte offsets from BO base.
    pub offsets: [u32; 3],
    /// Per-plane DART IOVA (`dva`) visible to the display pipe.
    pub iovas: [u64; 3],
    /// Total backing buffer size in bytes.
    pub buf_size: u32,
    /// YCbCr full range (`true`) vs limited/video range (`false`).
    pub full_range: bool,
    /// YCbCr encoding (`0`=BT601, `1`=BT709, `2`=BT2020).
    pub ycbcr_encoding: u8,
    /// Whether this plane carries HDR PQ (ST 2084) content.
    pub is_hdr: bool,
    /// Whether alpha channel is premultiplied.
    pub premultiplied: bool,
    /// Whether async tearing flip is requested.
    pub tearing_allowed: bool,
}

/// Wire layout of `struct dcp_plane_info` (76 bytes, packed).
#[derive(Copy, Clone)]
#[repr(C, packed)]
struct DcpPlaneInfoWire {
    width: u32,
    height: u32,
    base: u32,
    offset: u32,
    stride: u32,
    size: u32,
    tile_size: u16,
    tile_w: u8,
    tile_h: u8,
    unk: [u8; 0x0d],
    address_fmt: u8,
    unk3: [u8; 0x26],
}

/// Wire layout of `struct dcp_component_types` (8 bytes, packed).
#[derive(Copy, Clone, Default)]
#[repr(C, packed)]
struct DcpComponentTypesWire {
    count: u8,
    types: [u8; 7],
}

/// Wire layout of `struct dcp_compression_info` (52 bytes, packed).
#[derive(Copy, Clone)]
#[repr(C, packed)]
struct DcpCompressionInfoWire {
    tile_w: u32,
    tile_h: u32,
    metadata_offset: u32,
    data_offset: u32,
    meta_bytes: u32,
    tiles_w: u32,
    tiles_h: u32,
    unk_1: u32,
    compression_type: u32,
    unk3: u32,
    padding: [u8; 3],
    tile_bytes: u32,
    row_stride: u32,
    pad2: u8,
}

/// Wire layout of `struct dcp_surface` (509 bytes, packed, matching `iomfb_plane.h`).
#[derive(Copy, Clone)]
#[repr(C, packed)]
struct DcpSurfaceWire {
    is_tiled: u8,
    is_tearing_allowed: u8,
    is_premultiplied: u8,
    plane_cnt: u32,
    plane_cnt2: u32,
    format: u32,
    ycbcr_matrix: u32,
    xfer_func: u8,
    colorspace: u8,
    stride: u32,
    pix_size: u16,
    pel_w: u8,
    pel_h: u8,
    offset: u32,
    width: u32,
    height: u32,
    buf_size: u32,
    protection_opts: u64,
    surface_id: u32,
    comp_types: [DcpComponentTypesWire; 3],
    has_comp: u64,
    planes: [DcpPlaneInfoWire; 3],
    has_planes: u64,
    compression_info: [DcpCompressionInfoWire; 3],
    has_compr_info: u64,
    unk_num: u32,
    unk_denom: u32,
}

const _: () = assert!(size_of::<DcpSurfaceWire>() == DCP_SURFACE_BASE_SIZE);

/// Format metadata mapped from a DRM FourCC.
#[derive(Copy, Clone)]
struct FormatInfo {
    dcp_format: u32,
    pix_size: u16,
    pel_w: u8,
    pel_h: u8,
    plane_cnt: u32,
    is_yuv: bool,
    has_alpha: bool,
}

fn map_format(caps: &PlaneCaps, drm_format: u32, full_range: bool) -> Result<FormatInfo> {
    match drm_format {
        drm_fmt::XRGB8888 => Ok(FormatInfo {
            dcp_format: dcp_fmt::BGRA,
            pix_size: 4,
            pel_w: 1,
            pel_h: 1,
            plane_cnt: 1,
            is_yuv: false,
            has_alpha: false,
        }),
        drm_fmt::ARGB8888 => Ok(FormatInfo {
            dcp_format: dcp_fmt::BGRA,
            pix_size: 4,
            pel_w: 1,
            pel_h: 1,
            plane_cnt: 1,
            is_yuv: false,
            has_alpha: true,
        }),
        drm_fmt::XBGR8888 => Ok(FormatInfo {
            dcp_format: dcp_fmt::RGBA,
            pix_size: 4,
            pel_w: 1,
            pel_h: 1,
            plane_cnt: 1,
            is_yuv: false,
            has_alpha: false,
        }),
        drm_fmt::ABGR8888 => Ok(FormatInfo {
            dcp_format: dcp_fmt::RGBA,
            pix_size: 4,
            pel_w: 1,
            pel_h: 1,
            plane_cnt: 1,
            is_yuv: false,
            has_alpha: true,
        }),
        drm_fmt::XRGB2101010 | drm_fmt::ARGB2101010 => {
            if !caps.supports_10bit {
                return Err(EINVAL);
            }
            Ok(FormatInfo {
                dcp_format: if drm_format == drm_fmt::ARGB2101010 {
                    dcp_fmt::L10R
                } else {
                    dcp_fmt::W30R
                },
                pix_size: 4,
                pel_w: 1,
                pel_h: 1,
                plane_cnt: 1,
                is_yuv: false,
                has_alpha: drm_format == drm_fmt::ARGB2101010,
            })
        }
        drm_fmt::ABGR16161616F => {
            if !caps.supports_fp16 {
                return Err(EINVAL);
            }
            Ok(FormatInfo {
                dcp_format: dcp_fmt::AHGR,
                pix_size: 8,
                pel_w: 1,
                pel_h: 1,
                plane_cnt: 1,
                is_yuv: false,
                has_alpha: true,
            })
        }
        drm_fmt::NV12 => {
            if !caps.supports_yuv {
                return Err(EINVAL);
            }
            Ok(FormatInfo {
                dcp_format: if full_range { dcp_fmt::Y420F } else { dcp_fmt::Y420V },
                pix_size: 1,
                pel_w: 1,
                pel_h: 1,
                plane_cnt: 2,
                is_yuv: true,
                has_alpha: false,
            })
        }
        drm_fmt::P010 => {
            if !caps.supports_yuv {
                return Err(EINVAL);
            }
            Ok(FormatInfo {
                dcp_format: if full_range { dcp_fmt::XF20 } else { dcp_fmt::X420 },
                pix_size: 2,
                pel_w: 1,
                pel_h: 1,
                plane_cnt: 2,
                is_yuv: true,
                has_alpha: false,
            })
        }
        drm_fmt::P030 => {
            if !caps.supports_yuv {
                return Err(EINVAL);
            }
            Ok(FormatInfo {
                dcp_format: if full_range { dcp_fmt::PF20 } else { dcp_fmt::P420 },
                pix_size: 4,
                pel_w: 3,
                pel_h: 1,
                plane_cnt: 2,
                is_yuv: true,
                has_alpha: false,
            })
        }
        _ => Err(EINVAL),
    }
}

/// Validates a set of active planes against `caps` during DRM `atomic_check`.
pub fn validate_planes(caps: &PlaneCaps, planes: &[PlaneFrameDesc]) -> Result<()> {
    if planes.len() > caps.max_planes as usize {
        return Err(EINVAL);
    }
    let mut interchange_count: u8 = 0;

    for p in planes {
        let _ = map_format(caps, p.drm_format, p.full_range)?;
        if p.dst.w < caps.min_plane_dim || p.dst.h < caps.min_plane_dim {
            return Err(EINVAL);
        }
        if p.src.w == 0 || p.src.h == 0 || p.pitches[0] == 0 {
            return Err(EINVAL);
        }
        if p.modifier != DRM_FORMAT_MOD_LINEAR {
            let vendor = (p.modifier >> 56) & 0xff;
            if vendor != DRM_FORMAT_MOD_VENDOR_APPLE || !caps.supports_interchange {
                return Err(EINVAL);
            }
            interchange_count = interchange_count.saturating_add(1);
            if interchange_count > caps.max_interchange_planes {
                return Err(EINVAL);
            }
        }
    }
    Ok(())
}

/// Builds a wire [`SurfaceModern`] and primary IOVA from a validated [`PlaneFrameDesc`].
pub fn build_surface(
    caps: &PlaneCaps,
    desc: &PlaneFrameDesc,
    surface_id: u32,
) -> Result<(SurfaceModern, u64)> {
    let info = map_format(caps, desc.drm_format, desc.full_range)?;
    if desc.iovas[0] == 0 {
        return Err(EINVAL);
    }

    // SAFETY: zeroed `DcpSurfaceWire` is valid for all primitive byte/int fields.
    let mut wire: DcpSurfaceWire = unsafe { core::mem::zeroed() };
    // DCP lacks native XRGB8/XBGR8/XRGB2101010; premultiplied blending over
    // opaque black background is the standard bottommost-plane workaround.
    let force_premul = matches!(
        desc.drm_format,
        drm_fmt::XRGB8888 | drm_fmt::XBGR8888 | drm_fmt::XRGB2101010
    );
    wire.is_tiled = if desc.modifier != DRM_FORMAT_MOD_LINEAR { 1 } else { 0 };
    wire.is_tearing_allowed = if desc.tearing_allowed { 1 } else { 0 };
    wire.is_premultiplied = if force_premul || (info.has_alpha && desc.premultiplied) {
        1
    } else {
        0
    };
    wire.plane_cnt = info.plane_cnt;
    wire.plane_cnt2 = info.plane_cnt;
    wire.format = info.dcp_format;
    wire.ycbcr_matrix = if info.is_yuv {
        match desc.ycbcr_encoding {
            0 => 1, // BT.601
            2 => 9, // BT.2020
            _ => 2, // BT.709
        }
    } else {
        0
    };
    wire.xfer_func = if desc.is_hdr {
        DcpXferFunc::Hdr as u8
    } else {
        DcpXferFunc::Sdr as u8
    };
    wire.colorspace = if desc.is_hdr {
        DcpColorspace::BgBt2020 as u8
    } else if info.is_yuv {
        match desc.ycbcr_encoding {
            0 => DcpColorspace::Bt601 as u8,
            2 => DcpColorspace::BgBt2020 as u8,
            _ => DcpColorspace::Bt709 as u8,
        }
    } else {
        DcpColorspace::Native as u8
    };
    wire.stride = desc.pitches[0];
    wire.pix_size = 1;
    wire.pel_w = info.pel_w;
    wire.pel_h = info.pel_h;
    wire.offset = 0;
    wire.width = desc.fb_width;
    wire.height = desc.fb_height;
    wire.surface_id = surface_id;
    wire.has_comp = 1;
    wire.has_planes = 1;
    wire.has_compr_info = 1;
    wire.unk_num = 1;
    wire.unk_denom = 1;

    let mut total_size = 0u32;
    let base_off = desc.offsets[0];
    for idx in 0..(info.plane_cnt as usize).min(3) {
        let sub = if idx == 0 { 1 } else { 2 };
        let pw = (desc.fb_width / sub).max(1);
        let ph = (desc.fb_height / sub).max(1);
        let stride = desc.pitches[idx];
        let rel_off = desc.offsets[idx].saturating_sub(base_off);
        let plane_sz = stride.saturating_mul(ph);
        wire.planes[idx].width = pw;
        wire.planes[idx].height = ph;
        wire.planes[idx].base = rel_off;
        wire.planes[idx].offset = rel_off;
        wire.planes[idx].tile_w = 1;
        wire.planes[idx].tile_h = 1;
        wire.planes[idx].stride = stride;
        wire.planes[idx].size = plane_sz;
        wire.planes[idx].tile_size = 1;
        wire.planes[idx].address_fmt = if wire.is_tiled != 0 { 5 } else { 0 };
        total_size = total_size.saturating_add(plane_sz);
    }
    wire.buf_size = if total_size > 0 { total_size } else { desc.buf_size };

    let mut out = SurfaceModern::default();
    // SAFETY: `DcpSurfaceWire` is packed and has exact size `DCP_SURFACE_BASE_SIZE` (509).
    unsafe {
        ptr::copy_nonoverlapping(
            (&wire as *const DcpSurfaceWire).cast::<u8>(),
            out.base.as_mut_ptr(),
            DCP_SURFACE_BASE_SIZE,
        );
    }

    Ok((out, desc.iovas[0]))
}
