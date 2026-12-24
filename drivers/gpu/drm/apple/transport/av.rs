// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Rust `dcpav-audio-interface-epic` (`0x29`) and `dcpav-service-epic` (`0x24`)
//! handlers for DisplayPort / HDMI audio, EDID retrieval, and future CEC.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use kernel::prelude::*;

use crate::common::av::AudioCmdTable;
use crate::coordinator;
use crate::transport::afk::{AfkEndpoint, AfkEndpointHandler, AnnouncedService, IncomingEpic};
use crate::xbar::EngineId;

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
    engine_id: EngineId,
    cmds: AudioCmdTable,
    audio_channel: AtomicU32,
    cec_channel: AtomicU32,
    opened: AtomicBool,
}

const AV_OSOBJECT_HDR_SIZE: usize = 48;

impl AvServiceHandler {
    /// Creates a new AV service handler for `engine_id` using `cmds`.
    pub(crate) const fn new(engine_id: EngineId, cmds: AudioCmdTable) -> Self {
        Self {
            engine_id,
            cmds,
            audio_channel: AtomicU32::new(0),
            cec_channel: AtomicU32::new(0),
            opened: AtomicBool::new(false),
        }
    }

    /// Opens the AV audio service after DPTX link connect or DPA power-up.
    pub(crate) fn open(&self, ep: &AfkEndpoint) -> Result<()> {
        let ch = self.audio_channel.load(Ordering::Acquire);
        if ch == 0 {
            return Err(ENODEV);
        }
        if self.opened.load(Ordering::Acquire) {
            return Ok(());
        }
        ep.send_service_call_padded(ch, 0, self.cmds.open, &[], 32, 0, 32)?;
        self.opened.store(true, Ordering::Release);
        Ok(())
    }

    /// Closes the AV audio service before DPA power transition or disconnect.
    pub(crate) fn close(&self, ep: &AfkEndpoint) -> Result<()> {
        let ch = self.audio_channel.load(Ordering::Acquire);
        if ch == 0 || !self.opened.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        ep.send_service_call_padded(ch, 0, self.cmds.close, &[], 16, 0, 16)?;
        Ok(())
    }

    /// Closes any open AV audio session and detaches the channel before DPTX
    /// link teardown so firmware does not wait 10 s for `DCPDPDevice` close.
    pub(crate) fn close_and_detach(&self, ep: &AfkEndpoint) -> Result<()> {
        let ch = self.audio_channel.swap(0, Ordering::AcqRel);
        let was_open = self.opened.swap(false, Ordering::AcqRel);
        if ch != 0 {
            coordinator::notify_engine_audio_plug(self.engine_id, false);
        }
        if ch == 0 || !was_open {
            return Ok(());
        }
        ep.send_service_call_padded(ch, 0, self.cmds.close, &[], 16, 0, 16)?;
        Ok(())
    }

    /// Prepares audio stream with 24-byte sound cookie.
    pub(crate) fn prepare(&self, ep: &AfkEndpoint, cookie: &[u8; 24]) -> Result<()> {
        let ch = self.audio_channel.load(Ordering::Acquire);
        if ch == 0 {
            return Err(ENODEV);
        }
        ep.send_service_call_padded(ch, 0, self.cmds.prepare, cookie, 64 - cookie.len(), 0, 64)?;
        Ok(())
    }

    /// Starts the audio link.
    pub(crate) fn start_link(&self, ep: &AfkEndpoint, cookie: &[u8; 24]) -> Result<()> {
        let ch = self.audio_channel.load(Ordering::Acquire);
        if ch == 0 {
            return Err(ENODEV);
        }
        ep.send_service_call_padded(
            ch,
            0,
            self.cmds.start_link,
            cookie,
            64 - cookie.len(),
            0,
            64,
        )?;
        Ok(())
    }

    /// Stops the audio link.
    pub(crate) fn stop_link(&self, ep: &AfkEndpoint) -> Result<()> {
        let ch = self.audio_channel.load(Ordering::Acquire);
        if ch == 0 {
            return Ok(());
        }
        ep.send_service_call_padded(ch, 0, self.cmds.stop_link, &[], 64, 0, 64)?;
        Ok(())
    }

