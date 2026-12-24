// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Apple A18 Pro / MacBook Neo (`t8140`) DCP backend.
//!
//! Pinned to macOS 26.6.2 firmware ABI:
//! - 4-surface `SwapSubmitReq` (`0xe9c` bytes; omits M4's `surf2[6]` array)
//! - Extended linear-nits brightness (`bl_limit_nits` @ `0x376`, `bl_scale` @ `0x37e`,
//!   `bl_scale_inverse` @ `0x3e6`); brightness swaps require active planes
//! - External DPTX on `0x2c` (1 port, release group 8, 32B+12B/lane drive settings)

#![allow(missing_docs)]

use core::mem::{offset_of, size_of};

use crate::common::modes::{milli_nits_to_binary64, BINARY64_ONE};
use crate::hw::wire_common::*;
use crate::wire::{Le32, Le64, WireWrite};

/// Private untrusted wire layouts for A18 Pro (`t8140`) 26.6.2 firmware.
pub(crate) mod wire {
    use super::*;

    /// T8140 26.6 `struct dcp_swap_v26_6_t8140` (`0x588` bytes).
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
        pub(crate) unk_v14_7: [u8; 0x48],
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
        pub(crate) unk_2cc: [u8; 0x40],
        pub(crate) bl_update: Le32,
        pub(crate) bl_flags: [u8; 6],
        pub(crate) bl_nits: Le64,
        pub(crate) unk_366: [u8; 0x10],
        pub(crate) bl_limit_nits: Le64,
        pub(crate) bl_scale: Le64,
        pub(crate) unk_386: [u8; 0xb],
        pub(crate) unk_391: [u8; 0x55],
        pub(crate) bl_scale_inverse: Le64,
        pub(crate) unk_3ee: [u8; 0xea],
        pub(crate) unk_14_7_2: [u8; 0x30],
        pub(crate) unk_26_6: [u8; 0x16],
        pub(crate) presents_surface: u8,
        pub(crate) unk_26_6_17: [u8; 0x51],
        pub(crate) has_completion: u8,
        pub(crate) unk_26_6_69: [u8; 0x17],
    }

    const _: () = assert!(size_of::<SwapRecord>() == 0x588);
    const _: () = assert!(offset_of!(SwapRecord, bl_update) == 0x354);
    const _: () = assert!(offset_of!(SwapRecord, bl_flags) == 0x358);
    const _: () = assert!(offset_of!(SwapRecord, bl_nits) == 0x35e);
    const _: () = assert!(offset_of!(SwapRecord, bl_limit_nits) == 0x376);
    const _: () = assert!(offset_of!(SwapRecord, bl_scale) == 0x37e);
    const _: () = assert!(offset_of!(SwapRecord, bl_scale_inverse) == 0x3e6);

    /// T8140 26.6 4-surface `struct dcp_swap_submit_req_v26_6_t8140` (`0xe9c` bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub(crate) struct SwapSubmitReq {
        pub(crate) swap: SwapRecord,
        pub(crate) surf: [SurfaceModern; SWAP_SURFACES],
        pub(crate) surf_iova: [Le64; SWAP_SURFACES],
        pub(crate) unk_u64_a: [Le64; SWAP_SURFACES],
        pub(crate) unk_bool: u8,
        pub(crate) unk_double: Le64,
        pub(crate) unk_u64: Le64,
        pub(crate) unk_bool2: u8,
        pub(crate) clear: Le32,
        pub(crate) unk_u32_ptr: Le32,
        pub(crate) swap_null: u8,
        pub(crate) surf_null: [u8; SWAP_SURFACES],
        pub(crate) unk_out_bool_null: u8,
        pub(crate) unk_u32_ptr_null: u8,
        pub(crate) unk_u32_out_null: u8,
        pub(crate) padding_t8140: [u8; 2],
    }

    const _: () = assert!(size_of::<SwapSubmitReq>() == 0xe9c);
    const _: () = assert!(offset_of!(SwapSubmitReq, surf_iova) == 0xe38);

    unsafe impl WireWrite for SwapSubmitReq {}

    impl SwapRecord {
        /// Encodes T8140 linear-nits brightness update into this swap record.
        pub(crate) fn set_brightness(&mut self, milli_nits: u32, max_milli_nits: u32) {
            let nits_f64 = milli_nits_to_binary64(milli_nits);
            let limit_f64 = milli_nits_to_binary64(if max_milli_nits > 0 {
                max_milli_nits
            } else {
                420_000
            });
            self.bl_update = Le32::new(1);
            self.bl_flags[0] = 1;
            self.bl_flags[1] = 1;
            self.bl_nits = Le64::new(nits_f64);
            self.bl_limit_nits = Le64::new(limit_f64);
            self.bl_scale = Le64::new(BINARY64_ONE);
            self.bl_scale_inverse = Le64::new(BINARY64_ONE);
        }
    }
}
