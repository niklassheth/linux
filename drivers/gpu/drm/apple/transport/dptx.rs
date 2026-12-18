// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Rust `dcpdptx-port-epic` endpoint service (replaces `dptxep.c`).
//!
//! Decoupled from physical ports: every PHY callback (`get_max_link_rate`,
//! `get_max_lane_count`, `set_active_lane_count`, `set_link_rate`,
//! `get_supports_hpd`, `set_drive_settings`) is forwarded to whichever
//! [`DptxPhyOps`] port is currently attached by the [`DisplayFabric`]
//! coordinator.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use kernel::prelude::*;
use kernel::sync::{Arc, Mutex};

use crate::common::dptx::{parse_neo_drive_request, LinkRate, NeoDriveSettings};
use crate::transport::afk::{AfkEndpoint, AfkEndpointHandler, AnnouncedService, IncomingEpic};

/// Hardware PHY callbacks implemented by an attached physical [`OutputPort`].
pub trait DptxPhyOps: Send + Sync {
    /// Target ATC / DPTX PHY index reported to firmware `connect(core, atc, die)`.
    fn dptx_target(&self) -> (u8, u8);
    /// Maximum supported DP link rate (`LinkRate`).
    fn max_link_rate(&self) -> Result<LinkRate>;
    /// Maximum supported DP lane count (`1`, `2`, or `4`).
    fn max_lane_count(&self) -> Result<u32>;
    /// Configures active lane count (`0` to deactivate).
    fn set_active_lane_count(&self, lanes: u32) -> Result<()>;
    /// Configures link rate (`LinkRate`).
    fn set_link_rate(&self, rate: LinkRate) -> Result<()>;
    /// Returns whether the physical port supports hardware HPD.
    fn supports_hpd(&self) -> bool;
    /// Optional per-lane voltage swing / pre-emphasis programming.
    fn set_drive_settings(&self, settings: &NeoDriveSettings) -> Result<()> {
        let _ = settings;
        Ok(())
    }
}

/// Group-0 DPTX commands (Host <-> FW).
pub mod cmd {
    pub const GET_MAX_LINK_RATE: u32 = 3;
    pub const GET_MAX_LANE_COUNT: u32 = 4;
    pub const SET_ACTIVE_LANE_COUNT: u32 = 5;
    pub const GET_LINK_RATE: u32 = 6;
    pub const SET_LINK_RATE: u32 = 7;
    pub const GET_SUPPORTS_HPD: u32 = 10;
    pub const VALIDATE_CONNECTION: u32 = 15;
    pub const CONNECT: u32 = 16;
    pub const REQUEST_DISPLAY: u32 = 17;
    pub const RELEASE_DISPLAY: u32 = 18;
    pub const SET_HPD: u32 = 19;
    pub const HPD_IRQ: u32 = 20;
}

/// Rust DPTX service handler bound to a single `DcpEngine`.
#[pin_data]
pub struct DptxService {
    /// Whether `set_hpd` replies `1` regardless of state (T8132 quirk).
    hpd_reply_always_one: bool,
    /// Announced EPIC channel for port 0 (`0` if not yet announced).
    port0_channel: AtomicU32,
    /// Whether port 0 link configuration has completed.
    link_configured: AtomicBool,
    /// Active link rate cached for `GET_LINK_RATE`.
    active_link_rate: AtomicU32,
    /// Currently attached physical port PHY (swapped dynamically by coordinator).
    #[pin]
    attached_phy: Mutex<Option<Arc<dyn DptxPhyOps>>>,
}

impl DptxService {
    /// Creates a new DPTX service handler.
    pub fn new(hpd_reply_always_one: bool) -> Result<Arc<Self>> {
        Arc::pin_init(
            try_pin_init!(Self {
                hpd_reply_always_one,
                port0_channel: AtomicU32::new(0),
                link_configured: AtomicBool::new(false),
                active_link_rate: AtomicU32::new(LinkRate::Hbr3 as u32),
                attached_phy <- kernel::new_mutex!(None, "dcp_dptx_phy"),
            }),
            GFP_KERNEL,
        )
    }

    /// Binds a physical output port's PHY callbacks to this engine's DPTX service.
    pub fn attach_phy(&self, phy: Arc<dyn DptxPhyOps>) {
        *self.attached_phy.lock() = Some(phy);
    }

    /// Detaches any currently bound physical output port.
    pub fn detach_phy(&self) {
        self.link_configured.store(false, Ordering::Release);
        *self.attached_phy.lock() = None;
    }

    /// Returns whether `dcpdptx-port-epic` has been announced by firmware.
    #[inline]
    pub fn is_announced(&self) -> bool {
        self.port0_channel.load(Ordering::Acquire) != 0
    }

