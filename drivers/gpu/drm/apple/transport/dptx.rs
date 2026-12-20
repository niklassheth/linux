// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Rust `dcpdptx-port-epic` endpoint service (replaces `dptxep.c`).
//!
//! Decoupled from physical ports: every PHY callback (`activate`, `deactivate`,
//! `get_max_link_rate`, `get_max_lane_count`, `set_active_lane_count`,
//! `set_link_rate`, `get_supports_hpd`, `set_drive_settings`) is forwarded to
//! whichever [`DptxPhyOps`] port is currently attached by the [`DisplayFabric`]
//! coordinator.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use kernel::prelude::*;
use kernel::sync::{Arc, CondVar, CondVarTimeoutResult, Mutex};
use kernel::time::msecs_to_jiffies;

use crate::common::dptx::{parse_neo_drive_request, LinkRate, NeoDriveSettings};
use crate::shim;
use crate::transport::afk::{AfkEndpoint, AfkEndpointHandler, AnnouncedService, IncomingEpic};

/// Hardware PHY callbacks implemented by an attached physical [`OutputPort`].
pub(crate) trait DptxPhyOps: Send + Sync {
    /// Target ATC / DPTX PHY index reported to firmware `connect(core, atc, die)`.
    fn dptx_target(&self) -> (u8, u8);
    /// Whether this port is Type-C managed (`true` for DP Alt-Mode, `false` for fixed HDMI).
    fn is_typec_managed(&self) -> bool {
        false
    }
    /// Activates standalone DPTX PHY (`phy_set_mode_ext(PHY_MODE_DP, submode)`).
    fn activate(&self, engine_idx: u32) -> Result<()> {
        let _ = engine_idx;
        Ok(())
    }
    /// Deactivates standalone DPTX PHY (`phy_set_mode_ext(PHY_MODE_INVALID, 0)`).
    fn deactivate(&self) -> Result<()> {
        Ok(())
    }
    /// Maximum supported DP link rate (`LinkRate`).
    fn max_link_rate(&self) -> Result<LinkRate>;
    /// Maximum supported DP lane count (`1`, `2`, or `4`).
    fn max_lane_count(&self) -> Result<u32>;
    /// Configures active lane count (`0` to deactivate).
    fn set_active_lane_count(&self, lanes: u32) -> Result<()>;
    /// Configures link rate (`LinkRate` or `None` for rate 0 / teardown).
    fn set_link_rate(&self, rate: LinkRate) -> Result<()>;
    /// Configures raw link rate in Mbps (including `0` for link teardown).
    fn set_link_rate_mbps(&self, mbps: u32) -> Result<()> {
        match mbps {
            1620 => self.set_link_rate(LinkRate::Rbr),
            2700 => self.set_link_rate(LinkRate::Hbr),
            5400 => self.set_link_rate(LinkRate::Hbr2),
            8100 => self.set_link_rate(LinkRate::Hbr3),
            _ => Ok(()),
        }
    }
    /// Returns whether the physical port reports Type-C HPD support to DCP.
    fn supports_hpd(&self) -> bool;
    /// Optional per-lane voltage swing / pre-emphasis programming.
    fn set_drive_settings(&self, settings: &NeoDriveSettings) -> Result<()> {
        let _ = settings;
        Ok(())
    }
}

/// Outbound Host -> FW `dcpdptx-port-epic` commands.
pub(crate) mod cmd {
    pub(crate) const REQUEST_DISPLAY: u32 = 6;
    pub(crate) const RELEASE_DISPLAY: u32 = 7;
    pub(crate) const SET_HPD: u32 = 8; // group 8
    pub(crate) const HPD_IRQ: u32 = 9; // group 8
    pub(crate) const CONNECT: u32 = 11;
    pub(crate) const VALIDATE_CONNECTION: u32 = 12;
}

