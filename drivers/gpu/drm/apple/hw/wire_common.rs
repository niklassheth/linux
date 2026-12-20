// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Untrusted wire structures shared across multiple DCP chip generations.
//!
//! All fields are byte-aligned little-endian primitives (`u8`, `[u8; N]`,
//! `Le16`, `Le32`, `Le64`) so reading from untrusted firmware memory cannot
//! cause unaligned access or invalid-enum/bool UB. Every layout has a
//! compile-time size assertion matching the reference C `static_assert`s.

#![allow(missing_docs)]

use core::mem::{offset_of, size_of};

use crate::wire::{Le32, Le64, WireRead, WireWrite};

/// Maximum surfaces per swap (`SWAP_SURFACES`).
pub(crate) const SWAP_SURFACES: usize = 4;

/// 2D rectangle wire layout (`struct dcp_rect`).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct RectWire {
    pub(crate) x: Le32,
    pub(crate) y: Le32,
    pub(crate) w: Le32,
    pub(crate) h: Le32,
}
const _: () = assert!(size_of::<RectWire>() == 16);

/// Base `struct dcp_surface` raw bytes (509 bytes, built by `plane.c`).
pub(crate) const DCP_SURFACE_BASE_SIZE: usize = 509;

/// Legacy 12.3 surface record (`base` + 7 bytes padding = 516 bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct SurfaceV12 {
    pub(crate) base: [u8; DCP_SURFACE_BASE_SIZE],
    pub(crate) padding: [u8; 7],
}
const _: () = assert!(size_of::<SurfaceV12>() == 516);
impl Default for SurfaceV12 {
    fn default() -> Self {
        Self {
            base: [0; DCP_SURFACE_BASE_SIZE],
            padding: [0; 7],
        }
    }
}

/// 13.5 / 14.7 / 26.6 surface record (`base` + 47 bytes padding = 0x22c bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct SurfaceModern {
    pub(crate) base: [u8; DCP_SURFACE_BASE_SIZE],
    pub(crate) padding: [u8; 47],
}
const _: () = assert!(size_of::<SurfaceModern>() == 0x22c);
impl Default for SurfaceModern {
    fn default() -> Self {
        Self {
            base: [0; DCP_SURFACE_BASE_SIZE],
            padding: [0; 47],
        }
    }
}

/// Legacy `struct dcp_iouserclient` / `struct io_user_client` (16 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct IoUserClient {
    pub(crate) handle: Le64,
    pub(crate) unk: Le32,
    pub(crate) flag1: u8,
    pub(crate) flag2: u8,
    pub(crate) padding: [u8; 2],
}
const _: () = assert!(size_of::<IoUserClient>() == 16);

/// `A412`/`A413` `set_digital_out_mode` request (8 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct SetDigitalOutModeReq {
    pub(crate) color_mode_id: Le32,
    pub(crate) timing_mode_id: Le32,
}
const _: () = assert!(size_of::<SetDigitalOutModeReq>() == 8);
unsafe impl WireWrite for SetDigitalOutModeReq {}

/// `A439`/`A440`/`A442` `set_parameter_dcp` request (0x28 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct SetParameterReq {
    pub(crate) param: Le32,
    pub(crate) value: [Le64; 4],
    pub(crate) count: Le32,
}
const _: () = assert!(size_of::<SetParameterReq>() == 0x28);
unsafe impl WireWrite for SetParameterReq {}

/// `A422`/`A423` `set_matrix` request (0x50 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct SetMatrixReq {
    pub(crate) location: Le32,
    pub(crate) matrix: [Le64; 9],
    pub(crate) matrix_null: u8,
    pub(crate) padding: [u8; 3],
}
const _: () = assert!(size_of::<SetMatrixReq>() == 0x50);
unsafe impl WireWrite for SetMatrixReq {}

