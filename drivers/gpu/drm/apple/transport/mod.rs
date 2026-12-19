// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Rust RTKit application-endpoint transports for Apple DCP.
//!
//! All firmware IPC (AFK/EPIC rings, DPTX, AV/EDID, System/iBoot, and
//! protected-host Endpoint 0x30) lives cleanly in Rust on top of
//! `kernel::soc::apple::{rtkit, afk, second_host}`.

pub mod afk;
pub mod av;
pub mod dptx;
pub mod system;

/// Standard DCP RTKit application endpoint numbers (M4 26.6+ & M5 27.3+).
pub mod endpoints {
    /// System / powerlog AFK endpoint.
    pub const SYSTEM: u8 = 0x20;
    /// DCP expert / diagnostics AFK endpoint.
    pub const DCP_EXPERT: u8 = 0x22;
    /// Internal iBoot `disp0-service` AFK endpoint.
    pub const DISP0: u8 = 0x23;
    /// DP/HDMI AV link-controller endpoint (`dcpav-controller-epic`, `dcpdp-controller-epic`).
    pub const DPAVCTRL: u8 = 0x24;
    /// Auxiliary compact endpoint 0x25.
    pub const EPIC25: u8 = 0x25;
    /// DP SAC endpoint (`dcpav-sac-epic`).
    pub const DPSAC: u8 = 0x26;
    /// DP device endpoint (`dcpdp-device-epic`).
    pub const DPDEV: u8 = 0x27;
    /// DP/HDMI AV service (EDID) AFK endpoint (`dcpav-service-epic`).
    pub const DPAVSERV: u8 = 0x28;
    /// DP/HDMI audio & CEC AFK endpoint (`dcpav-audio-interface-epic`).
    pub const AV: u8 = 0x29;
    /// Default M4/M5 DPTX port endpoint (`0x2c` on M4 Max `t6041-dcpext`).
    pub const DPTX_DEFAULT: u8 = 0x2a;
    /// HDCP interface AFK endpoint (`dcpdptx-hdcp-interface`).
    pub const HDCP: u8 = 0x2b;
    /// Auxiliary compact endpoint 0x2c (or DPTX on `t6041-dcpext`).
    pub const EPIC2C: u8 = 0x2c;
    /// Remote allocator AFK endpoint.
    pub const REMOTE_ALLOC: u8 = 0x2d;
    /// Protected-host secondary queue endpoint (M5/exclave).
    pub const PROTECTED_HOST: u8 = 0x30;
    /// IOMFB 6-context shared-memory RPC endpoint.
    pub const IOMFB: u8 = 0x37;
}
