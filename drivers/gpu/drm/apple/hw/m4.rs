// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Apple M4 / M4 Pro / M4 Max (`t8132`, `t6040`, `t6041`) DCP backend.
//!
//! Pinned to macOS 26.6.2 firmware ABI:
//! - 10-surface (`surf[4]` + `surf2[6]`) `SwapSubmitReq` (`0x1bd8` bytes)
//! - IEEE-754 binary64 nits brightness (`bl_nits` at `0x35e`)
//! - `D006` 84/80-byte `set_frame_sync_props` (clearing flags at offsets 73..75)
//! - `D114` 4 KiB serialized statistics dictionary passthrough
//! - `D561` `IOMFBDisplayRefresh` compact-dict VRR refresh interval parser
//! - `D202` 24-byte `unmap_piodma` with 32-bit `mapped_buffer`
//! - `A414` (`prepare_wake`) / `A474` (`finish_wake`) / `A500` (`retained_dcp_power`)
//! - DT-parameterized hardware topology (`t8132` DPTX on `0x2a` with engine
//!   retirement vs `t6041-dcpext` DPTX on `0x2c`)

#![allow(missing_docs)]

use core::mem::{offset_of, size_of};

use crate::common::modes::milli_nits_to_binary64;
use crate::hw::wire_common::*;
use crate::wire::{Le32, Le64, WireWrite};

/// Private untrusted wire layouts for M4 26.6.2 firmware.
pub(crate) mod wire {
    use super::*;

    /// M4 26.6 `struct dcp_swap_v26_6_0` (`0x588` bytes).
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
        pub(crate) unk_2f3: [u8; 0x2b],
        pub(crate) unk_320: [u8; 0x13f],
        pub(crate) unk_14_7_2: [u8; 0x30],
        pub(crate) unk_flags: Le32,
        pub(crate) unk_flags2: Le32,
        pub(crate) unk_26_6: [u8; 0x16],
        pub(crate) presents_surface: u8,
        pub(crate) unk_26_6_17: [u8; 0x51],
        pub(crate) has_completion: u8,
        pub(crate) unk_26_6_69: [u8; 0x17],
    }

    const _: () = assert!(size_of::<SwapRecord>() == 0x588);
    const _: () = assert!(offset_of!(SwapRecord, ts1) == 0x0);
    const _: () = assert!(offset_of!(SwapRecord, ts2) == 0x8);
    const _: () = assert!(offset_of!(SwapRecord, ts64_unk) == 0x20);
    const _: () = assert!(offset_of!(SwapRecord, ts3) == 0x30);
    const _: () = assert!(offset_of!(SwapRecord, flags1) == 0x40);
    const _: () = assert!(offset_of!(SwapRecord, flags2) == 0x48);
    const _: () = assert!(offset_of!(SwapRecord, surf_flags) == 0xec);
    const _: () = assert!(offset_of!(SwapRecord, bl_update) == 0x354);
    const _: () = assert!(offset_of!(SwapRecord, bl_flags) == 0x358);
    const _: () = assert!(offset_of!(SwapRecord, bl_nits) == 0x35e);

    /// M4 26.6 `struct dcp_swap_submit_req_v26_6_0` (`0x1bd8` bytes).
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

    const _: () = assert!(size_of::<SwapSubmitReq>() == 0x1bd8);
    unsafe impl WireWrite for SwapSubmitReq {}

    impl SwapRecord {
        /// Encodes M4 binary64 brightness update (in milli-nits) into this swap record.
        pub(crate) fn set_brightness(&mut self, milli_nits: u32) {
            self.bl_update = Le32::new(1);
            self.bl_flags[1] = 1;
            self.bl_nits = Le64::new(milli_nits_to_binary64(milli_nits));
        }
    }
}

/// Handles M4 26.6 `D006` `set_frame_sync_props`: copies 80 request bytes and
/// clears the three flag bytes at offsets `73..76`.
pub(crate) fn handle_set_frame_sync_props(req: SetFrameSyncPropsReqV26) -> SetFrameSyncPropsRespV26 {
    let mut resp = SetFrameSyncPropsRespV26 { props: req.props };
    resp.props[73] = 0;
    resp.props[74] = 0;
    resp.props[75] = 0;
    resp
}