/// Inbound FW -> Host `dcpdptx-port-epic` AP calls (`enum dptx_apcall`).
pub(crate) mod apcall {
    pub(crate) const ACTIVATE: u32 = 0;
    pub(crate) const DEACTIVATE: u32 = 1;
    pub(crate) const GET_MAX_DRIVE_SETTINGS: u32 = 2;
    pub(crate) const SET_DRIVE_SETTINGS: u32 = 3;
    pub(crate) const GET_DRIVE_SETTINGS: u32 = 4;
    pub(crate) const WILL_CHANGE_LINK_CONFIG: u32 = 5;
    pub(crate) const DID_CHANGE_LINK_CONFIG: u32 = 6;
    pub(crate) const GET_MAX_LINK_RATE: u32 = 7;
    pub(crate) const GET_LINK_RATE: u32 = 8;
    pub(crate) const SET_LINK_RATE: u32 = 9;
    pub(crate) const GET_MAX_LANE_COUNT: u32 = 10;
    pub(crate) const GET_ACTIVE_LANE_COUNT: u32 = 11;
    pub(crate) const SET_ACTIVE_LANE_COUNT: u32 = 12;
    pub(crate) const GET_SUPPORTS_DOWN_SPREAD: u32 = 13;
    pub(crate) const GET_DOWN_SPREAD: u32 = 14;
    pub(crate) const SET_DOWN_SPREAD: u32 = 15;
    pub(crate) const GET_SUPPORTS_HPD: u32 = 18;
}

struct DptxAnnounceState {
    port0_ch: u32,
    port1_ch: u32,
    announced_count: u8,
    port0_started: bool,
    connected: bool,
    link_configured: bool,
    lane_count: u32,
    drive_settings: [u32; 2],
}

/// Rust DPTX service handler bound to a single `DcpEngine`.
#[pin_data]
pub(crate) struct DptxService {
    /// Owning engine index (passed to standalone `dptxphy` `phy_set_mode_ext`).
    engine_idx: u32,
    /// Whether `set_hpd` replies `1` regardless of state (T8132 quirk).
    hpd_reply_always_one: bool,
    /// Active link rate cached for `GET_LINK_RATE` (`LinkRate` wire byte: 0x06/0x0a/0x14/0x1e).
    active_link_rate: AtomicU32,
    /// Currently attached physical port PHY (swapped dynamically by coordinator).
    #[pin]
    attached_phy: Mutex<Option<Arc<dyn DptxPhyOps>>>,
    /// Announcement, connection, and link-config state.
    #[pin]
    inner: Mutex<DptxAnnounceState>,
    /// Woken on port service announcements and `SET_ACTIVE_LANE_COUNT` completion.
    #[pin]
    waitq: CondVar,
    /// Whether port 0 is ready to use.
    port0_ready: AtomicBool,
}

impl DptxService {
    /// Creates a new DPTX service handler.
    pub(crate) fn new(engine_idx: u32, hpd_reply_always_one: bool) -> Result<Arc<Self>> {
        let inner = DptxAnnounceState {
            port0_ch: 0,
            port1_ch: 0,
            announced_count: 0,
            port0_started: false,
            connected: false,
            link_configured: false,
            lane_count: 4,
            drive_settings: [0; 2],
        };
        Arc::pin_init(
            try_pin_init!(Self {
                engine_idx,
                hpd_reply_always_one,
                active_link_rate: AtomicU32::new(LinkRate::Hbr3 as u32),
                attached_phy <- kernel::new_mutex!(None, "dcp_dptx_phy"),
                inner <- kernel::new_mutex!(inner, "dcp_dptx_state"),
                waitq <- kernel::new_condvar!("dcp_dptx_wq"),
                port0_ready: AtomicBool::new(false),
            }),
            GFP_KERNEL,
        )
    }

    /// Binds a physical output port's PHY callbacks to this engine's DPTX service.
    pub(crate) fn attach_phy(&self, phy: Arc<dyn DptxPhyOps>) {
        *self.attached_phy.lock() = Some(phy);
    }

    /// Detaches any currently bound physical output port.
    pub(crate) fn detach_phy(&self) {
        {
            let mut st = self.inner.lock();
            st.connected = false;
            st.link_configured = false;
        }
        if let Some(phy) = self.attached_phy.lock().take() {
            let _ = phy.deactivate();
        }
    }

    /// Waits for `expected_ports` DPTX services to announce on `ep`, then starts
    /// deferred compact port 0 (`0x12`) just like `dptxep_init`.
    pub(crate) fn wait_and_start_port0(
        &self,
        ep: &AfkEndpoint,
        expected_ports: u8,
        timeout_ms: u32,
    ) -> Result<()> {
        let need = expected_ports.max(1);
        let port0_ch = {
            let mut st = self.inner.lock();
            let mut rem = msecs_to_jiffies(timeout_ms);
            while st.announced_count < need || st.port0_ch == 0 {
                match self.waitq.wait_interruptible_timeout(&mut st, rem) {
                    CondVarTimeoutResult::Woken { jiffies } => rem = jiffies,
                    CondVarTimeoutResult::Timeout => {
                        if st.port0_ch != 0 {
                            break;
                        }
                        pr_warn!(
                            "appledrm: engine {} DPTX announce timed out (announced={}/{})\n",
                            self.engine_idx,
                            st.announced_count,
                            need
                        );
                        return Err(ETIMEDOUT);
                    }
                    CondVarTimeoutResult::Signal { .. } => return Err(ERESTARTSYS),
                }
            }
            if st.port0_started {
                return Ok(());
            }
            st.port0_started = true;
            st.port0_ch
        };

        if ep.is_compact() {
            ep.start_service(port0_ch)?;
        }
        Ok(())
    }