/// `A426`/`A427` `get_color_remap_mode` request (8 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct GetColorRemapModeReq {
    pub(crate) mode: Le32,
    pub(crate) mode_null: u8,
    pub(crate) padding: [u8; 3],
}
const _: () = assert!(size_of::<GetColorRemapModeReq>() == 8);
unsafe impl WireWrite for GetColorRemapModeReq {}

/// `A426`/`A427` `get_color_remap_mode` response (8 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct GetColorRemapModeResp {
    pub(crate) mode: Le32,
    pub(crate) ret: Le32,
}
const _: () = assert!(size_of::<GetColorRemapModeResp>() == 8);
unsafe impl WireRead for GetColorRemapModeResp {}

/// `A455`/`A458` `last_client_close` request (4 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct LastClientCloseReq {
    pub(crate) unkint_null: u8,
    pub(crate) padding: [u8; 3],
}
const _: () = assert!(size_of::<LastClientCloseReq>() == 4);
unsafe impl WireWrite for LastClientCloseReq {}

/// 26.6 boolean argument (`value` + 3 bytes `0xaa` padding).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct BoolArgV26 {
    pub(crate) value: u8,
    pub(crate) padding: [u8; 3],
}
const _: () = assert!(size_of::<BoolArgV26>() == 0x4);
unsafe impl WireWrite for BoolArgV26 {}
unsafe impl WireRead for BoolArgV26 {}

impl BoolArgV26 {
    #[inline]
    pub(crate) const fn new(val: bool) -> Self {
        Self {
            value: if val { 1 } else { 0 },
            padding: [0xaa, 0xaa, 0xaa],
        }
    }
}

/// Legacy `set_power_state` request (12 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct SetPowerStateReqLegacy {
    pub(crate) state: Le64,
    pub(crate) unkbool: u8,
    pub(crate) unkint_null: u8,
    pub(crate) padding: [u8; 2],
}
const _: () = assert!(size_of::<SetPowerStateReqLegacy>() == 12);
unsafe impl WireWrite for SetPowerStateReqLegacy {}

/// 26.6 `set_power_state` request (16 bytes, 4 transition flags + `0xaa` padding).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct SetPowerStateReqV26 {
    pub(crate) state: Le64,
    pub(crate) flags: [u8; 4],
    pub(crate) result_is_null: u8,
    pub(crate) padding: [u8; 3],
}
const _: () = assert!(size_of::<SetPowerStateReqV26>() == 0x10);
unsafe impl WireWrite for SetPowerStateReqV26 {}

/// `set_power_state` response (8 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct SetPowerStateResp {
    pub(crate) unkint: Le32,
    pub(crate) ret: Le32,
}
const _: () = assert!(size_of::<SetPowerStateResp>() == 8);
unsafe impl WireRead for SetPowerStateResp {}

/// 26.6 `get_mode_info` (`A475`) request (0x7c bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct GetModeInfoReqV26 {
    pub(crate) mode: [u8; 0x64],
    pub(crate) mode_null: u8,
    pub(crate) padding0: [u8; 3],
    pub(crate) opaque: Le64,
    pub(crate) timing_mode_id: Le32,
    pub(crate) color_mode_id: Le32,
    pub(crate) result_null: u8,
    pub(crate) padding1: [u8; 3],
}
const _: () = assert!(size_of::<GetModeInfoReqV26>() == 0x7c);
unsafe impl WireWrite for GetModeInfoReqV26 {}

/// 26.6 `get_mode_info` response (0x74 bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct GetModeInfoRespV26 {
    pub(crate) opaque: [u8; 0x74],
}
const _: () = assert!(size_of::<GetModeInfoRespV26>() == 0x74);
unsafe impl WireRead for GetModeInfoRespV26 {}

/// Legacy `abort_swaps_dcp` request (20 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct AbortSwapsReqLegacy {
    pub(crate) client: IoUserClient,
    pub(crate) client_null: u8,
    pub(crate) pad: [u8; 3],
}
const _: () = assert!(size_of::<AbortSwapsReqLegacy>() == 20);
unsafe impl WireWrite for AbortSwapsReqLegacy {}