    /// Sends `VALIDATE_CONNECTION` -> `CONNECT` -> `REQUEST_DISPLAY` -> `SET_HPD(true)`.
    pub fn connect_port(&self, ep: &AfkEndpoint, core: u8, atc: u8, die: u8) -> Result<()> {
        let ch = self.port0_channel.load(Ordering::Acquire);
        if ch == 0 {
            return Err(ENODEV);
        }
        let mut target = [0u8; 16];
        target[0] = core;
        target[1] = atc;
        target[2] = die;

        ep.send_service_call(ch, 0, cmd::VALIDATE_CONNECTION, &target)?;
        ep.send_service_call(ch, 0, cmd::CONNECT, &target)?;
        ep.send_service_call(ch, 0, cmd::REQUEST_DISPLAY, &[])?;
        self.set_hpd(ep, true)
    }

    /// Releases display ownership and deasserts HPD on the DPTX port.
    pub fn disconnect_port(&self, ep: &AfkEndpoint) -> Result<()> {
        let ch = self.port0_channel.load(Ordering::Acquire);
        if ch == 0 {
            return Ok(());
        }
        let _ = self.set_hpd(ep, false);
        ep.send_service_call(ch, 0, cmd::RELEASE_DISPLAY, &[])?;
        self.link_configured.store(false, Ordering::Release);
        Ok(())
    }

    /// Updates HPD state on port 0.
    pub fn set_hpd(&self, ep: &AfkEndpoint, asserted: bool) -> Result<()> {
        let ch = self.port0_channel.load(Ordering::Acquire);
        if ch == 0 {
            return Err(ENODEV);
        }
        let payload = [u8::from(asserted), 0, 0, 0];
        ep.send_service_call(ch, 0, cmd::SET_HPD, &payload)?;
        let _ = self.hpd_reply_always_one;
        Ok(())
    }

    /// Signals a short HPD IRQ pulse to firmware.
    pub fn hpd_irq(&self, ep: &AfkEndpoint) -> Result<()> {
        let ch = self.port0_channel.load(Ordering::Acquire);
        if ch == 0 {
            return Err(ENODEV);
        }
        ep.send_service_call(ch, 0, cmd::HPD_IRQ, &[])?;
        Ok(())
    }
}

impl AfkEndpointHandler for DptxService {
    fn on_announce(&self, svc: &AnnouncedService) -> bool {
        if svc.name_str() == "dcpdptx-port-epic" && self.port0_channel.load(Ordering::Acquire) == 0
        {
            self.port0_channel.store(svc.channel, Ordering::Release);
        }
        true
    }

    fn on_teardown(&self, channel: u32) {
        let _ = self
            .port0_channel
            .compare_exchange(channel, 0, Ordering::AcqRel, Ordering::Acquire);
    }

    fn on_call(&self, msg: &IncomingEpic<'_>, reply_out: &mut [u8]) -> Result<usize> {
        let phy = self.attached_phy.lock().clone().ok_or(ENODEV)?;

        if msg.group == 1 && (msg.command == 3 || msg.command == 4) {
            let settings = parse_neo_drive_request(msg.command, msg.payload)?;
            if msg.command == 3 {
                phy.set_drive_settings(&settings)?;
            }
            return Ok(0);
        }

        if msg.group != 0 {
            return Err(EOPNOTSUPP);
        }

        match msg.command {
            cmd::GET_MAX_LINK_RATE => {
                let rate = phy.max_link_rate()? as u32;
                if reply_out.len() < 4 {
                    return Err(ENOSPC);
                }
                reply_out[..4].copy_from_slice(&rate.to_le_bytes());
                Ok(4)
            }
            cmd::GET_MAX_LANE_COUNT => {
                let lanes = phy.max_lane_count()?;
                if reply_out.len() < 4 {
                    return Err(ENOSPC);
                }
                reply_out[..4].copy_from_slice(&lanes.to_le_bytes());
                Ok(4)
            }
            cmd::SET_ACTIVE_LANE_COUNT => {
                if msg.payload.len() < 4 {
                    return Err(EINVAL);
                }
                let lanes = u32::from_le_bytes([
                    msg.payload[0],
                    msg.payload[1],
                    msg.payload[2],
                    msg.payload[3],
                ]);
                phy.set_active_lane_count(lanes)?;
                Ok(0)
            }
            cmd::GET_LINK_RATE => {
                let rate = self.active_link_rate.load(Ordering::Acquire);
                if reply_out.len() < 4 {
                    return Err(ENOSPC);
                }
                reply_out[..4].copy_from_slice(&rate.to_le_bytes());
                Ok(4)
            }
            cmd::SET_LINK_RATE => {
                if msg.payload.len() < 4 {
                    return Err(EINVAL);
                }
                let raw = u32::from_le_bytes([
                    msg.payload[0],
                    msg.payload[1],
                    msg.payload[2],
                    msg.payload[3],
                ]);
                let rate = LinkRate::from_raw(raw).ok_or(EINVAL)?;
                phy.set_link_rate(rate)?;
                self.active_link_rate.store(raw, Ordering::Release);
                self.link_configured.store(true, Ordering::Release);
                Ok(0)
            }
            cmd::GET_SUPPORTS_HPD => {
                if reply_out.len() < 4 {
                    return Err(ENOSPC);
                }
                let val = u32::from(phy.supports_hpd());
                reply_out[..4].copy_from_slice(&val.to_le_bytes());
                Ok(4)
            }
            _ => Ok(0),
        }
    }
}
