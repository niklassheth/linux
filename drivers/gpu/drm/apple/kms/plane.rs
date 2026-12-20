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
pub(crate) const fn fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
    (a as u32) | ((b as u32) << 8) | ((c as u32) << 16) | ((d as u32) << 24)
}

/// Standard DRM pixel formats supported by Apple M4+ display pipes.
pub(crate) mod drm_fmt {
    use super::fourcc;
    pub(crate) const XRGB8888: u32 = fourcc(b'X', b'R', b'2', b'4');
    pub(crate) const ARGB8888: u32 = fourcc(b'A', b'R', b'2', b'4');
    pub(crate) const XBGR8888: u32 = fourcc(b'X', b'B', b'2', b'4');
    pub(crate) const ABGR8888: u32 = fourcc(b'A', b'B', b'2', b'4');
    pub(crate) const XRGB2101010: u32 = fourcc(b'X', b'R', b'3', b'0');
    pub(crate) const ARGB2101010: u32 = fourcc(b'A', b'R', b'3', b'0');
    pub(crate) const ABGR16161616F: u32 = fourcc(b'A', b'B', b'4', b'H');
    pub(crate) const NV12: u32 = fourcc(b'N', b'V', b'1', b'2');
    pub(crate) const P010: u32 = fourcc(b'P', b'0', b'1', b'0');
    pub(crate) const P030: u32 = fourcc(b'P', b'0', b'3', b'0');
}

/// DCP wire pixel format codes (matching `iomfb_plane.h`).
pub(crate) mod dcp_fmt {
    use super::fourcc;
    pub(crate) const BGRA: u32 = fourcc(b'A', b'R', b'G', b'B');
    pub(crate) const RGBA: u32 = fourcc(b'A', b'B', b'G', b'R');
    pub(crate) const AHGR: u32 = fourcc(b'A', b'h', b'G', b'R');
    pub(crate) const L10R: u32 = fourcc(b'r', b'0', b'1', b'l');
    pub(crate) const Y420V: u32 = fourcc(b'v', b'0', b'2', b'4');
    pub(crate) const Y420F: u32 = fourcc(b'f', b'0', b'2', b'4');
    pub(crate) const X420: u32 = fourcc(b'0', b'2', b'4', b'x');
    pub(crate) const XF20: u32 = fourcc(b'0', b'2', b'f', b'x');
    pub(crate) const P420: u32 = fourcc(b'0', b'2', b'4', b'p');
    pub(crate) const PF20: u32 = fourcc(b'0', b'2', b'f', b'p');
}

/// DRM format modifiers supported for scanout.
pub(crate) const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// `DRM_FORMAT_MOD_INVALID` (`~0ULL & 0x00ff_ffff_ffff_ffff`).
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
/// `DRM_FORMAT_MOD_VENDOR_APPLE` vendor prefix (`0x0c`).
pub(crate) const DRM_FORMAT_MOD_VENDOR_APPLE: u64 = 0x0c;
/// `DRM_FORMAT_MOD_APPLE_INTERCHANGE` (`fourcc_mod_code(APPLE, 3)`).
pub(crate) const DRM_FORMAT_MOD_APPLE_INTERCHANGE: u64 = (DRM_FORMAT_MOD_VENDOR_APPLE << 56) | 3;

/// DRM pixel blend mode constants matching `<drm/drm_blend.h>`.
const DRM_MODE_BLEND_PREMULTI: u8 = 0;
const DRM_MODE_BLEND_COVERAGE: u8 = 1;
const DRM_MODE_BLEND_PIXEL_NONE: u8 = 2;

/// DCP plane address format wire values (`iomfb_plane.h`).
const DCP_ADDR_FMT_LINEAR: u8 = 0;
const DCP_ADDR_FMT_INTERCHANGE_TILED: u8 = 5;

/// DCP compression type wire values (`iomfb_plane.h`).
const DCP_COMPRESSION_INTERCHANGE: u32 = 3;

/// Apple GPU cacheline alignment in bytes for Interchange metadata.
const APPLE_GPU_CACHELINE: u32 = 16;

