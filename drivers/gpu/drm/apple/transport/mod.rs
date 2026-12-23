// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Rust RTKit application-endpoint transports for Apple DCP.
//!
//! All firmware IPC (AFK/EPIC rings, DPTX, AV/EDID, and System/iBoot) lives
//! cleanly in Rust on top of `kernel::soc::apple::rtkit`.

pub(crate) mod afk;
pub(crate) mod av;
pub(crate) mod dptx;
pub(crate) mod system;

/// Standard DCP RTKit application endpoint numbers (M4 26.6+ & M5 27.3+).
pub(crate) mod endpoints {
    /// System / powerlog AFK endpoint.
    pub(crate) const SYSTEM: u8 = 0x20;
    /// Firmware test-service AFK endpoint (`test-service`).
    pub(crate) const TEST: u8 = 0x21;
    /// DCP expert / diagnostics AFK endpoint.
    pub(crate) const DCP_EXPERT: u8 = 0x22;
    /// Internal iBoot `disp0-service` AFK endpoint.
    pub(crate) const DISP0: u8 = 0x23;
    /// DP/HDMI AV link-controller endpoint (`dcpav-controller-epic`, `dcpdp-controller-epic`).
    pub(crate) const DPAVCTRL: u8 = 0x24;
    /// Auxiliary compact endpoint 0x25.
    pub(crate) const EPIC25: u8 = 0x25;
    /// DP SAC endpoint (`dcpav-sac-epic`).
    pub(crate) const DPSAC: u8 = 0x26;
    /// DP device endpoint (`dcpdp-device-epic`).
    pub(crate) const DPDEV: u8 = 0x27;
    /// DP/HDMI AV service (EDID) AFK endpoint (`dcpav-service-epic`).
    pub(crate) const DPAVSERV: u8 = 0x28;
    /// DP/HDMI audio & CEC AFK endpoint (`dcpav-audio-interface-epic` or `dcpav-device-epic`).
    pub(crate) const AV: u8 = 0x29;
    /// Auxiliary compact endpoint 0x2a (DPTX on `t8132`/`t6040`/`t8142`, `dcpav-service-epic` on internal panel).
    pub(crate) const EPIC2A: u8 = 0x2a;
    /// HDCP interface AFK endpoint (`dcpdptx-hdcp-interface`).
    pub(crate) const HDCP: u8 = 0x2b;
    /// Auxiliary compact endpoint 0x2c (or DPTX on `t6041`/`t6050` external engines).
    pub(crate) const EPIC2C: u8 = 0x2c;
    /// Remote allocator AFK endpoint.
    pub(crate) const REMOTE_ALLOC: u8 = 0x2d;
    /// Protected-host endpoint on the second-host mailbox (`t6050` internal panel engine).
    pub(crate) const PROTECTED_HOST: u8 = 0x30;
    /// Metadata / display manager AFK endpoint (`md-manager` on internal PROLED DCP).
    pub(crate) const MD_MANAGER: u8 = 0x31;
    /// IOMFB 6-context shared-memory RPC endpoint.
    pub(crate) const IOMFB: u8 = 0x37;
}