/// Legacy `abort_swaps_dcp` response (20 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct AbortSwapsRespLegacy {
    pub(crate) client: IoUserClient,
    pub(crate) ret: Le32,
}
const _: () = assert!(size_of::<AbortSwapsRespLegacy>() == 20);
unsafe impl WireRead for AbortSwapsRespLegacy {}

/// 26.6 `abort_swaps_dcp` request (8 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct AbortSwapsReqV26 {
    pub(crate) client: Le64,
}
const _: () = assert!(size_of::<AbortSwapsReqV26>() == 0x8);
unsafe impl WireWrite for AbortSwapsReqV26 {}

/// `D201` `map_piodma` request (12 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct MapBufReq {
    pub(crate) buffer: Le64,
    pub(crate) unk: u8,
    pub(crate) buf_null: u8,
    pub(crate) vaddr_null: u8,
    pub(crate) dva_null: u8,
}
const _: () = assert!(size_of::<MapBufReq>() == 12);
unsafe impl WireRead for MapBufReq {}

/// Legacy `D201` `map_piodma` response (20 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct MapBufRespLegacy {
    pub(crate) vaddr: Le64,
    pub(crate) dva: Le64,
    pub(crate) ret: Le32,
}
const _: () = assert!(size_of::<MapBufRespLegacy>() == 20);
unsafe impl WireWrite for MapBufRespLegacy {}

/// 26.6 `D201` `map_piodma` response (16 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct MapBufRespV26 {
    pub(crate) buffer: Le32,
    pub(crate) dva: Le64,
    pub(crate) ret: Le32,
}
const _: () = assert!(size_of::<MapBufRespV26>() == 0x10);
unsafe impl WireWrite for MapBufRespV26 {}

/// Legacy `D202` `unmap_piodma` request (26 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct UnmapPiodmaReqLegacy {
    pub(crate) buffer: Le64,
    pub(crate) vaddr: Le64,
    pub(crate) dva: Le64,
    pub(crate) unk: u8,
    pub(crate) buf_null: u8,
}
const _: () = assert!(size_of::<UnmapPiodmaReqLegacy>() == 26);
unsafe impl WireRead for UnmapPiodmaReqLegacy {}

/// 26.6 `D202` `unmap_piodma` request (24 bytes; `mapped_buffer` is u32).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct UnmapPiodmaReqV26 {
    pub(crate) buffer: Le64,
    pub(crate) mapped_buffer: Le32,
    pub(crate) dva: Le64,
    pub(crate) unk: u8,
    pub(crate) buf_null: u8,
    pub(crate) padding: [u8; 2],
}
const _: () = assert!(size_of::<UnmapPiodmaReqV26>() == 0x18);
const _: () = assert!(offset_of!(UnmapPiodmaReqV26, mapped_buffer) == 8);
const _: () = assert!(offset_of!(UnmapPiodmaReqV26, dva) == 12);
const _: () = assert!(offset_of!(UnmapPiodmaReqV26, unk) == 20);
unsafe impl WireRead for UnmapPiodmaReqV26 {}

/// `D451` `allocate_buffer` request (20 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct AllocateBufferReq {
    pub(crate) unk0: Le32,
    pub(crate) size: Le64,
    pub(crate) unk2: Le32,
    pub(crate) paddr_null: u8,
    pub(crate) dva_null: u8,
    pub(crate) dva_size_null: u8,
    pub(crate) padding: u8,
}
const _: () = assert!(size_of::<AllocateBufferReq>() == 20);
unsafe impl WireRead for AllocateBufferReq {}

/// `D451` `allocate_buffer` response (28 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct AllocateBufferResp {
    pub(crate) paddr: Le64,
    pub(crate) dva: Le64,
    pub(crate) dva_size: Le64,
    pub(crate) mem_desc_id: Le32,
}
const _: () = assert!(size_of::<AllocateBufferResp>() == 28);
unsafe impl WireWrite for AllocateBufferResp {}