/// DCP colorspace wire IDs.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u8)]
pub(crate) enum DcpColorspace {
    Bt601 = 1,
    Bt709 = 2,
    BgBt2020 = 9,
    Native = 12,
}

/// DCP transfer function wire IDs.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u8)]
pub(crate) enum DcpXferFunc {
    Bt601 = 1,
    Bt1886 = 2,
    Sdr = 13,
}

/// Plane framebuffer geometry passed from KMS atomic state.
#[derive(Copy, Clone, Debug)]
pub(crate) struct PlaneFrameDesc {
    /// DRM FourCC (`drm_fmt::*`).
    pub(crate) drm_format: u32,
    /// DRM format modifier (`0` = linear, `DRM_FORMAT_MOD_APPLE_INTERCHANGE` = compressed tiled).
    pub(crate) modifier: u64,
    /// Framebuffer pixel dimensions.
    pub(crate) fb_width: u32,
    pub(crate) fb_height: u32,
    /// Source rectangle in integer pixels.
    pub(crate) src: Rect,
    /// Destination rectangle on CRTC in integer pixels.
    pub(crate) dst: Rect,
    /// Per-plane byte strides.
    pub(crate) pitches: [u32; 3],
    /// Per-plane byte offsets from BO base.
    pub(crate) offsets: [u32; 3],
    /// Per-plane DART IOVA (`dva`) visible to the display pipe.
    pub(crate) iovas: [u64; 3],
    /// Total backing buffer size in bytes.
    pub(crate) buf_size: u32,
    /// YCbCr full range (`true`) vs limited/video range (`false`).
    pub(crate) full_range: bool,
    /// YCbCr encoding (`0`=BT601, `1`=BT709, `2`=BT2020).
    pub(crate) ycbcr_encoding: u8,
    /// DRM pixel blend mode (`DRM_MODE_BLEND_{PREMULTI,COVERAGE,PIXEL_NONE}`).
    pub(crate) blend_mode: u8,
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
    pel_w: u8,
    pel_h: u8,
    plane_cnt: u32,
    plane_bpp: [u32; 2],
    is_yuv: bool,
    has_alpha: bool,
}

/// Computed Apple Interchange tiled+compressed layout for one color plane.
#[derive(Copy, Clone)]
struct IxLayout {
    tile_w: u32,
    tile_h: u32,
    width_tiles: u32,
    height_tiles: u32,
    tile_bytes: u32,
    meta_tile_bytes: u32,
    meta_offset: u32,
    meta_size: u32,
}

#[inline]
const fn align_up(v: u32, align: u32) -> u32 {
    (v.saturating_add(align - 1)) & !(align - 1)
}

/// Computes Apple Interchange tile and compression metadata layout for a plane
/// (matching `apple_get_ix_layout()` in C `plane.c`).
fn compute_ix_layout(width: u32, height: u32, bpp: u32, plane: usize, is_yuv: bool) -> IxLayout {
    let (tile_w, tile_h, meta_tile_bytes) = if is_yuv && plane == 0 {
        (32u32, 32u32, 32u32)
    } else {
        (16u32, 16u32, 8u32)
    };
    let width_tiles = width.div_ceil(tile_w);
    let height_tiles = height.div_ceil(tile_h);
    let tile_bytes = (tile_w * tile_h * bpp).div_ceil(8);
    let meta_offset = align_up(
        width_tiles
            .saturating_mul(height_tiles)
            .saturating_mul(tile_bytes),
        APPLE_GPU_CACHELINE,
    );
    let meta_tile_w = width.next_power_of_two().div_ceil(tile_w);
    let meta_tile_h = height.next_power_of_two().div_ceil(tile_h);
    let meta_size = align_up(
        meta_tile_w
            .saturating_mul(meta_tile_h)
            .saturating_mul(meta_tile_bytes),
        APPLE_GPU_CACHELINE,
    );
    IxLayout {
        tile_w,
        tile_h,
        width_tiles,
        height_tiles,
        tile_bytes,
        meta_tile_bytes,
        meta_offset,
        meta_size,
    }
}

