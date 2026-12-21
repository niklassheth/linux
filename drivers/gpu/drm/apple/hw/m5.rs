// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Apple M5 / M5 Pro (`t8142`, `t6050`) DCP backend — pinned to macOS 27.3.0 firmware ABI.
//!
//! Key M5 27.3 protocol differences from M4 26.6.2:
//! - Extended `SwapRecord` (`0x830` bytes; `presents_surface` at `0x58e`,
//!   `has_completion` at `0x811`)
//! - `SwapSubmitReq` (`0x1e80` bytes; `surf` @ `0x830`, `surf_iova` @ `0x10e0`)
//! - Compact 20-byte `AllocateBufferResp` (omits legacy `paddr` word)
//! - Compact 20-byte `D003` `rt_bandwidth` returning scratch address only (no doorbell)
//! - Startup opens client (`A451`) BEFORE `start_signal` (`A400`), with deferred
//!   open reply until `D120` and nested boot/property callbacks complete
//! - Renumbered methods (`A027`, `A400`, `A451`, `A456`, `A457`, `A464`, `A535`, `A536`)

#![allow(missing_docs)]

use core::mem::{offset_of, size_of};

use crate::common::modes::{milli_nits_to_binary64, BINARY64_ONE};
use crate::hw::wire_common::*;
use crate::wire::{Le32, Le64, WireWrite};

/// Private untrusted wire layouts for M5 (`t8142` / `t6050`) 27.3.0 firmware.
pub(crate) mod wire {
    use super::*;

    /// M5 `D451` `allocate_buffer` response (20 bytes; omits legacy `paddr`).
    #[derive(Copy, Clone, Default)]
    #[repr(C)]
    pub(crate) struct AllocateBufferResp {
        pub(crate) dva: Le64,
        pub(crate) dva_size: Le64,
        pub(crate) mem_desc_id: Le32,
    }
    const _: () = assert!(size_of::<AllocateBufferResp>() == 20);
    const _: () = assert!(offset_of!(AllocateBufferResp, dva_size) == 8);
    const _: () = assert!(offset_of!(AllocateBufferResp, mem_desc_id) == 16);
    unsafe impl WireWrite for AllocateBufferResp {}