/// `D452` `map_physical` request (24 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct MapPhysicalReq {
    pub(crate) paddr: Le64,
    pub(crate) size: Le64,
    pub(crate) flags: Le32,
    pub(crate) dva_null: u8,
    pub(crate) dva_size_null: u8,
    pub(crate) padding: [u8; 2],
}
const _: () = assert!(size_of::<MapPhysicalReq>() == 24);
unsafe impl WireRead for MapPhysicalReq {}

/// `D452` `map_physical` response (20 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct MapPhysicalResp {
    pub(crate) dva: Le64,
    pub(crate) dva_size: Le64,
    pub(crate) mem_desc_id: Le32,
}
const _: () = assert!(size_of::<MapPhysicalResp>() == 20);
unsafe impl WireWrite for MapPhysicalResp {}

/// Legacy `D003` `rt_bandwidth` response (52 bytes; M1/M2/M4).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct RtBandwidthLegacy {
    pub(crate) unk1: Le64,
    pub(crate) reg_scratch: Le64,
    pub(crate) reg_doorbell: Le64,
    pub(crate) unk2: Le32,
    pub(crate) doorbell_bit: Le32,
    pub(crate) padding: [Le32; 7],
}
const _: () = assert!(size_of::<RtBandwidthLegacy>() == 60);
unsafe impl WireWrite for RtBandwidthLegacy {}

/// Compact 20-byte `D003` `rt_bandwidth` response (T8140).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct RtBandwidthCompact {
    pub(crate) scratch: Le64,
    pub(crate) doorbell: Le64,
    pub(crate) bit: Le32,
}
const _: () = assert!(size_of::<RtBandwidthCompact>() == 20);
unsafe impl WireWrite for RtBandwidthCompact {}

/// Legacy `D006` `set_frame_sync_props` request (32 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct SetFrameSyncPropsReqLegacy {
    pub(crate) props: [u8; 28],
    pub(crate) props_null: u8,
    pub(crate) padding: [u8; 3],
}
const _: () = assert!(size_of::<SetFrameSyncPropsReqLegacy>() == 32);
unsafe impl WireRead for SetFrameSyncPropsReqLegacy {}

/// 26.6 `D006` `set_frame_sync_props` request (0x54 bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct SetFrameSyncPropsReqV26 {
    pub(crate) props: [u8; 0x50],
    pub(crate) opaque: [u8; 0x4],
}
const _: () = assert!(size_of::<SetFrameSyncPropsReqV26>() == 0x54);
unsafe impl WireRead for SetFrameSyncPropsReqV26 {}

/// 26.6 `D006` `set_frame_sync_props` response (0x50 bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct SetFrameSyncPropsRespV26 {
    pub(crate) props: [u8; 0x50],
}
const _: () = assert!(size_of::<SetFrameSyncPropsRespV26>() == 0x50);
unsafe impl WireWrite for SetFrameSyncPropsRespV26 {}

/// 26.6 `D114` / `D561` serialized dictionary passthrough request (0x1044 bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct DictPassthroughReqV26 {
    pub(crate) key: [u8; 0x40],
    pub(crate) value: [u8; 0x1000],
    pub(crate) value_null: u8,
    pub(crate) padding: [u8; 3],
}
const _: () = assert!(size_of::<DictPassthroughReqV26>() == 0x1044);
unsafe impl WireRead for DictPassthroughReqV26 {}

/// 26.6 `D114` dictionary passthrough response (0x1004 bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct DictPassthroughRespV26 {
    pub(crate) value: [u8; 0x1000],
    pub(crate) ret: u8,
    pub(crate) padding: [u8; 3],
}
const _: () = assert!(size_of::<DictPassthroughRespV26>() == 0x1004);
unsafe impl WireWrite for DictPassthroughRespV26 {}

