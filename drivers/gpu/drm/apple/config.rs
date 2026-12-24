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
pub(crate) enum IomfbAbi {
    /// M4 / M4 Pro / M4 Max (macOS 26.6.2, `0x1bd8`-byte SwapSubmitReq).
    V26_6M4,
    /// A18 Pro / MacBook Neo (`t8140`, macOS 26.6.2, `0xe9c`-byte SwapSubmitReq).
    V26_6T8140,
    /// M5 / M5 Pro (macOS 27.3.0, `0x1e80`-byte SwapSubmitReq, FirstClientOpen before start).
    V27_3M5,
}

/// Internal panel brightness and display-protection control model.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum BacklightModel {
    /// M4 IEEE-754 binary64 nits encoded in `SwapRecord::bl_nits`.
    Binary64Nits,
    /// M5 / OLED / A18 Pro linear nits + limit/scale/inverse-scale; swaps must include active planes.
    LinearNitsWithPlanes,
}

/// Policy applied when a CRTC blanks (DPMS off / disable).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum BlankPolicy {
    /// Clear surfaces, power down the display pipe via `SetPowerState(0)`,
    /// and (for fixed-sink panels) park the coprocessor and drop its PHY.
    PowerOffAndPark,
    /// Clear surfaces and power down the display link via `SetPowerState(0)`,
    /// keeping the coprocessor and PHY online for fast `SetPowerState(1)` wake.
    PowerOffLink,
}

/// Display power-on RPC behavior.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct PowerOnPolicy {
    /// Send `SetPowerState(1)` on the OOBCMD channel (`ctx=6`).
    pub(crate) use_oob_channel: bool,
    /// Firmware restores the active mode internally on `SetPowerState(1)`, so
    /// skip redundant `SetDigitalOutMode` when the requested mode is unchanged.
    pub(crate) firmware_restores_mode: bool,
}

impl PowerOnPolicy {
    /// Standard in-band `SetPowerState(1)` followed by explicit `SetDigitalOutMode`.
    pub(crate) const STANDARD: Self = Self {
        use_oob_channel: false,
        firmware_restores_mode: false,
    };

    /// Out-of-band `SetPowerState(1)` where firmware restores the active mode.
    pub(crate) const OOB_RESTORE_MODE: Self = Self {
        use_oob_channel: true,
        firmware_restores_mode: true,
    };
}

/// Hardware plane & scanout capabilities exposed by the display pipe.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct PlaneCaps {
    /// Maximum active hardware surfaces (`1..=4`).
    pub(crate) max_planes: u8,
    /// Supports Apple Interchange tiled + compressed modifier.
    pub(crate) supports_interchange: bool,
    /// Maximum simultaneous compressed/interchange surfaces.
    pub(crate) max_interchange_planes: u8,
    /// Supports AGX GPU-twiddled (+ compressed) scanout.
    pub(crate) supports_agx_twiddled: bool,
    /// Supports 10-bit `L10R` (`XRGB2101010`/`ARGB2101010`).
    pub(crate) supports_10bit: bool,
    /// Supports 16-bit half-float (`ABGR16161616F`).
    pub(crate) supports_fp16: bool,
    /// Supports multi-planar YUV (`NV12`, `P010`, `P030`).
    pub(crate) supports_yuv: bool,
    /// Minimum clipped destination width/height in pixels (hardware crash guard).
    pub(crate) min_plane_dim: u32,
}