fn map_format(caps: &PlaneCaps, drm_format: u32, full_range: bool) -> Result<FormatInfo> {
    match drm_format {
        drm_fmt::XRGB8888 => Ok(FormatInfo {
            dcp_format: dcp_fmt::BGRA,
            pel_w: 1,
            pel_h: 1,
            plane_cnt: 1,
            plane_bpp: [32, 0],
            is_yuv: false,
            has_alpha: false,
        }),
        drm_fmt::ARGB8888 => Ok(FormatInfo {
            dcp_format: dcp_fmt::BGRA,
            pel_w: 1,
            pel_h: 1,
            plane_cnt: 1,
            plane_bpp: [32, 0],
            is_yuv: false,
            has_alpha: true,
        }),
        drm_fmt::XBGR8888 => Ok(FormatInfo {
            dcp_format: dcp_fmt::RGBA,
            pel_w: 1,
            pel_h: 1,
            plane_cnt: 1,
            plane_bpp: [32, 0],
            is_yuv: false,
            has_alpha: false,
        }),
        drm_fmt::ABGR8888 => Ok(FormatInfo {
            dcp_format: dcp_fmt::RGBA,
            pel_w: 1,
            pel_h: 1,
            plane_cnt: 1,
            plane_bpp: [32, 0],
            is_yuv: false,
            has_alpha: true,
        }),
        drm_fmt::XRGB2101010 | drm_fmt::ARGB2101010 => {
            if !caps.supports_10bit {
                return Err(EINVAL);
            }
            Ok(FormatInfo {
                dcp_format: dcp_fmt::L10R,
                pel_w: 1,
                pel_h: 1,
                plane_cnt: 1,
                plane_bpp: [32, 0],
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
                pel_w: 1,
                pel_h: 1,
                plane_cnt: 1,
                plane_bpp: [64, 0],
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
                pel_w: 1,
                pel_h: 1,
                plane_cnt: 2,
                plane_bpp: [8, 16],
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
                pel_w: 1,
                pel_h: 1,
                plane_cnt: 2,
                plane_bpp: [16, 32],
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
                pel_w: 3,
                pel_h: 1,
                plane_cnt: 2,
                plane_bpp: [10, 21],
                is_yuv: true,
                has_alpha: false,
            })
        }
        _ => Err(EINVAL),
    }
}

/// Validates a set of active planes against `caps` during DRM `atomic_check`.
pub(crate) fn validate_planes(caps: &PlaneCaps, planes: &[PlaneFrameDesc]) -> Result<()> {
    if planes.len() > caps.max_planes as usize {
        return Err(EINVAL);
    }
    let mut interchange_count: u8 = 0;

    for p in planes {
        let info = map_format(caps, p.drm_format, p.full_range)?;
        if p.dst.w < caps.min_plane_dim || p.dst.h < caps.min_plane_dim {
            return Err(EINVAL);
        }
        if p.src.w == 0 || p.src.h == 0 || p.pitches[0] == 0 {
            return Err(EINVAL);
        }
        if p.blend_mode > DRM_MODE_BLEND_PIXEL_NONE {
            return Err(EINVAL);
        }
        match p.modifier {
            DRM_FORMAT_MOD_LINEAR | DRM_FORMAT_MOD_INVALID => {}
            DRM_FORMAT_MOD_APPLE_INTERCHANGE => {
                if !caps.supports_interchange {
                    return Err(EINVAL);
                }
                interchange_count = interchange_count.saturating_add(1);
                if interchange_count > caps.max_interchange_planes {
                    return Err(EINVAL);
                }
                for idx in 0..(info.plane_cnt as usize).min(2) {
                    let sub = if idx == 0 { 1 } else { 2 };
                    let pw = (p.fb_width / sub).max(1);
                    let ph = (p.fb_height / sub).max(1);
                    let layout =
                        compute_ix_layout(pw, ph, info.plane_bpp[idx], idx, info.is_yuv);
                    let req_size = p.offsets[idx]
                        .checked_add(layout.meta_offset)
                        .and_then(|v| v.checked_add(layout.meta_size))
                        .ok_or(EINVAL)?;
                    if req_size > p.buf_size {
                        return Err(EINVAL);
                    }
                }
            }
            _ => return Err(EINVAL),
        }
    }
    Ok(())
}