    /// Encodes the 32-bit `DCPDPTX_REMOTE_PORT` target bitfield.
    #[inline]
    fn encode_target(core: u8, atc: u8, die: u8) -> u32 {
        ((core as u32) & 0xf)
            | (((atc as u32) & 0xf) << 4)
            | (((die as u32) & 0xf) << 8)
            | (1u32 << 15)
    }

    /// Connects port 0 to `(core, atc, die)`, requests display ownership, and waits
    /// for firmware link configuration (`SET_ACTIVE_LANE_COUNT`).
    pub(crate) fn connect_port(
        &self,
        ep: &AfkEndpoint,
        core: u8,
        atc: u8,
        die: u8,
        managed: bool,
    ) -> Result<()> {
        let ch = {
            let mut st = self.inner.lock();
            if st.port0_ch == 0 {
                return Err(ENODEV);
            }
            if st.connected {
                return Ok(());
            }
            st.link_configured = false;
            st.port0_ch
        };

        let target = Self::encode_target(core, atc, die);

        let mut vcmd = [0u8; 8];
        vcmd[0..4].copy_from_slice(&0x100u32.to_le_bytes());
        vcmd[4..8].copy_from_slice(&target.to_le_bytes());
        if managed {
            ep.send_service_call_padded(ch, 0, cmd::VALIDATE_CONNECTION, &vcmd, 40, 8, 40)?;
        } else {
            let _ = ep.send_service_call_padded(ch, 0, cmd::VALIDATE_CONNECTION, &vcmd, 40, 8, 40);
        }

        let mut ccmd = [0u8; 8];
        ccmd[0..4].copy_from_slice(&0u32.to_le_bytes());
        ccmd[4..8].copy_from_slice(&target.to_le_bytes());
        pr_info!(
            "appledrm: engine {} DPTX connecting port 0 (ch={}, core={}, atc={}, die={}, target={:#x})\n",
            self.engine_idx,
            ch,
            core,
            atc,
            die,
            target
        );
        ep.send_service_call_padded(ch, 0, cmd::CONNECT, &ccmd, 24, 8, 24)?;

        pr_info!(
            "appledrm: engine {} DPTX requesting display (ch={})\n",
            self.engine_idx,
            ch
        );
        ep.send_service_call_padded(ch, 0, cmd::REQUEST_DISPLAY, &[], 16, 0, 16)?;

        self.inner.lock().connected = true;

        if managed {
            self.set_hpd(ep, true)?;
        }

        // Wait up to 4s for firmware to run DP link training (`SET_ACTIVE_LANE_COUNT`).
        {
            let mut st = self.inner.lock();
            let mut rem = msecs_to_jiffies(4000);
            while !st.link_configured {
                match self.waitq.wait_interruptible_timeout(&mut st, rem) {
                    CondVarTimeoutResult::Woken { jiffies } => rem = jiffies,
                    CondVarTimeoutResult::Timeout => {
                        pr_warn!(
                            "appledrm: engine {} DPTX linkcfg wait timed out (continuing)\n",
                            self.engine_idx
                        );
                        break;
                    }
                    CondVarTimeoutResult::Signal { .. } => break,
                }
            }
        }
        Ok(())
    }

    /// Releases display ownership and deasserts HPD on the DPTX port.
    pub(crate) fn disconnect_port(&self, ep: &AfkEndpoint) -> Result<()> {
        let ch = {
            let mut st = self.inner.lock();
            if st.port0_ch == 0 || !st.connected {
                return Ok(());
            }
            st.connected = false;
            st.link_configured = false;
            st.port0_ch
        };
        let _ = self.set_hpd(ep, false);
        let _ = ep.send_service_call_padded(ch, 0, cmd::RELEASE_DISPLAY, &[], 16, 0, 16);
        Ok(())
    }

