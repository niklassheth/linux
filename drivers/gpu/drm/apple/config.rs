// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Data-driven per-SoC / per-engine hardware configuration tables.
//!
//! Shared driver paths MUST branch on explicit capability flags and enums in
//! [`ChipConfig`] rather than chip-identity conditionals.

use crate::common::av::{AudioCmdTable, AUDIO_CMDS_V13_5};
use crate::iomfb_rpc::RpcQuirks;

/// IOMFB firmware wire ABI generation.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum IomfbAbi {
    /// M4 / M4 Pro / M4 Max (macOS 26.6.2, `0x1bd8`-byte SwapSubmitReq).
    V26_6M4,
    /// M5 / M5 Pro (macOS 27.3.0, `0x1e80`-byte SwapSubmitReq, FirstClientOpen before start).
    V27_3M5,
}

/// How the host controls coprocessor power during cold-boot and retirement.
///
/// Individual PMGR domains (`"fe"`, `"cpu"`), PMP votes (`apple,pmp-report`),
/// and shared display PMGR (`apple,display-shared-pmgr`) are driven purely by
/// Device Tree presence rather than chip-identity conditionals.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum PowerModel {
    /// Standard EL1 host-managed coprocessor (`ASC_CPU_CONTROL` + DT-present
    /// `"fe"`/`"cpu"` PMGR domains, PMP report, and shared display PMGR).
    Standard,
    /// Secondary protected-host mailbox (Endpoint `0x30`) mediates power & DFB (`T8142`/`T6050` internal).
    ProtectedHostEp30,
}

/// Internal panel brightness and display-protection control model.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum BacklightModel {
    /// External display — no internal backlight.
    None,
    /// M4 IEEE-754 binary64 nits encoded in `SwapRecord::bl_nits`.
    Binary64Nits,
    /// M5 linear nits + limit/scale/inverse-scale; swaps must include active planes.
    LinearNitsWithPlanes,
    /// M5 Pro PROLED XDR OLED panel (`K114s`): linear nits + AOP `dcp-control`
    /// telemetry / compensation bridge (BICS/LLC/APT).
    OledPanel,
}

/// DisplayPort / HDMI audio ALSA link lifecycle policy.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum AudioLinkModel {
    /// Audio not supported on this engine.
    None,
    /// Prepare before trigger, start at trigger, unprepare on `hw_free`.
    Stateless,
    /// Start SIO DMA before `prepare()` + `start_link()`, retain link across `hw_free`.
    RetainedPreDma,
}

/// Hardware plane & scanout capabilities exposed by the display pipe.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct PlaneCaps {
    /// Maximum active hardware surfaces (`1..=4`).
    pub max_planes: u8,
    /// Supports Apple Interchange tiled + compressed modifier.
    pub supports_interchange: bool,
    /// Maximum simultaneous compressed/interchange surfaces.
    pub max_interchange_planes: u8,
    /// Supports AGX GPU-twiddled (+ compressed) scanout.
    pub supports_agx_twiddled: bool,
    /// Supports 10-bit `L10R` (`XRGB2101010`/`ARGB2101010`).
    pub supports_10bit: bool,
    /// Supports 16-bit half-float (`ABGR16161616F`).
    pub supports_fp16: bool,
    /// Supports multi-planar YUV (`NV12`, `P010`, `P030`).
    pub supports_yuv: bool,
    /// Minimum clipped destination width/height in pixels (hardware crash guard).
    pub min_plane_dim: u32,
}

impl PlaneCaps {
    /// Standard M4+ full capability set.
    pub const M4_FULL: Self = Self {
        max_planes: 4,
        supports_interchange: true,
        max_interchange_planes: 2,
        supports_agx_twiddled: false,
        supports_10bit: true,
        supports_fp16: true,
        supports_yuv: true,
        min_plane_dim: 32,
    };

    /// Standard M5+ full capability set.
    pub const M5_FULL: Self = Self {
        max_planes: 4,
        supports_interchange: true,
        max_interchange_planes: 4,
        supports_agx_twiddled: false,
        supports_10bit: true,
        supports_fp16: true,
        supports_yuv: true,
        min_plane_dim: 32,
    };
}