/// Builds a wire [`SurfaceModern`] and primary IOVA from a validated [`PlaneFrameDesc`].
pub(crate) fn build_surface(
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
    // For alpha formats, map DRM pixel_blend_mode: PREMULTI/PIXEL_NONE -> 1, COVERAGE -> 0.
    let force_premul = matches!(
        desc.drm_format,
        drm_fmt::XRGB8888 | drm_fmt::XBGR8888 | drm_fmt::XRGB2101010
    );
    let is_interchange = desc.modifier == DRM_FORMAT_MOD_APPLE_INTERCHANGE;
    wire.is_tiled = 0;
    wire.is_tearing_allowed = 0;
    wire.is_premultiplied = if force_premul || !info.has_alpha {
        1
    } else {
        match desc.blend_mode {
            DRM_MODE_BLEND_COVERAGE => 0,
            DRM_MODE_BLEND_PREMULTI | DRM_MODE_BLEND_PIXEL_NONE => 1,
            _ => 1,
        }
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
    wire.xfer_func = if info.is_yuv {
        match desc.ycbcr_encoding {
            0 => DcpXferFunc::Bt601 as u8,
            1 | 2 => DcpXferFunc::Bt1886 as u8,
            _ => DcpXferFunc::Sdr as u8,
        }
    } else {
        DcpXferFunc::Sdr as u8
    };
    wire.colorspace = if info.is_yuv {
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
    for idx in 0..(info.plane_cnt as usize).min(2) {
        let sub = if idx == 0 { 1 } else { 2 };
        let pw = (desc.fb_width / sub).max(1);
        let ph = (desc.fb_height / sub).max(1);
        let rel_off = desc.offsets[idx].saturating_sub(base_off);
        wire.planes[idx].width = pw;
        wire.planes[idx].height = ph;
        wire.planes[idx].base = rel_off;
        wire.planes[idx].offset = rel_off;

        if is_interchange {
            let layout = compute_ix_layout(pw, ph, info.plane_bpp[idx], idx, info.is_yuv);
            let row_stride = layout.width_tiles.saturating_mul(layout.tile_bytes);
            let plane_sz = layout.meta_offset.saturating_add(layout.meta_size);
            wire.planes[idx].tile_w = layout.tile_w as u8;
            wire.planes[idx].tile_h = layout.tile_h as u8;
            wire.planes[idx].stride = row_stride;
            wire.planes[idx].size = plane_sz;
            wire.planes[idx].tile_size = layout.tile_bytes as u16;
            wire.planes[idx].address_fmt = DCP_ADDR_FMT_INTERCHANGE_TILED;

            wire.compression_info[idx].tile_w = layout.tile_w;
            wire.compression_info[idx].tile_h = layout.tile_h;
            wire.compression_info[idx].data_offset = rel_off;
            wire.compression_info[idx].metadata_offset = rel_off.saturating_add(layout.meta_offset);
            wire.compression_info[idx].meta_bytes = layout.meta_tile_bytes;
            wire.compression_info[idx].tiles_w = layout.width_tiles;
            wire.compression_info[idx].tiles_h = layout.height_tiles;
            wire.compression_info[idx].tile_bytes = layout.tile_bytes;
            wire.compression_info[idx].row_stride = row_stride;
            wire.compression_info[idx].compression_type = DCP_COMPRESSION_INTERCHANGE;
            total_size = total_size.saturating_add(plane_sz);
        } else {
            let stride = desc.pitches[idx];
            let plane_sz = stride.saturating_mul(ph);
            let bw = info.pel_w;
            let bh = info.pel_h;
            wire.planes[idx].tile_w = bw;
            wire.planes[idx].tile_h = bh;
            wire.planes[idx].stride = stride;
            wire.planes[idx].size = plane_sz;
            wire.planes[idx].tile_size = (bw as u16) * (bh as u16);
            wire.planes[idx].address_fmt = DCP_ADDR_FMT_LINEAR;
            total_size = total_size.saturating_add(plane_sz);
        }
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