impl PlaneCaps {
    /// Standard M4+ full capability set.
    pub(crate) const M4_FULL: Self = Self {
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
    pub(crate) const M5_FULL: Self = Self {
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

/// Complete declarative hardware configuration for one DCP engine compatible.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct ChipConfig {
    /// Short human-readable label for logs.
    pub(crate) name: &'static str,
    /// IOMFB wire ABI generation.
    pub(crate) iomfb_abi: IomfbAbi,
    /// RTKit application endpoint carrying `dcpdptx-port-epic` (`0x2a` or `0x2c`).
    pub(crate) dptx_endpoint: u8,
    /// Number of DPTX logical ports exposed by this engine (`0` for internal panel, `1` or `2` for external).
    pub(crate) num_dptx_ports: u8,
    /// EPIC service group used for `RELEASE_DISPLAY` (`0` on M4/M5, `8` on T8140).
    pub(crate) dptx_release_group: u16,
    /// Engine requires the retained CPU-domain sideband power sequencer (`apple,t8140-dcp-power-sequencer`).
    pub(crate) has_retained_power_sequencer: bool,
    /// Engine requires the protected second-host display transport (`apple,t8140-dcp-protected-host`).
    pub(crate) has_protected_host: bool,
    /// Firmware replies `1` for both HPD states on `set_hpd`.
    pub(crate) hpd_reply_always_one: bool,
    /// Compact AFK TX ring must drain between multi-fragment packets.
    pub(crate) drain_compact_fragments: bool,
    /// IOMFB RPC framing quirks.
    pub(crate) rpc_quirks: RpcQuirks,
    /// Internal panel backlight / OLED control model.
    pub(crate) backlight_model: BacklightModel,
    /// AV audio command indices if supported.
    pub(crate) audio_cmds: Option<AudioCmdTable>,
    /// Plane & scanout capabilities.
    pub(crate) plane_caps: PlaneCaps,
    /// Supports 3x3 CTM (`set_matrix`).
    pub(crate) supports_ctm: bool,
    /// Startup opens `FirstClientOpen` before `StartSignal` (M5 27.3.0).
    pub(crate) first_client_before_start: bool,
    /// Quiesce the display device (`SetDisplayDevice(1)`) before retained sleep.
    pub(crate) quiesce_device_before_retained_sleep: bool,
    /// Issue `AbortSwaps` before `SetPowerState(0)` on CRTC blanking.
    pub(crate) abort_swaps_on_blank: bool,
    /// Policy applied when a CRTC blanks (DPMS off / disable).
    pub(crate) blank_policy: BlankPolicy,
    /// Display power-on RPC behavior.
    pub(crate) power_on_policy: PowerOnPolicy,
    /// Omit duplicate fractional refresh-rate timing modes (e.g. 59.94 / 47.95 Hz
    /// alongside 60 / 48 Hz) whose fractional `precise_sync_rate` is unsupported
    /// by the panel's APT/PTUC mode table.
    pub(crate) skip_fractional_refresh_modes: bool,
    /// Order in which unrouted engines are retired after boot: lower ranks
    /// first, engine index within a rank. The primary engine goes last.
    pub(crate) boot_retire_rank: u8,
    /// Configuration to use instead when the engine drives an OLED panel
    /// (`apple,oled-panel` on the linked `panel` node). `None` if unsupported.
    pub(crate) oled_variant: Option<&'static ChipConfig>,
}

impl ChipConfig {
    /// M4 (`t8132`) external display engine (`dcpext0..1`).
    pub(crate) const T8132_EXT: Self = Self {
        name: "t8132-ext",
        iomfb_abi: IomfbAbi::V26_6M4,
        dptx_endpoint: 0x2a,
        num_dptx_ports: 2,
        dptx_release_group: 0,
        has_retained_power_sequencer: false,
        has_protected_host: false,
        hpd_reply_always_one: true,
        drain_compact_fragments: true,
        rpc_quirks: RpcQuirks::STANDARD,
        backlight_model: BacklightModel::Binary64Nits,
        audio_cmds: Some(AUDIO_CMDS_V13_5),
        plane_caps: PlaneCaps::M4_FULL,
        supports_ctm: true,
        first_client_before_start: false,
        quiesce_device_before_retained_sleep: true,
        abort_swaps_on_blank: true,
        blank_policy: BlankPolicy::PowerOffAndPark,
        power_on_policy: PowerOnPolicy::STANDARD,
        skip_fractional_refresh_modes: false,
        boot_retire_rank: 0,
        oled_variant: None,
    };

    /// M4 (`t8132`) primary display engine (`dcp`).
    pub(crate) const T8132_DCP: Self = Self {
        name: "t8132-dcp",
        boot_retire_rank: 1,
        ..Self::T8132_EXT
    };

    /// M4 Pro (`t6040`) external display engine (`cpu` domain omitted in DT).
    pub(crate) const T6040_EXT: Self = Self {
        name: "t6040-ext",
        iomfb_abi: IomfbAbi::V26_6M4,
        dptx_endpoint: 0x2a,
        num_dptx_ports: 2,
        dptx_release_group: 0,
        has_retained_power_sequencer: false,
        has_protected_host: false,
        hpd_reply_always_one: false,
        drain_compact_fragments: false,
        rpc_quirks: RpcQuirks::STANDARD,
        backlight_model: BacklightModel::Binary64Nits,
        audio_cmds: Some(AUDIO_CMDS_V13_5),
        plane_caps: PlaneCaps::M4_FULL,
        supports_ctm: true,
        first_client_before_start: false,
        quiesce_device_before_retained_sleep: true,
        abort_swaps_on_blank: true,
        blank_policy: BlankPolicy::PowerOffAndPark,
        power_on_policy: PowerOnPolicy::STANDARD,
        skip_fractional_refresh_modes: false,
        boot_retire_rank: 0,
        oled_variant: None,
    };

    /// M4 Pro (`t6040`) internal panel display engine.
    pub(crate) const T6040_PANEL: Self = Self {
        boot_retire_rank: 1,
        name: "t6040-panel",
        num_dptx_ports: 0,
        backlight_model: BacklightModel::Binary64Nits,
        audio_cmds: None,
        ..Self::T6040_EXT
    };

    /// M4 Max (`t6041`) external display engine (`dcpdptx-port-epic` on `0x2c`).
    pub(crate) const T6041_EXT: Self = Self {
        name: "t6041-ext",
        dptx_endpoint: 0x2c,
        ..Self::T6040_EXT
    };

    /// M4 Max (`t6041`) internal panel display engine.
    pub(crate) const T6041_PANEL: Self = Self {
        boot_retire_rank: 1,
        name: "t6041-panel",
        dptx_endpoint: 0x2a,
        ..Self::T6040_PANEL
    };

    /// A18 Pro / MacBook Neo (`t8140`) external display engine (`dcpext0`, 1 DPTX port on `0x2c`).
    pub(crate) const T8140_EXT: Self = Self {
        name: "t8140-ext",
        iomfb_abi: IomfbAbi::V26_6T8140,
        dptx_endpoint: 0x2c,
        num_dptx_ports: 1,
        dptx_release_group: 8,
        has_retained_power_sequencer: false,
        has_protected_host: false,
        hpd_reply_always_one: false,
        drain_compact_fragments: false,
        rpc_quirks: RpcQuirks::T8140,
        backlight_model: BacklightModel::LinearNitsWithPlanes,
        audio_cmds: Some(AUDIO_CMDS_V13_5),
        plane_caps: PlaneCaps::M4_FULL,
        supports_ctm: true,
        first_client_before_start: false,
        quiesce_device_before_retained_sleep: true,
        abort_swaps_on_blank: true,
        blank_policy: BlankPolicy::PowerOffAndPark,
        power_on_policy: PowerOnPolicy::STANDARD,
        skip_fractional_refresh_modes: false,
        boot_retire_rank: 0,
        oled_variant: None,
    };

    /// A18 Pro / MacBook Neo (`t8140`) internal panel display engine.
    pub(crate) const T8140_PANEL: Self = Self {
        boot_retire_rank: 1,
        name: "t8140-panel",
        num_dptx_ports: 0,
        dptx_release_group: 0,
        has_retained_power_sequencer: true,
        has_protected_host: true,
        audio_cmds: None,
        ..Self::T8140_EXT
    };

    /// M5 (`t8142`) external display engine (27.3.0 ABI).
    pub(crate) const T8142_EXT: Self = Self {
        name: "t8142-ext",
        iomfb_abi: IomfbAbi::V27_3M5,
        dptx_endpoint: 0x2a,
        num_dptx_ports: 2,
        dptx_release_group: 0,
        has_retained_power_sequencer: false,
        has_protected_host: false,
        hpd_reply_always_one: false,
        drain_compact_fragments: false,
        rpc_quirks: RpcQuirks::STANDARD,
        backlight_model: BacklightModel::LinearNitsWithPlanes,
        audio_cmds: Some(AUDIO_CMDS_V13_5),
        plane_caps: PlaneCaps::M5_FULL,
        supports_ctm: true,
        first_client_before_start: true,
        quiesce_device_before_retained_sleep: false,
        abort_swaps_on_blank: false,
        blank_policy: BlankPolicy::PowerOffAndPark,
        power_on_policy: PowerOnPolicy::STANDARD,
        skip_fractional_refresh_modes: false,
        boot_retire_rank: 0,
        oled_variant: None,
    };

    /// M5 (`t8142`) internal LCD panel display engine.
    pub(crate) const T8142_PANEL: Self = Self {
        boot_retire_rank: 1,
        name: "t8142-panel",
        num_dptx_ports: 0,
        backlight_model: BacklightModel::LinearNitsWithPlanes,
        audio_cmds: None,
        ..Self::T8142_EXT
    };

    /// M5 Pro (`t6050`) external display engine (`dcpext0..3`, `dcpdptx-port-epic` on `0x2c`).
    pub(crate) const T6050_EXT: Self = Self {
        name: "t6050-ext",
        dptx_endpoint: 0x2c,
        ..Self::T8142_EXT
    };

    /// M5 Pro (`t6050`) internal panel display engine. Only the OLED variant
    /// is tested; the panel handling here is that of the `t8142` LCD.
    pub(crate) const T6050_PANEL: Self = Self {
        name: "t6050-panel",
        oled_variant: Some(&Self::T6050_OLED),
        ..Self::T8142_PANEL
    };

    /// M5 Pro (`t6050`) internal panel engine driving a PROLED XDR OLED panel (`K114s`).
    pub(crate) const T6050_OLED: Self = Self {
        name: "t6050-oled",
        backlight_model: BacklightModel::LinearNitsWithPlanes,
        blank_policy: BlankPolicy::PowerOffLink,
        power_on_policy: PowerOnPolicy::OOB_RESTORE_MODE,
        skip_fractional_refresh_modes: true,
        ..Self::T8142_PANEL
    };
}