/// Hardware color pipeline & HDR/EDR capabilities.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct HdrCaps {
    /// Supports 3x3 CTM (`set_matrix`).
    pub supports_ctm: bool,
    /// Supports PQ (ST 2084) / HDR10 signaling & transfer function.
    pub supports_hdr10: bool,
    /// Supports EDR headroom scaling (internal XDR / OLED panels).
    pub supports_edr: bool,
}

impl HdrCaps {
    /// Standard external / SDR+HDR10 display pipe.
    pub const STANDARD: Self = Self {
        supports_ctm: true,
        supports_hdr10: true,
        supports_edr: false,
    };

    /// Internal XDR / PROLED OLED panel pipe.
    pub const XDR_PANEL: Self = Self {
        supports_ctm: true,
        supports_hdr10: true,
        supports_edr: true,
    };
}

/// Complete declarative hardware configuration for one DCP engine compatible.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct ChipConfig {
    /// Short human-readable label for logs.
    pub name: &'static str,
    /// IOMFB wire ABI generation.
    pub iomfb_abi: IomfbAbi,
    /// Coprocessor power / cold-boot model.
    pub power_model: PowerModel,
    /// RTKit application endpoint carrying `dcpdptx-port-epic` (`0x2a` or `0x2c`).
    pub dptx_endpoint: u8,
    /// Number of DPTX logical ports exposed by this engine (`0` for internal panel, `2` for external).
    pub num_dptx_ports: u8,
    /// Firmware replies `1` for both HPD states on `set_hpd`.
    pub hpd_reply_always_one: bool,
    /// Compact AFK TX ring must drain between multi-fragment packets.
    pub drain_compact_fragments: bool,
    /// Engine supports unused-engine retirement (power-gating while idle).
    pub supports_retirement: bool,
    /// IOMFB RPC framing quirks.
    pub rpc_quirks: RpcQuirks,
    /// Internal panel backlight / OLED control model.
    pub backlight_model: BacklightModel,
    /// DisplayPort / HDMI audio link model.
    pub audio_link_model: AudioLinkModel,
    /// AV audio command indices if supported.
    pub audio_cmds: Option<AudioCmdTable>,
    /// Plane & scanout capabilities.
    pub plane_caps: PlaneCaps,
    /// Color / HDR capabilities.
    pub hdr_caps: HdrCaps,
    /// Engine coordinates with AOP `"dcp-control"` service (M5 Pro PROLED OLED).
    pub has_aop_dcp_control: bool,
    /// Engine uses secondary protected-host mailbox (EP `0x30`).
    pub has_second_host: bool,
    /// Startup opens `FirstClientOpen` before `StartSignal` (M5 27.3.0).
    pub first_client_before_start: bool,
    /// `D411` `map_reg` returns register-window physical addresses directly (DART-bypass stream).
    pub map_reg_direct_pa: bool,
}

impl ChipConfig {
    /// M4 (`t8132`) display engine (`dcp`, `dcpext0..1`).
    pub const T8132_EXT: Self = Self {
        name: "t8132",
        iomfb_abi: IomfbAbi::V26_6M4,
        power_model: PowerModel::Standard,
        dptx_endpoint: 0x2a,
        num_dptx_ports: 2,
        hpd_reply_always_one: true,
        drain_compact_fragments: true,
        supports_retirement: true,
        rpc_quirks: RpcQuirks::STANDARD,
        backlight_model: BacklightModel::Binary64Nits,
        audio_link_model: AudioLinkModel::RetainedPreDma,
        audio_cmds: Some(AUDIO_CMDS_V13_5),
        plane_caps: PlaneCaps::M4_FULL,
        hdr_caps: HdrCaps::STANDARD,
        has_aop_dcp_control: false,
        has_second_host: false,
        first_client_before_start: false,
        map_reg_direct_pa: true,
    };

    /// M4 (`t8132`) dedicated internal-only panel engine compatible.
    pub const T8132_PANEL: Self = Self {
        name: "t8132-panel",
        num_dptx_ports: 0,
        backlight_model: BacklightModel::Binary64Nits,
        audio_link_model: AudioLinkModel::None,
        audio_cmds: None,
        hdr_caps: HdrCaps::XDR_PANEL,
        ..Self::T8132_EXT
    };