    /// Updates HPD state on port 0 (`group=8, cmd=8`, 20B struct + 12B pad).
    pub(crate) fn set_hpd(&self, ep: &AfkEndpoint, asserted: bool) -> Result<()> {
        let ch = self.inner.lock().port0_ch;
        if ch == 0 {
            return Err(ENODEV);
        }
        let mut hcmd = [0u8; 20];
        hcmd[16..20].copy_from_slice(&u32::from(asserted).to_le_bytes());
        let resp = ep.send_service_call_padded(ch, 8, cmd::SET_HPD, &hcmd, 12, 20, 12)?;
        if resp.len() >= 20 {
            let got = u32::from_le_bytes([resp[16], resp[17], resp[18], resp[19]]);
            let expect = if self.hpd_reply_always_one {
                1
            } else {
                u32::from(asserted)
            };
            if got != expect {
                return Err(EINVAL);
            }
        }
        Ok(())
    }

    /// Signals a short HPD IRQ pulse to firmware (`group=8, cmd=9`).
    pub(crate) fn hpd_irq(&self, ep: &AfkEndpoint) -> Result<()> {
        let ch = self.inner.lock().port0_ch;
        if ch == 0 {
            return Err(ENODEV);
        }
        let hcmd = [0u8; 16];
        let _ = ep.send_service_call_padded(ch, 8, cmd::HPD_IRQ, &hcmd, 16, 16, 16)?;
        Ok(())
    }
}

impl AfkEndpointHandler for DptxService {
    fn on_announce(&self, svc: &AnnouncedService) -> bool {
        let name = svc.name_str();
        if !svc.compact && name != "dcpdptx-port-epic" && name != "AppleDCPDPTXRemotePort" {
            return true;
        }
        if svc.unit < 0 || svc.unit > 1 {
            return true;
        }
        let mut st = self.inner.lock();
        if svc.unit == 0 {
            st.port0_ch = svc.channel;
            st.port0_started = !svc.compact;
            self.port0_ready.store(true, Ordering::Release);
        } else {
            st.port1_ch = svc.channel;
        }
        st.announced_count = st.announced_count.saturating_add(1);
        drop(st);
        self.waitq.notify_all();
        // On compact endpoints, defer starting port 0 until all ports announce (`dptxep.c:756`).
        !(svc.compact && svc.unit == 0)
    }

    fn on_teardown(&self, channel: u32) {
        let mut st = self.inner.lock();
        if st.port0_ch == channel {
            st.port0_ch = 0;
            st.port0_started = false;
            st.connected = false;
            st.link_configured = false;
            self.port0_ready.store(false, Ordering::Release);
        } else if st.port1_ch == channel {
            st.port1_ch = 0;
        }
    }

