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

/// Handler for `DPAVSERV_ENDPOINT` (`0x28`): sink EDID retrieval.
pub(crate) struct DpavServHandler {
    /// Channel ID of active `dcpav-service-epic` instance (`0` if detached).
    pub(crate) channel: AtomicU32,
}

const EDID_LEADING_DATA_SIZE: usize = 8;
const EDID_BLOCK_SIZE: usize = 128;
const EDID_EXT_BLOCK_COUNT_OFFSET: usize = 0x7e;
const EDID_COMPACT_MAX_SIZE: usize = 2048;
const DPAVSERV_EDID_HDR_SIZE: usize = 48;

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

    /// Fetches the connected sink's raw EDID blob from firmware via
    /// `dcpav-service-epic` group 1 command 7 (`copy_edid`).
    pub(crate) fn copy_edid(&self, ep: &AfkEndpoint) -> Result<KVec<u8>> {
        let ch = self.channel.load(Ordering::Acquire);
        if ch == 0 {
            return Err(ENODEV);
        }

        // 2 KiB cap fits comfortably inside compact EPIC TX rings while
        // supporting up to 15 EDID extension blocks.
        let edid_buf_size = EDID_LEADING_DATA_SIZE + EDID_COMPACT_MAX_SIZE;
        let mut cmd = [0u8; DPAVSERV_EDID_HDR_SIZE];
        cmd[0..8].copy_from_slice(&(edid_buf_size as u64).to_le_bytes());

        let resp = ep.send_service_call_padded(
            ch,
            1,
            7,
            &cmd,
            edid_buf_size,
            DPAVSERV_EDID_HDR_SIZE + edid_buf_size,
            0,
        )?;
        if resp.len() < DPAVSERV_EDID_HDR_SIZE + EDID_LEADING_DATA_SIZE + EDID_BLOCK_SIZE {
            return Err(EIO);
        }

        let resp_max = u64::from_le_bytes([
            resp[0], resp[1], resp[2], resp[3], resp[4], resp[5], resp[6], resp[7],
        ]) as usize;
        if resp_max != edid_buf_size {
            return Err(EIO);
        }

        let used_size = u64::from_le_bytes([
            resp[32], resp[33], resp[34], resp[35], resp[36], resp[37], resp[38], resp[39],
        ]) as usize;
        if used_size > edid_buf_size
            || used_size < EDID_LEADING_DATA_SIZE + EDID_BLOCK_SIZE
            || DPAVSERV_EDID_HDR_SIZE + used_size > resp.len()
        {
            return Err(EIO);
        }

        let edid_slice =
            &resp[DPAVSERV_EDID_HDR_SIZE + EDID_LEADING_DATA_SIZE..DPAVSERV_EDID_HDR_SIZE + used_size];
        let num_ext = edid_slice[EDID_EXT_BLOCK_COUNT_OFFSET] as usize;
        if (1 + num_ext) * EDID_BLOCK_SIZE != edid_slice.len() {
            return Err(EIO);
        }

        let mut out = KVec::with_capacity(edid_slice.len(), GFP_KERNEL)?;
        out.extend_from_slice(edid_slice, GFP_KERNEL)?;
        Ok(out)
    }
}

impl AfkEndpointHandler for DpavServHandler {
    fn on_announce(&self, svc: &AnnouncedService) -> bool {
        if svc.unit == 0 && svc.name_str() == "dcpav-service-epic" {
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
