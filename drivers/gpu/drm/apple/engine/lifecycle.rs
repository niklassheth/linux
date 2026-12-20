// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer-1 DCP engine power & RTKit lifecycle state machine.
//!
//! Power domains (`"fe"`, `"cpu"`), PMP votes (`apple,pmp-report`), and shared
//! display PMGR (`apple,display-shared-pmgr`) are driven purely by Device Tree
//! presence without chip-identity conditionals.

/// Clean lifecycle state of one Layer-1 `DcpEngine`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum EngineState {
    /// Never started by Linux and powered down.
    ColdOff,
    /// Power rails enabled, ASC released, RTKit + AFK + IOMFB startup in progress.
    Booting,
    /// IOMFB initialized and ready for modesets and atomic swaps.
    Running,
    /// Retained firmware parked (`idle_ap` -> `idle_iop` -> `park`) awaiting fast wake.
    Parked,
    /// The coprocessor crashed or a power transition failed part-way. Terminal:
    /// no other state is entered until the driver is rebound.
    Crashed,
}

/// Deterministic lifecycle controller for one [`DcpEngine`].
pub(crate) struct EngineLifecycle {
    state: EngineState,
    iboot_active: bool,
}

impl EngineLifecycle {
    /// Creates a new lifecycle controller, probing whether iBoot left the engine lit.
    pub(crate) fn new(iboot_active: bool) -> Self {
        Self {
            state: if iboot_active {
                EngineState::Booting
            } else {
                EngineState::ColdOff
            },
            iboot_active,
        }
    }

    /// Returns current lifecycle state.
    #[inline]
    pub(crate) fn state(&self) -> EngineState {
        self.state
    }

    /// Returns whether this engine was already lit by iBoot at kernel probe.
    #[inline]
    pub(crate) fn was_iboot_active(&self) -> bool {
        self.iboot_active
    }

    /// Marks the engine as booting/waking.
    #[inline]
    pub(crate) fn mark_booting(&mut self) {
        if self.state != EngineState::Crashed {
            self.state = EngineState::Booting;
        }
    }

    /// Marks the engine as fully running once IOMFB startup / retained wake finishes.
    #[inline]
    pub(crate) fn mark_running(&mut self) {
        if self.state != EngineState::Crashed {
            self.state = EngineState::Running;
        }
    }

    /// Marks the engine as parked in retained sleep (`Parked`).
    #[inline]
    pub(crate) fn mark_parked(&mut self) {
        if self.state != EngineState::Crashed {
            self.state = EngineState::Parked;
        }
    }

    /// Marks the engine powered down cold (`ColdOff`).
    #[inline]
    pub(crate) fn mark_cold_off(&mut self) {
        if self.state != EngineState::Crashed {
            self.state = EngineState::ColdOff;
        }
    }

    /// Marks the engine crashed after an RTKit crash callback.
    #[inline]
    pub(crate) fn mark_crashed(&mut self) {
        self.state = EngineState::Crashed;
    }
}