    /// M4 Pro (`t6040`) external display engine (`cpu` domain omitted in DT).
    pub const T6040_EXT: Self = Self {
        name: "t6040-ext",
        iomfb_abi: IomfbAbi::V26_6M4,
        power_model: PowerModel::Standard,
        dptx_endpoint: 0x2a,
        num_dptx_ports: 2,
        hpd_reply_always_one: false,
        drain_compact_fragments: false,
        supports_retirement: true,
        rpc_quirks: RpcQuirks::STANDARD,
        backlight_model: BacklightModel::Binary64Nits,
        audio_link_model: AudioLinkModel::Stateless,
        audio_cmds: Some(AUDIO_CMDS_V13_5),
        plane_caps: PlaneCaps::M4_FULL,
        hdr_caps: HdrCaps::STANDARD,
        has_aop_dcp_control: false,
        has_second_host: false,
        first_client_before_start: false,
        map_reg_direct_pa: true,
    };

    /// M4 Pro (`t6040`) internal panel display engine.
    pub const T6040_PANEL: Self = Self {
        name: "t6040-panel",
        num_dptx_ports: 0,
        backlight_model: BacklightModel::Binary64Nits,
        audio_link_model: AudioLinkModel::None,
        audio_cmds: None,
        hdr_caps: HdrCaps::XDR_PANEL,
        ..Self::T6040_EXT
    };

    /// M4 Max (`t6041`) external display engine (`dcpdptx-port-epic` on `0x2c`).
    pub const T6041_EXT: Self = Self {
        name: "t6041-ext",
        dptx_endpoint: 0x2c,
        ..Self::T6040_EXT
    };

    /// M4 Max (`t6041`) internal panel display engine.
    pub const T6041_PANEL: Self = Self {
        name: "t6041-panel",
        dptx_endpoint: 0x2a,
        ..Self::T6040_PANEL
    };

    /// M5 (`t8142`) external display engine (27.3.0 ABI).
    pub const T8142_EXT: Self = Self {
        name: "t8142-ext",
        iomfb_abi: IomfbAbi::V27_3M5,
        power_model: PowerModel::Standard,
        dptx_endpoint: 0x2a,
        num_dptx_ports: 2,
        hpd_reply_always_one: false,
        drain_compact_fragments: false,
        supports_retirement: true,
        rpc_quirks: RpcQuirks::STANDARD,
        backlight_model: BacklightModel::LinearNitsWithPlanes,
        audio_link_model: AudioLinkModel::Stateless,
        audio_cmds: Some(AUDIO_CMDS_V13_5),
        plane_caps: PlaneCaps::M5_FULL,
        hdr_caps: HdrCaps::STANDARD,
        has_aop_dcp_control: false,
        has_second_host: false,
        first_client_before_start: true,
        map_reg_direct_pa: true,
    };

    /// M5 (`t8142`) internal LCD panel display engine.
    pub const T8142_PANEL: Self = Self {
        name: "t8142-panel",
        num_dptx_ports: 0,
        backlight_model: BacklightModel::LinearNitsWithPlanes,
        audio_link_model: AudioLinkModel::None,
        audio_cmds: None,
        hdr_caps: HdrCaps::XDR_PANEL,
        ..Self::T8142_EXT
    };

    /// M5 Pro (`t6050`) external display engine (`dcpext0..3`).
    pub const T6050_EXT: Self = Self {
        name: "t6050-ext",
        ..Self::T8142_EXT
    };

    /// M5 Pro (`t6050` / `K114s`) internal PROLED XDR OLED panel engine.
    pub const T6050_OLED: Self = Self {
        name: "t6050-oled",
        power_model: PowerModel::ProtectedHostEp30,
        num_dptx_ports: 0,
        backlight_model: BacklightModel::OledPanel,
        audio_link_model: AudioLinkModel::None,
        audio_cmds: None,
        hdr_caps: HdrCaps::XDR_PANEL,
        has_aop_dcp_control: true,
        has_second_host: true,
        ..Self::T8142_EXT
    };
}