/// `D300` `pr_publish` property payload (0x10 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct IomfbPropertyWire {
    pub(crate) id: Le32,
    pub(crate) value: Le32,
    pub(crate) opaque: [u8; 8],
}
const _: () = assert!(size_of::<IomfbPropertyWire>() == 0x10);
unsafe impl WireRead for IomfbPropertyWire {}

/// 26.6 `D575` `hotplug` request (0x58 bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct HotplugReqV26 {
    pub(crate) connected: Le64,
    pub(crate) opaque: [u8; 0x50],
}
const _: () = assert!(size_of::<HotplugReqV26>() == 0x58);
unsafe impl WireRead for HotplugReqV26 {}

/// 26.6 `D575` `hotplug` response (0x4c bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct HotplugRespV26 {
    pub(crate) opaque: [u8; 0x4c],
}
const _: () = assert!(size_of::<HotplugRespV26>() == 0x4c);
unsafe impl WireWrite for HotplugRespV26 {}

/// `D125`/`D124` `read_edt_data` request (0x64 bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct ReadEdtDataReq {
    pub(crate) key: [u8; 0x40],
    pub(crate) count: Le32,
    pub(crate) value: [Le32; 8],
}
const _: () = assert!(size_of::<ReadEdtDataReq>() == 0x64);
unsafe impl WireRead for ReadEdtDataReq {}

/// 26.6 `D125` `read_edt_data` response (0x24 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct ReadEdtDataRespV26 {
    pub(crate) value: [Le32; 8],
    pub(crate) ret: u8,
    pub(crate) padding: [u8; 3],
}
const _: () = assert!(size_of::<ReadEdtDataRespV26>() == 0x24);
unsafe impl WireWrite for ReadEdtDataRespV26 {}

/// 26.6 `D592` `swap_complete_intent_gated` request (0x14 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct SwapCompleteIntentV26 {
    pub(crate) swap_id: Le32,
    pub(crate) unk_bool: u8,
    pub(crate) unk_int: Le32,
    pub(crate) width: Le32,
    pub(crate) height: Le32,
    pub(crate) padding: [u8; 3],
}
const _: () = assert!(size_of::<SwapCompleteIntentV26>() == 0x14);
unsafe impl WireRead for SwapCompleteIntentV26 {}

/// 26.6 `D590` `swap_complete` payload (0x730 bytes; `timestamps` at `0x27`).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct SwapCompleteV26 {
    pub(crate) swap_id: Le32,
    pub(crate) opaque: [u8; 0x23],
    pub(crate) timestamps: [Le64; 5],
    pub(crate) opaque_tail: [u8; 0x6e1],
}
const _: () = assert!(size_of::<SwapCompleteV26>() == 0x730);
const _: () = assert!(offset_of!(SwapCompleteV26, timestamps) == 0x27);
/// Byte offset of `SwapCompleteV26::timestamps[0]` (24 MHz DCP swap-receipt clock).
pub(crate) const SWAP_COMPLETE_V26_TS0_OFFSET: usize = offset_of!(SwapCompleteV26, timestamps);
const _: () = assert!(SWAP_COMPLETE_V26_TS0_OFFSET == 0x27);
/// Byte offset of `SwapCompleteV26::timestamps[2]` (24 MHz presentation clock).
pub(crate) const SWAP_COMPLETE_V26_TS2_OFFSET: usize =
    offset_of!(SwapCompleteV26, timestamps) + 2 * size_of::<Le64>();
const _: () = assert!(SWAP_COMPLETE_V26_TS2_OFFSET == 0x37);
unsafe impl WireRead for SwapCompleteV26 {}

/// 26.6 `A406` `swap_start` request (0x10 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct SwapStartReqV26 {
    pub(crate) swap_id: Le32,
    pub(crate) client: Le64,
    pub(crate) swap_id_null: u8,
    pub(crate) padding: [u8; 3],
}
const _: () = assert!(size_of::<SwapStartReqV26>() == 0x10);
unsafe impl WireWrite for SwapStartReqV26 {}