    /// Unprepares the audio link.
    pub(crate) fn unprepare(&self, ep: &AfkEndpoint) -> Result<()> {
        let ch = self.audio_channel.load(Ordering::Acquire);
        if ch == 0 {
            return Ok(());
        }
        ep.send_service_call_padded(ch, 0, self.cmds.unprepare, &[], 64, 0, 64)?;
        Ok(())
    }

    fn osobject_call(&self, ep: &AfkEndpoint, cmd: u32, max_size: usize) -> Result<KVec<u8>> {
        let ch = self.audio_channel.load(Ordering::Acquire);
        if ch == 0 {
            return Err(ENODEV);
        }
        let mut hdr = [0u8; AV_OSOBJECT_HDR_SIZE];
        hdr[0..8].copy_from_slice(&(max_size as u64).to_le_bytes());

        let resp = ep.send_service_call_padded(
            ch,
            1,
            cmd,
            &hdr,
            max_size,
            AV_OSOBJECT_HDR_SIZE + max_size,
            0,
        )?;
        if resp.len() < AV_OSOBJECT_HDR_SIZE + 4 {
            return Err(EMSGSIZE);
        }
        let used = u64::from_le_bytes([
            resp[32], resp[33], resp[34], resp[35], resp[36], resp[37], resp[38], resp[39],
        ]) as usize;
        if used < 4 || used > max_size || AV_OSOBJECT_HDR_SIZE + used > resp.len() {
            return Err(EMSGSIZE);
        }
        let mut out = KVec::with_capacity(used, GFP_KERNEL)?;
        out.extend_from_slice(&resp[AV_OSOBJECT_HDR_SIZE..AV_OSOBJECT_HDR_SIZE + used], GFP_KERNEL)?;
        Ok(out)
    }

    /// Fetches the serialized `0xd3` audio elements (SADs / formats / cookies).
    pub(crate) fn get_elements(&self, ep: &AfkEndpoint, max_size: usize) -> Result<KVec<u8>> {
        self.osobject_call(ep, self.cmds.get_elements, max_size)
    }

    /// Fetches the serialized `0xd3` audio product attributes.
    pub(crate) fn get_product_attrs(&self, ep: &AfkEndpoint, max_size: usize) -> Result<KVec<u8>> {
        self.osobject_call(ep, self.cmds.get_product_attrs, max_size)
    }
}

impl AfkEndpointHandler for AvServiceHandler {
    fn on_announce(&self, svc: &AnnouncedService) -> bool {
        let name = svc.name_str();
        if name == "DCPAVAudioInterface" || name.starts_with("dcpav-audio-interface-") {
            self.opened.store(false, Ordering::Release);
            self.audio_channel.store(svc.channel, Ordering::Release);
            coordinator::notify_engine_audio_plug(self.engine_id, true);
        } else if name.starts_with("dcpav-cec-interface-") {
            self.cec_channel.store(svc.channel, Ordering::Release);
        }
        true
    }

    fn on_call(&self, msg: &IncomingEpic<'_>, reply_out: &mut [u8]) -> Result<usize> {
        if msg.group != 0 {
            return Err(ENOSYS);
        }
        reply_out.fill(0);
        Ok(reply_out.len())
    }

    fn on_report(&self, msg: &IncomingEpic<'_>) -> Result<()> {
        // Firmware sends group 2 command 1 when the display goes away and waits
        // up to 10 s for the AP to close the audio interface before completing
        // unplug. Schedule process-context close via the audio plug worker.
        if msg.group == 2 && msg.command == 1 {
            coordinator::notify_engine_audio_plug(self.engine_id, false);
        }
        Ok(())
    }

    fn on_teardown(&self, channel: u32) {
        if self
            .audio_channel
            .compare_exchange(channel, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.opened.store(false, Ordering::Release);
            coordinator::notify_engine_audio_plug(self.engine_id, false);
        }
        let _ = self
            .cec_channel
            .compare_exchange(channel, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}
