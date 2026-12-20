// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Rust `dcpav-audio-interface-epic` (`0x29`) and `dcpav-service-epic` (`0x24`)
//! handlers for DisplayPort / HDMI audio, EDID retrieval, and future CEC.

// Temporary until EDID and Audio commits wire up these handlers.
#![allow(dead_code)]

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use kernel::prelude::*;

use crate::common::av::AudioCmdTable;
use crate::transport::afk::{AfkEndpoint, AfkEndpointHandler, AnnouncedService};

/// Handler for `DPAVSERV_ENDPOINT` (`0x24`): sink EDID retrieval.
pub(crate) struct DpavServHandler {
    /// Channel ID of active `dcpav-service-epic` instance (`0` if detached).
    pub(crate) channel: AtomicU32,
}

impl DpavServHandler {
    /// Creates a new `dpavserv` handler.
    pub(crate) const fn new() -> Self {
        Self {
            channel: AtomicU32::new(0),
        }
    }

    /// Returns whether `dcpav-service-epic` is currently announced and ready.
    #[inline]
    pub(crate) fn is_ready(&self) -> bool {
        self.channel.load(Ordering::Acquire) != 0
    }
}

impl AfkEndpointHandler for DpavServHandler {
    fn on_announce(&self, svc: &AnnouncedService) -> bool {
        if svc.name_str() == "dcpav-service-epic" {
            self.channel.store(svc.channel, Ordering::Release);
            true
        } else {
            // Defer `dcpdp-service-epic` on compact endpoints just like native firmware.
            !svc.compact
        }
    }

    fn on_teardown(&self, channel: u32) {
        let _ = self
            .channel
            .compare_exchange(channel, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// Handler for `AV_ENDPOINT` (`0x29`): DisplayPort / HDMI audio + CEC hook.
pub(crate) struct AvServiceHandler {
    cmds: AudioCmdTable,
    audio_channel: AtomicU32,
    cec_channel: AtomicU32,
    opened: AtomicBool,
}

impl AvServiceHandler {
    /// Creates a new AV service handler using `cmds`.
    pub(crate) const fn new(cmds: AudioCmdTable) -> Self {
        Self {
            cmds,
            audio_channel: AtomicU32::new(0),
            cec_channel: AtomicU32::new(0),
            opened: AtomicBool::new(false),
        }
    }

    /// Opens the AV audio service after DPTX link connect.
    pub(crate) fn open(&self, ep: &AfkEndpoint) -> Result<()> {
        let ch = self.audio_channel.load(Ordering::Acquire);
        if ch == 0 {
            return Err(ENODEV);
        }
        ep.send_service_call(ch, 0, self.cmds.open, &[])?;
        self.opened.store(true, Ordering::Release);
        Ok(())
    }

    /// Closes the AV audio service before disconnect / power-down.
    pub(crate) fn close(&self, ep: &AfkEndpoint) -> Result<()> {
        let ch = self.audio_channel.load(Ordering::Acquire);
        if ch == 0 || !self.opened.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        ep.send_service_call(ch, 0, self.cmds.close, &[])?;
        Ok(())
    }

    /// Prepares audio stream with 24-byte sound cookie.
    pub(crate) fn prepare(&self, ep: &AfkEndpoint, cookie: &[u8; 24]) -> Result<()> {
        let ch = self.audio_channel.load(Ordering::Acquire);
        if ch == 0 {
            return Err(ENODEV);
        }
        ep.send_service_call(ch, 0, self.cmds.prepare, cookie)?;
        Ok(())
    }

    /// Starts the audio link.
    pub(crate) fn start_link(&self, ep: &AfkEndpoint, cookie: &[u8; 24]) -> Result<()> {
        let ch = self.audio_channel.load(Ordering::Acquire);
        if ch == 0 {
            return Err(ENODEV);
        }
        ep.send_service_call(ch, 0, self.cmds.start_link, cookie)?;
        Ok(())
    }

    /// Stops the audio link.
    pub(crate) fn stop_link(&self, ep: &AfkEndpoint) -> Result<()> {
        let ch = self.audio_channel.load(Ordering::Acquire);
        if ch == 0 {
            return Ok(());
        }
        ep.send_service_call(ch, 0, self.cmds.stop_link, &[])?;
        Ok(())
    }

    /// Unprepares the audio link.
    pub(crate) fn unprepare(&self, ep: &AfkEndpoint) -> Result<()> {
        let ch = self.audio_channel.load(Ordering::Acquire);
        if ch == 0 {
            return Ok(());
        }
        ep.send_service_call(ch, 0, self.cmds.unprepare, &[])?;
        Ok(())
    }
}

impl AfkEndpointHandler for AvServiceHandler {
    fn on_announce(&self, svc: &AnnouncedService) -> bool {
        match svc.name_str() {
            "dcpav-audio-interface-epic" => {
                self.audio_channel.store(svc.channel, Ordering::Release);
            }
            "dcpav-cec-interface-epic" => {
                self.cec_channel.store(svc.channel, Ordering::Release);
            }
            _ => {}
        }
        true
    }

    fn on_teardown(&self, channel: u32) {
        if self
            .audio_channel
            .compare_exchange(channel, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.opened.store(false, Ordering::Release);
        }
        let _ = self
            .cec_channel
            .compare_exchange(channel, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}