    fn on_call(&self, msg: &IncomingEpic<'_>, reply_out: &mut [u8]) -> Result<usize> {
        let phy = self.attached_phy.lock().clone();
        pr_info!(
            "appledrm: engine {} DPTX AP call group={} cmd={} len={}\n",
            self.engine_idx,
            msg.group,
            msg.command,
            msg.payload.len()
        );

        if msg.group == 1 {
            // Group 1 (compact 80B record or Neo drive settings): echo prefix, clear retcode.
            if (msg.command == 3 || msg.command == 4) && msg.payload.len() >= 32 {
                if let (Some(p), Ok(settings)) =
                    (phy.as_ref(), parse_neo_drive_request(msg.command, msg.payload))
                {
                    if msg.command == 3 {
                        let _ = p.set_drive_settings(&settings);
                    }
                }
            }
            let copy_len = core::cmp::min(core::cmp::min(msg.payload.len(), reply_out.len()), 32);
            reply_out[..copy_len].copy_from_slice(&msg.payload[..copy_len]);
            if reply_out.len() >= 4 {
                reply_out[..4].fill(0);
            }
            return Ok(reply_out.len());
        }

        if msg.group != 0 {
            return Err(ENOSYS);
        }

        match msg.command {
            apcall::ACTIVATE => {
                pr_info!("appledrm: engine {} DPTX AP call ACTIVATE\n", self.engine_idx);
                if let Some(p) = phy.as_ref() {
                    if let Err(e) = p.activate(self.engine_idx) {
                        pr_err!(
                            "appledrm: engine {} DPTX PHY activate failed: {:?}\n",
                            self.engine_idx,
                            e
                        );
                    }
                }
                let n = core::cmp::min(msg.payload.len(), reply_out.len());
                reply_out[..n].copy_from_slice(&msg.payload[..n]);
                if reply_out.len() >= 4 {
                    reply_out[..4].fill(0);
                }
                Ok(reply_out.len())
            }
            apcall::DEACTIVATE => {
                if let Some(p) = phy.as_ref() {
                    let _ = p.deactivate();
                }
                let n = core::cmp::min(msg.payload.len(), reply_out.len());
                reply_out[..n].copy_from_slice(&msg.payload[..n]);
                if reply_out.len() >= 4 {
                    reply_out[..4].fill(0);
                }
                Ok(reply_out.len())
            }
            apcall::GET_MAX_DRIVE_SETTINGS => {
                if reply_out.len() < 32 {
                    return Err(EINVAL);
                }
                reply_out[..4].copy_from_slice(&0u32.to_le_bytes());
                reply_out[16..20].copy_from_slice(&3u32.to_le_bytes());
                reply_out[20..24].copy_from_slice(&3u32.to_le_bytes());
                Ok(reply_out.len())
            }
            apcall::SET_DRIVE_SETTINGS => {
                if msg.payload.len() < 44 || reply_out.len() < 44 {
                    return Err(EINVAL);
                }
                reply_out[..44].copy_from_slice(&msg.payload[..44]);
                reply_out[..4].copy_from_slice(&0u32.to_le_bytes());
                let ds0 = u32::from_le_bytes([
                    msg.payload[32],
                    msg.payload[33],
                    msg.payload[34],
                    msg.payload[35],
                ]);
                let ds1 = u32::from_le_bytes([
                    msg.payload[40],
                    msg.payload[41],
                    msg.payload[42],
                    msg.payload[43],
                ]);
                self.inner.lock().drive_settings = [ds0, ds1];
                Ok(reply_out.len())
            }
            apcall::GET_DRIVE_SETTINGS => {
                if msg.payload.len() < 44 || reply_out.len() < 44 {
                    return Err(EINVAL);
                }
                reply_out[..44].copy_from_slice(&msg.payload[..44]);
                let st = self.inner.lock();
                reply_out[..4].copy_from_slice(&st.lane_count.to_le_bytes());
                reply_out[32..36].copy_from_slice(&st.drive_settings[0].to_le_bytes());
                reply_out[36..40].copy_from_slice(&0u32.to_le_bytes());
                reply_out[40..44].copy_from_slice(&st.drive_settings[1].to_le_bytes());
                Ok(reply_out.len())
            }
            apcall::WILL_CHANGE_LINK_CONFIG => Ok(reply_out.len()),
            apcall::DID_CHANGE_LINK_CONFIG => {
                // SAFETY: wait 10ms for PHY link config to settle (`dptxep.c:410`).
                unsafe { shim::appledrm_subsys_msleep(10) };
                Ok(reply_out.len())
            }
            apcall::GET_MAX_LINK_RATE => {
                if reply_out.len() < 32 {
                    return Err(EINVAL);
                }
                let rate = phy
                    .as_ref()
                    .and_then(|p| p.max_link_rate().ok())
                    .unwrap_or(LinkRate::Hbr3) as u32;
                reply_out[..4].copy_from_slice(&0u32.to_le_bytes());
                reply_out[16..20].copy_from_slice(&rate.to_le_bytes());
                Ok(reply_out.len())
            }
            apcall::GET_LINK_RATE => {
                if reply_out.len() < 32 {
                    return Err(EINVAL);
                }
                let rate = self.active_link_rate.load(Ordering::Acquire);
                reply_out[..4].copy_from_slice(&0u32.to_le_bytes());
                reply_out[16..20].copy_from_slice(&rate.to_le_bytes());
                Ok(reply_out.len())
            }
            apcall::SET_LINK_RATE => {
                if msg.payload.len() < 32 || reply_out.len() < 32 {
                    return Err(EINVAL);
                }
                let raw = u32::from_le_bytes([
                    msg.payload[16],
                    msg.payload[17],
                    msg.payload[18],
                    msg.payload[19],
                ]);
                let mbps = match raw {
                    0x06 => 1620,
                    0x0a => 2700,
                    0x14 => 5400,
                    0x1e => 8100,
                    0 => 0,
                    _ => return Err(EINVAL),
                };
                pr_info!(
                    "appledrm: engine {} DPTX SET_LINK_RATE raw={:#x} ({} Mbps)\n",
                    self.engine_idx,
                    raw,
                    mbps
                );
                let mut retcode = 0u32;
                let mut applied = raw;
                if let Some(p) = phy.as_ref() {
                    if let Err(e) = p.set_link_rate_mbps(mbps) {
                        pr_warn!(
                            "appledrm: engine {} PHY set_link_rate {} failed: {:?}\n",
                            self.engine_idx,
                            mbps,
                            e
                        );
                        retcode = u32::from(raw != 0);
                        applied = 0;
                    }
                }
                self.active_link_rate.store(applied, Ordering::Release);
                reply_out[..4].copy_from_slice(&retcode.to_le_bytes());
                reply_out[16..20].copy_from_slice(&applied.to_le_bytes());
                Ok(reply_out.len())
            }
            apcall::GET_MAX_LANE_COUNT => {
                if reply_out.len() < 32 {
                    return Err(EINVAL);
                }
                let lanes = phy
                    .as_ref()
                    .and_then(|p| p.max_lane_count().ok())
                    .unwrap_or(4);
                self.inner.lock().lane_count = lanes;
                reply_out[..4].copy_from_slice(&u32::from(lanes == 0).to_le_bytes());
                reply_out[16..24].copy_from_slice(&(lanes as u64).to_le_bytes());
                Ok(reply_out.len())
            }
            apcall::GET_ACTIVE_LANE_COUNT => {
                if reply_out.len() < 32 {
                    return Err(EINVAL);
                }
                let lanes = self.inner.lock().lane_count;
                reply_out[..4].copy_from_slice(&0u32.to_le_bytes());
                reply_out[16..24].copy_from_slice(&(lanes as u64).to_le_bytes());
                Ok(reply_out.len())
            }
            apcall::SET_ACTIVE_LANE_COUNT => {
                if msg.payload.len() < 32 || reply_out.len() < 32 {
                    return Err(EINVAL);
                }
                let lanes = u64::from_le_bytes([
                    msg.payload[16],
                    msg.payload[17],
                    msg.payload[18],
                    msg.payload[19],
                    msg.payload[20],
                    msg.payload[21],
                    msg.payload[22],
                    msg.payload[23],
                ]) as u32;
                pr_info!(
                    "appledrm: engine {} DPTX SET_ACTIVE_LANE_COUNT lanes={}\n",
                    self.engine_idx,
                    lanes
                );
                let mut retcode = 0u32;
                let mut applied = lanes;
                if let Some(p) = phy.as_ref() {
                    if let Err(e) = p.set_active_lane_count(lanes) {
                        pr_warn!(
                            "appledrm: engine {} PHY set_lanes {} failed: {:?}\n",
                            self.engine_idx,
                            lanes,
                            e
                        );
                        retcode = 1;
                        applied = 0;
                    }
                }
                {
                    let mut st = self.inner.lock();
                    if retcode == 0 {
                        st.lane_count = applied;
                    }
                    if applied > 0 {
                        st.link_configured = true;
                    }
                }
                if applied > 0 {
                    self.waitq.notify_all();
                }
                reply_out[..4].copy_from_slice(&retcode.to_le_bytes());
                reply_out[16..24].copy_from_slice(&(applied as u64).to_le_bytes());
                Ok(reply_out.len())
            }
            apcall::GET_SUPPORTS_DOWN_SPREAD => {
                if reply_out.len() < 32 {
                    return Err(EINVAL);
                }
                reply_out[..4].copy_from_slice(&0u32.to_le_bytes());
                reply_out[16..20].copy_from_slice(&0u32.to_le_bytes());
                Ok(reply_out.len())
            }
            apcall::GET_SUPPORTS_HPD => {
                if reply_out.len() < 32 {
                    return Err(EINVAL);
                }
                let supported = phy.as_ref().map(|p| u32::from(p.supports_hpd())).unwrap_or(0);
                reply_out[..4].copy_from_slice(&0u32.to_le_bytes());
                reply_out[16..20].copy_from_slice(&supported.to_le_bytes());
                Ok(reply_out.len())
            }
            apcall::GET_DOWN_SPREAD | apcall::SET_DOWN_SPREAD | _ => {
                let n = core::cmp::min(msg.payload.len(), reply_out.len());
                reply_out[..n].copy_from_slice(&msg.payload[..n]);
                if reply_out.len() >= 4 {
                    reply_out[..4].fill(0);
                }
                Ok(reply_out.len())
            }
        }
    }
}