/// 26.6 `A406` `swap_start` response (0x8 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct SwapStartRespV26 {
    pub(crate) swap_id: Le32,
    pub(crate) ret: Le32,
}
const _: () = assert!(size_of::<SwapStartRespV26>() == 0x8);
unsafe impl WireRead for SwapStartRespV26 {}

/// 26.6 `A407`/`A408` `swap_submit` response (0xc bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct SwapSubmitRespV26 {
    pub(crate) unk_out_bool: u8,
    pub(crate) unk_u32_out: Le32,
    pub(crate) ret: Le32,
    pub(crate) padding: [u8; 3],
}
const _: () = assert!(size_of::<SwapSubmitRespV26>() == 0xc);
unsafe impl WireRead for SwapSubmitRespV26 {}

/// `D115` `get_tiling_state` request (16 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct GetTilingStateReq {
    pub(crate) event: Le32,
    pub(crate) param: Le32,
    pub(crate) value: Le32,
    pub(crate) value_null: u8,
    pub(crate) padding: [u8; 3],
}
const _: () = assert!(size_of::<GetTilingStateReq>() == 16);
unsafe impl WireRead for GetTilingStateReq {}

/// `D115` `get_tiling_state` response (8 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct GetTilingStateResp {
    pub(crate) value: Le32,
    pub(crate) ret: Le32,
}
const _: () = assert!(size_of::<GetTilingStateResp>() == 8);
unsafe impl WireWrite for GetTilingStateResp {}

/// `D128` `prop_chunk` request (0x1008 bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct PropChunkReq {
    pub(crate) data: [u8; 0x1000],
    pub(crate) offset: Le32,
    pub(crate) length: Le32,
}
const _: () = assert!(size_of::<PropChunkReq>() == 0x1008);
unsafe impl WireRead for PropChunkReq {}

/// `D129` `prop_end` request (0x40 bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct PropEndReq {
    pub(crate) key: [u8; 0x40],
}
const _: () = assert!(size_of::<PropEndReq>() == 0x40);
unsafe impl WireRead for PropEndReq {}

/// `D401` `get_uint_prop` / `D414` `sr_set_property_int` request (0x50 bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct ObjPropIntReq {
    pub(crate) obj: [u8; 4],
    pub(crate) key: [u8; 0x40],
    pub(crate) value: Le64,
    pub(crate) value_null: u8,
    pub(crate) padding: [u8; 3],
}
const _: () = assert!(size_of::<ObjPropIntReq>() == 0x50);
unsafe impl WireRead for ObjPropIntReq {}

/// `D401` `get_uint_prop` response (12 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct GetUintPropResp {
    pub(crate) value: Le64,
    pub(crate) ret: u8,
    pub(crate) padding: [u8; 3],
}
const _: () = assert!(size_of::<GetUintPropResp>() == 12);
unsafe impl WireWrite for GetUintPropResp {}

/// `D411` `map_reg` request (13.2+ / 26.6: 16 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct MapRegReqModern {
    pub(crate) obj: [u8; 4],
    pub(crate) index: Le32,
    pub(crate) flags: Le32,
    pub(crate) unk_u64_null: u8,
    pub(crate) addr_null: u8,
    pub(crate) length_null: u8,
    pub(crate) padding: u8,
}
const _: () = assert!(size_of::<MapRegReqModern>() == 16);
unsafe impl WireRead for MapRegReqModern {}

/// `D411` `map_reg` response (13.2+ / 26.6: 28 bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct MapRegRespModern {
    pub(crate) dva: Le64,
    pub(crate) addr: Le64,
    pub(crate) length: Le64,
    pub(crate) ret: Le32,
}
const _: () = assert!(size_of::<MapRegRespModern>() == 28);
unsafe impl WireWrite for MapRegRespModern {}
