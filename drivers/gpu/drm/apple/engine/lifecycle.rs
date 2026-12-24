// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer-1 DCP engine power & RTKit lifecycle state machine.
//!
//! All power-domain holds, PMP votes, shared display PMGR holds, DART stream
//! state, and lifecycle transitions live in [`EnginePower`] under
//! `DcpEngine::power_lock`.

use kernel::prelude::*;

/// Reason an engine entered [`EngineState::Dead`].
///
/// `Dead` is terminal until the driver is rebound, which for a built-in panel
/// means until reboot, so it is reserved for failures that leave the output
/// unusable:
/// - firmware crashed;
/// - an IOMFB call was never answered: calls are strictly nested, so nothing can
///   be sent past it;
/// - the DPTX endpoint of an external engine failed;
/// - a boot, park or resume step failed.
///
/// The other AFK endpoints (EDID, audio, HDCP, diagnostics) carry nothing that
/// scanout depends on. They fail alone and the engine continues without them.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum FailKind {
    /// Coprocessor reported an RTKit crash.
    RtkitCrash,
    /// An IOMFB synchronous RPC timed out.
    RpcTimeout,
    /// Cold boot failed part-way.
    BootFailed,
    /// Retained park failed part-way.
    ParkFailed,
    /// Retained resume failed part-way.
    ResumeFailed,
    /// A critical AFK endpoint failed (ring corruption or TX failure).
    EndpointDead,
}

impl FailKind {
    /// Encodes `self` into a non-zero `u8` for the monotonic `DcpEngine::dead` atomic.
    #[inline]
    pub(crate) const fn to_u8(self) -> u8 {
        match self {
            Self::RtkitCrash => 1,
            Self::RpcTimeout => 2,
            Self::BootFailed => 3,
            Self::ParkFailed => 4,
            Self::ResumeFailed => 5,
            Self::EndpointDead => 6,
        }
    }

    /// Decodes a `u8` from `DcpEngine::dead` (`0` = alive).
    #[inline]
    pub(crate) const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::RtkitCrash),
            2 => Some(Self::RpcTimeout),
            3 => Some(Self::BootFailed),
            4 => Some(Self::ParkFailed),
            5 => Some(Self::ResumeFailed),
            6 => Some(Self::EndpointDead),
            _ => None,
        }
    }
}

/// Lifecycle state of one Layer-1 `DcpEngine`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum EngineState {
    /// Probed from DT; Linux has not yet adopted or powered down this engine.
    Unadopted { asc_running: bool },
    /// Powered down cold (ASC stopped, all power domains and votes released).
    ColdOff,
    /// Cold boot in progress (powering rails, RTKit wake, AFK/IOMFB startup).
    Booting,
    /// IOMFB initialized and ready for modesets and atomic swaps.
    Running,
    /// Retained park in progress (`prepare_retained_sleep` -> AFK idle -> RTKit park).
    Parking,
    /// Retained firmware parked awaiting fast wake.
    Parked,
    /// Retained resume in progress (`rearm_retained` -> `boot_retained` -> AFK resume).
    Resuming,
    /// Terminal failure: on Apple Silicon, restarting an ASC after an unparked
    /// crash faults on `L2C_ERR_ADR` because iBoot/TZ does not re-establish the
    /// firmware text mapping. A `Dead` engine is cleanly powered down on retire
    /// and permanently excluded from routing until driver rebind.
    Dead(FailKind),
}

/// Single authoritative power and lifecycle state owned by `DcpEngine::power_lock`.
pub(crate) struct EnginePower {
    pub(crate) state: EngineState,
    pub(crate) fe_pm_held: bool,
    pub(crate) cpu_pm_held: bool,
    pub(crate) pmp_pm_held: bool,
    pub(crate) dev_rpm_held: bool,
    pub(crate) shared_pmgr_held: bool,
    pub(crate) dart_streams_disabled: bool,
    /// The RTKit client, AFK rings and IOMFB memory have been freed for good.
    pub(crate) torn_down: bool,
}

impl EnginePower {
    /// Creates initial power state matching the probe-time hardware holds.
    pub(crate) fn new(
        iboot_active: bool,
        fe_pm_held: bool,
        cpu_pm_held: bool,
        pmp_pm_held: bool,
        shared_pmgr_held: bool,
    ) -> Self {
        Self {
            state: EngineState::Unadopted {
                asc_running: iboot_active,
            },
            fe_pm_held,
            cpu_pm_held,
            pmp_pm_held,
            dev_rpm_held: true,
            shared_pmgr_held,
            dart_streams_disabled: false,
            torn_down: false,
        }
    }

    /// Returns whether any power domain, runtime-PM ref, PMP vote, or shared PMGR bit is held.
    #[inline]
    pub(crate) fn any_power_held(&self) -> bool {
        self.fe_pm_held
            || self.cpu_pm_held
            || self.pmp_pm_held
            || self.dev_rpm_held
            || self.shared_pmgr_held
            || !self.dart_streams_disabled
    }

    /// Transitions `Unadopted { .. } | ColdOff -> Booting`.
    pub(crate) fn begin_boot(&mut self) -> Result<()> {
        match self.state {
            EngineState::Unadopted { .. } | EngineState::ColdOff => {
                self.state = EngineState::Booting;
                Ok(())
            }
            _ => Err(EINVAL),
        }
    }

    /// Transitions `Parked -> Resuming`.
    pub(crate) fn begin_resume(&mut self) -> Result<()> {
        match self.state {
            EngineState::Parked => {
                self.state = EngineState::Resuming;
                Ok(())
            }
            _ => Err(EINVAL),
        }
    }

    /// Transitions `Booting | Resuming -> Running`.
    pub(crate) fn finish_running(&mut self) -> Result<()> {
        match self.state {
            EngineState::Booting | EngineState::Resuming => {
                self.state = EngineState::Running;
                Ok(())
            }
            _ => Err(EINVAL),
        }
    }

    /// Transitions `Running -> Parking`.
    pub(crate) fn begin_park(&mut self) -> Result<()> {
        match self.state {
            EngineState::Running => {
                self.state = EngineState::Parking;
                Ok(())
            }
            _ => Err(EINVAL),
        }
    }

    /// Transitions `Parking -> Parked`.
    pub(crate) fn finish_parked(&mut self) -> Result<()> {
        match self.state {
            EngineState::Parking => {
                self.state = EngineState::Parked;
                Ok(())
            }
            _ => Err(EINVAL),
        }
    }

    /// Transitions `Unadopted { .. } | Parking | ColdOff -> ColdOff`.
    pub(crate) fn finish_cold_off(&mut self) -> Result<()> {
        match self.state {
            EngineState::Unadopted { .. } | EngineState::Parking | EngineState::ColdOff => {
                self.state = EngineState::ColdOff;
                Ok(())
            }
            _ => Err(EINVAL),
        }
    }

    /// Moves the engine to terminal `Dead(kind)` from any state.
    pub(crate) fn mark_dead(&mut self, kind: FailKind) {
        self.state = EngineState::Dead(kind);
    }
}
