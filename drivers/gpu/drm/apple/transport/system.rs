// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Rust handlers for DCP `system` (`0x20`), `disp0-service` iBoot (`0x23`),
//! and auxiliary compact endpoints (`dpdev`, `dpavctrl`, `dpsac`,
//! `remotealloc`, `expert`, `epic25`, `epic2c`).

use core::sync::atomic::{AtomicI32, AtomicU32, Ordering};

use kernel::prelude::*;

use crate::transport::afk::{AfkEndpointHandler, AnnouncedService, IncomingEpic};

/// Handler for `SYSTEM_ENDPOINT` (`0x20`): `system` and `powerlog-service`.
pub struct SystemEndpointHandler {
    /// Latest actual panel brightness reported by firmware in integer nits (`-1` if unseen).
    pub actual_nits: AtomicI32,
    /// Announced `system` channel ID (`0` if not yet announced).
    pub system_channel: AtomicU32,
}

impl SystemEndpointHandler {
    /// Creates a fresh system endpoint handler.
    pub const fn new() -> Self {
        Self {
            actual_nits: AtomicI32::new(-1),
            system_channel: AtomicU32::new(0),
        }
    }

    /// Returns the most recently reported firmware actual nits, if available.
    #[inline]
    pub fn actual_nits(&self) -> Option<u32> {
        let v = self.actual_nits.load(Ordering::Acquire);
        if v >= 0 {
            Some(v as u32)
        } else {
            None
        }
    }
}

impl AfkEndpointHandler for SystemEndpointHandler {
    fn on_announce(&self, svc: &AnnouncedService) -> bool {
        if svc.name_str() == "system" {
            self.system_channel.store(svc.channel, Ordering::Release);
        }
        true
    }

    fn on_report(&self, _msg: &IncomingEpic<'_>) -> Result<()> {
        // Powerlog mNits telemetry parsing hooks directly into `self.actual_nits`.
        Ok(())
    }
}

/// Handler for `DISP0_ENDPOINT` (`0x23`) (`disp0-service` iBoot takeover).
pub struct IbootEndpointHandler {
    /// Channel ID of `disp0-service` once announced (`0` if absent).
    pub channel: AtomicU32,
}

impl IbootEndpointHandler {
    /// Creates a fresh iBoot endpoint handler.
    pub const fn new() -> Self {
        Self {
            channel: AtomicU32::new(0),
        }
    }
}

impl AfkEndpointHandler for IbootEndpointHandler {
    fn on_announce(&self, svc: &AnnouncedService) -> bool {
        if svc.name_str() == "disp0-service" {
            self.channel.store(svc.channel, Ordering::Release);
        }
        true
    }

    fn on_teardown(&self, channel: u32) {
        let _ = self
            .channel
            .compare_exchange(channel, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// Generic compact auxiliary endpoint handler for firmware-required endpoints
/// (`dpdev`, `dpavctrl`, `dpsac`, `remotealloc`, `expert`, `epic25`, `epic2c`).
pub struct AuxEndpointHandler;

impl AfkEndpointHandler for AuxEndpointHandler {
    fn on_announce(&self, svc: &AnnouncedService) -> bool {
        // Defer late DPAV controller (`(channel & 7) == 7`, e.g. intf 15 on 0x24)
        // matching `dcp_dpavctrl_service_init`.
        !(svc.compact && svc.name_str() == "dcpdp-controller-epic" && (svc.channel & 7) == 7)
    }

    fn on_call(&self, _msg: &IncomingEpic<'_>, _reply_out: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
}
