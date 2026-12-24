// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Per-generation DCP wire layouts and firmware method catalogs.
//!
//! Only modern Apple Silicon firmware ABIs (M4 26.6.2 and M5 27.3.0) are
//! supported. All wire structs live in `wire_common`, `m4`, and `m5` with
//! compile-time `size_of!` and `offset_of!` layout assertions.

pub(crate) mod a18_pro;
pub(crate) mod m4;
pub(crate) mod m5;
pub(crate) mod wire_common;

use crate::config::IomfbAbi;
use crate::hw::wire_common::SetPowerStateReqV26;
use crate::wire::Le64;

/// Data-driven IOMFB BICS RPC method tags (`A491`..`A500`).
#[derive(Copy, Clone)]
pub(crate) struct BicsRpcTags {
    /// `A491`: upload calibration/BICS block (inline, TBICS DMA, or chunked).
    pub(crate) set_block: &'static [u8; 4],
    /// `A492`: query calibration/BICS block or run `fetch_machine`.
    pub(crate) get_block: &'static [u8; 4],
    /// `A494`: synchronous TBICS DMA read-back (`dir=1`).
    pub(crate) read_tbics: &'static [u8; 4],
    /// `A495`: start large-block async DCP -> AP DMA transfer.
    pub(crate) start_dma_read: &'static [u8; 4],
    /// `A497`: poll large-block async DMA status (`0` = idle/done, `5` = busy).
    pub(crate) poll_dma_read: &'static [u8; 4],
    /// `A498`: query exact byte size for large-block async DMA read-back.
    pub(crate) query_dma_size: &'static [u8; 4],
    /// `A500`: BICS control / task command (`0x1b` session lock, `0x05` update_bic).
    pub(crate) set_parameter: &'static [u8; 4],
}

/// Data-driven IOMFB wire ABI method tag and framing table.
///
/// Expresses wire-level differences between firmware generations as pure data
/// so shared engine/IOMFB logic never branches on `IomfbAbi` identity.
#[derive(Copy, Clone)]
pub(crate) struct IomfbAbiTable {
    /// Padding byte written in fixed-width boolean and power-state args (`0xaa` on M4, `0x00` on M5).
    pub(crate) pad_byte: u8,
    /// `D451` `allocate_buffer` reply omits the legacy `paddr` u64 (20 bytes vs 28 bytes).
    pub(crate) compact_alloc_resp: bool,
    pub(crate) late_init_signal: &'static [u8; 4],
    pub(crate) setup_video_limits: &'static [u8; 4],
    pub(crate) update_notify_clients: &'static [u8; 4],
    pub(crate) set_create_dfb: &'static [u8; 4],
    pub(crate) start_signal: &'static [u8; 4],
    pub(crate) first_client_open: &'static [u8; 4],
    pub(crate) swap_start: &'static [u8; 4],
    pub(crate) swap_submit: &'static [u8; 4],
    pub(crate) set_display_device: Option<&'static [u8; 4]>,
    pub(crate) set_digital_out_mode: &'static [u8; 4],
    pub(crate) set_matrix: &'static [u8; 4],
    pub(crate) create_default_fb: &'static [u8; 4],
    pub(crate) set_display_refresh_properties: &'static [u8; 4],
    pub(crate) flush_supports_power: &'static [u8; 4],
    pub(crate) abort_swaps: Option<&'static [u8; 4]>,
    pub(crate) set_power_state: &'static [u8; 4],
    pub(crate) retained_dcp_power: &'static [u8; 4],
    /// Optional BICS RPC method tags supported by this ABI.
    pub(crate) bics: Option<BicsRpcTags>,
}

impl IomfbAbiTable {
    /// M4 / M4 Pro / M4 Max (macOS 26.6.2) wire method table.
    pub(crate) const V26_6M4: Self = Self {
        pad_byte: 0xaa,
        compact_alloc_resp: false,
        late_init_signal: b"A000",
        setup_video_limits: b"A029",
        update_notify_clients: b"A035",
        set_create_dfb: b"A385",
        start_signal: b"A401",
        first_client_open: b"A457",
        swap_start: b"A406",
        swap_submit: b"A407",
        set_display_device: Some(b"A411"),
        set_digital_out_mode: b"A413",
        set_matrix: b"A423",
        create_default_fb: b"A446",
        set_display_refresh_properties: b"A465",
        flush_supports_power: b"A468",
        abort_swaps: Some(b"A469"),
        set_power_state: b"A473",
        retained_dcp_power: b"A500",
        bics: None,
    };

    /// A18 Pro / MacBook Neo (`t8140`, macOS 26.6.2) wire method table.
    pub(crate) const V26_6T8140: Self = Self {
        pad_byte: 0xaa,
        compact_alloc_resp: false,
        late_init_signal: b"A000",
        setup_video_limits: b"A029",
        update_notify_clients: b"A035",
        set_create_dfb: b"A385",
        start_signal: b"A401",
        first_client_open: b"A457",
        swap_start: b"A406",
        swap_submit: b"A407",
        set_display_device: Some(b"A411"),
        set_digital_out_mode: b"A413",
        set_matrix: b"A423",
        create_default_fb: b"A446",
        set_display_refresh_properties: b"A465",
        flush_supports_power: b"A468",
        abort_swaps: Some(b"A469"),
        set_power_state: b"A473",
        retained_dcp_power: b"A500",
        bics: None,
    };

    /// M5 / M5 Pro (macOS 27.3.0) wire method table.
    pub(crate) const V27_3M5: Self = Self {
        pad_byte: 0x00,
        compact_alloc_resp: true,
        late_init_signal: b"A000",
        setup_video_limits: b"A027",
        update_notify_clients: b"A033",
        set_create_dfb: b"A390",
        start_signal: b"A400",
        first_client_open: b"A451",
        swap_start: b"A456",
        swap_submit: b"A457",
        set_display_device: None,
        set_digital_out_mode: b"A463",
        set_matrix: b"A473",
        create_default_fb: b"A504",
        set_display_refresh_properties: b"A526",
        flush_supports_power: b"A529",
        abort_swaps: None,
        set_power_state: b"A535",
        retained_dcp_power: b"A550",
        bics: Some(BicsRpcTags {
            set_block: b"A491",
            get_block: b"A492",
            read_tbics: b"A494",
            start_dma_read: b"A495",
            poll_dma_read: b"A497",
            query_dma_size: b"A498",
            set_parameter: b"A500",
        }),
    };

    /// Encodes a 4-byte padded boolean argument using this ABI's padding byte.
    #[inline]
    pub(crate) const fn bool_arg(&self, val: bool) -> [u8; 4] {
        [
            if val { 1 } else { 0 },
            self.pad_byte,
            self.pad_byte,
            self.pad_byte,
        ]
    }

    /// Builds a `set_power_state` wire request using this ABI's padding byte.
    #[inline]
    pub(crate) const fn power_state_req(&self, state: u64) -> SetPowerStateReqV26 {
        SetPowerStateReqV26 {
            state: Le64::new(state),
            flags: [0; 4],
            result_is_null: 0,
            padding: [self.pad_byte; 3],
        }
    }
}

impl IomfbAbi {
    /// Returns the static wire ABI table for this firmware generation.
    #[inline]
    pub(crate) const fn table(self) -> &'static IomfbAbiTable {
        match self {
            Self::V26_6M4 => &IomfbAbiTable::V26_6M4,
            Self::V26_6T8140 => &IomfbAbiTable::V26_6T8140,
            Self::V27_3M5 => &IomfbAbiTable::V27_3M5,
        }
    }
}