    /// M5 `dcp_swap` record (`0x830` bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub(crate) struct SwapRecord {
        pub(crate) ts1: Le64,
        pub(crate) ts2: Le64,
        pub(crate) unk_10: Le64,
        pub(crate) unk_18: Le64,
        pub(crate) ts64_unk: Le64,
        pub(crate) unk_28: Le64,
        pub(crate) ts3: Le64,
        pub(crate) unk_38: Le64,
        pub(crate) flags1: Le64,
        pub(crate) flags2: Le64,
        pub(crate) unk_v14_7: [u8; 0x88],
        pub(crate) swap_id: Le32,
        pub(crate) surf_ids: [Le32; SWAP_SURFACES],
        pub(crate) src_rect: [RectWire; SWAP_SURFACES],
        pub(crate) surf_flags: [Le32; SWAP_SURFACES],
        pub(crate) surf_unk: [Le32; SWAP_SURFACES],
        pub(crate) dst_rect: [RectWire; SWAP_SURFACES],
        pub(crate) swap_enabled: Le32,
        pub(crate) swap_completed: Le32,
        pub(crate) bg_color: Le32,
        pub(crate) unk_110: [u8; 0x30],
        pub(crate) active_region_en: [Le32; SWAP_SURFACES],
        pub(crate) active_regions: [RectWire; SWAP_SURFACES],
        pub(crate) unk_190: [u8; 0x138],
        pub(crate) unk_2c8: Le32,
        pub(crate) unk_2cc: [u8; 0x60],
        pub(crate) bl_update: Le32,
        pub(crate) bl_flags: [u8; 6],
        pub(crate) bl_nits: Le64,
        pub(crate) _pad_3c6: [u8; 8],
        pub(crate) bl_limit_nits_alt: Le64,
        pub(crate) bl_limit_nits: Le64,
        pub(crate) bl_scale: Le64,
        pub(crate) bl_scale_alt: Le64,
        pub(crate) unk_3ee_pad: [u8; 3],
        pub(crate) unk_391: [u8; 0x55],
        pub(crate) bl_scale_inverse: Le64,
        pub(crate) unk_3ee: [u8; 0xea],
        pub(crate) unk_14_7_2: [u8; 0x30],
        pub(crate) unk_flags: Le32,
        pub(crate) unk_flags2: Le32,
        pub(crate) reserved_m5_prefix: [u8; 8],
        pub(crate) unk_26_6: [u8; 0x16],
        pub(crate) presents_surface: u8,
        pub(crate) reserved_m5_middle: [u8; 0x282],
        pub(crate) has_completion: u8,
        pub(crate) reserved_m5_tail: [u8; 0x1e],
    }

    const _: () = assert!(size_of::<SwapRecord>() == 0x830);
    const _: () = assert!(offset_of!(SwapRecord, swap_id) == 0xd8);
    const _: () = assert!(offset_of!(SwapRecord, src_rect) == 0xec);
    const _: () = assert!(offset_of!(SwapRecord, dst_rect) == 0x14c);
    const _: () = assert!(offset_of!(SwapRecord, bl_update) == 0x3b4);
    const _: () = assert!(offset_of!(SwapRecord, bl_nits) == 0x3be);
    const _: () = assert!(offset_of!(SwapRecord, bl_limit_nits_alt) == 0x3ce);
    const _: () = assert!(offset_of!(SwapRecord, bl_limit_nits) == 0x3d6);
    const _: () = assert!(offset_of!(SwapRecord, bl_scale) == 0x3de);
    const _: () = assert!(offset_of!(SwapRecord, bl_scale_alt) == 0x3e6);
    const _: () = assert!(offset_of!(SwapRecord, bl_scale_inverse) == 0x446);
    const _: () = assert!(offset_of!(SwapRecord, presents_surface) == 0x58e);
    const _: () = assert!(offset_of!(SwapRecord, has_completion) == 0x811);

    /// M5 `dcp_swap_submit_req` (`0x1e80` bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub(crate) struct SwapSubmitReq {
        pub(crate) swap: SwapRecord,
        pub(crate) surf: [SurfaceModern; SWAP_SURFACES],
        pub(crate) surf_iova: [Le64; SWAP_SURFACES],
        pub(crate) unk_u64_a: [Le64; SWAP_SURFACES],
        pub(crate) surf2: [SurfaceModern; 6],
        pub(crate) surf2_iova: [Le64; 6],
        pub(crate) unk_bool: u8,
        pub(crate) unk_double: Le64,
        pub(crate) unk_u64: Le64,
        pub(crate) unk_bool2: u8,
        pub(crate) clear: Le32,
        pub(crate) unk_u32_ptr: Le32,
        pub(crate) swap_null: u8,
        pub(crate) surf_null: [u8; SWAP_SURFACES],
        pub(crate) surf2_null: [u8; 6],
        pub(crate) unk_out_bool_null: u8,
        pub(crate) unk_u32_ptr_null: u8,
        pub(crate) unk_u32_out_null: u8,
    }

    const _: () = assert!(size_of::<SwapSubmitReq>() == 0x1e80);
    const _: () = assert!(offset_of!(SwapSubmitReq, surf) == 0x830);
    const _: () = assert!(offset_of!(SwapSubmitReq, surf_iova) == 0x10e0);
    unsafe impl WireWrite for SwapSubmitReq {}

    impl SwapRecord {
        /// Encodes M5 / M5 Pro (`K114s`) A457 linear-nits brightness configuration:
        /// - First swap after power-on: `bl_update = 0x10001`, `bl_flags = [0, 1, 1, 1, 1, 0]`,
        ///   `bl_limit_nits = maximum`, `bl_scale = bl_scale_inverse = 1.0`.
        /// - Limit change: `bl_update = 1`, `bl_flags = [1, 1, 0, 0, 0, 0]`, limit written
        ///   to both `bl_limit_nits_alt` (`0x3ce`) and `bl_limit_nits` (`0x3d6`).
        /// - Plain nits update: `bl_update = 1`, `bl_flags = [0; 6]`, `bl_nits` only.
        pub(crate) fn set_brightness(
            &mut self,
            milli_nits: u32,
            maximum_milli_nits: u32,
            first_swap: bool,
            limit_changed: bool,
        ) {
            self.bl_nits = Le64::new(milli_nits_to_binary64(milli_nits));
            if first_swap {
                self.bl_update = Le32::new(0x0001_0001);
                self.bl_flags = [0, 1, 1, 1, 1, 0];
                if maximum_milli_nits != 0 {
                    self.bl_limit_nits = Le64::new(milli_nits_to_binary64(maximum_milli_nits));
                }
                self.bl_scale = Le64::new(BINARY64_ONE);
                self.bl_scale_alt = Le64::new(BINARY64_ONE);
                self.bl_scale_inverse = Le64::new(BINARY64_ONE);
            } else if limit_changed && maximum_milli_nits != 0 {
                let lim = Le64::new(milli_nits_to_binary64(maximum_milli_nits));
                self.bl_update = Le32::new(1);
                self.bl_flags = [1, 1, 0, 0, 0, 0];
                self.bl_limit_nits_alt = lim;
                self.bl_limit_nits = lim;
            } else {
                self.bl_update = Le32::new(1);
                self.bl_flags = [0; 6];
            }
        }
    }
}
