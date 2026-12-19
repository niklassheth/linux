// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer-1 DCP engine power & RTKit lifecycle state machine.
//!
//! All chip-specific power sequencing rules are driven strictly by
//! [`PowerModel`] in [`ChipConfig`] — never by chip-identity conditionals.
//! In particular:
//! - [`PowerModel::DirectPmgrCpu`] (`T8132`): host may toggle both `fe` and
//!   `cpu` PMGR domains and `ASC_CPU_CONTROL`.
//! - [`PowerModel::PmpReportOnly`] (`T6040`/`T6041`/`T6050` external): host
//!   NEVER touches EL1-locked `ps_dispext*_cpu`; uses `fe` + `apple_pmp_report`
//!   + `ASC_CPU_CONTROL` + retained RTKit lifecycle.
//! - [`PowerModel::ProtectedHostEp30`] (`T6050` internal OLED / `T8142`
//!   protected host): delegates protected coprocessor power state through the
//!   secondary-host mailbox endpoint `0x30`.

use kernel::prelude::*;

use crate::config::PowerModel;

/// Clean lifecycle state of one Layer-1 `DcpEngine`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum EngineState {
    /// Coprocessor powered down / idle (consumes zero power until claimed by a port).
    ColdOff,
    /// Power rails enabled, ASC released, RTKit + AFK + IOMFB startup in progress.
    Booting,
    /// IOMFB initialized and ready for modesets and atomic swaps.
    Running,
    /// Retained firmware parked (`suspend_retained` / `park`) awaiting fast wake.
    Parked,
    /// Coprocessor reported an RTKit crash and requires full cold reset.
    Crashed,
}

/// Hardware power-domain & ASC callbacks supplied by [`DcpEngine`] to the FSM.
pub trait LifecycleOps {
    /// Enables the front-end (`fe`) PMGR power domain (always safe at EL1).
    fn power_fe(&self, on: bool) -> Result<()>;
    /// Enables the coprocessor (`cpu`) PMGR power domain (ONLY called for `DirectPmgrCpu`).
    fn power_cpu(&self, on: bool) -> Result<()>;
    /// Reports active/idle state to PMP (`apple_pmp_report`) if configured.
    fn pmp_report(&self, active: bool) -> Result<()>;
    /// Sets or clears `ASC_CPU_CONTROL.CPU_RUN` (bit 4) via coproc MMIO.
    fn set_asc_cpu_run(&self, run: bool) -> Result<()>;
    /// Returns true if `ASC_CPU_CONTROL.CPU_RUN` is currently asserted (e.g. lit by iBoot).
    fn is_asc_running(&self) -> bool;
    /// Boots or wakes RTKit (`boot` on cold start, `boot_retained` from `Parked`).
    fn rtkit_wake(&self, from_parked: bool) -> Result<()>;
    /// Gracefully idles / parks RTKit before powering down.
    fn rtkit_sleep(&self, retain: bool) -> Result<()>;
    /// Protected secondary-host mailbox hook (EP `0x30`) for `ProtectedHostEp30`.
    fn second_host_power(&self, on: bool) -> Result<()>;
}

/// Deterministic lifecycle controller for one [`DcpEngine`].
pub struct EngineLifecycle {
    model: PowerModel,
    state: EngineState,
    iboot_active: bool,
}

impl EngineLifecycle {
    /// Creates a new lifecycle controller, probing whether iBoot left the engine lit.
    pub fn new(model: PowerModel, iboot_active: bool) -> Self {
        Self {
            model,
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
    pub fn state(&self) -> EngineState {
        self.state
    }

    /// Returns whether this engine was already lit by iBoot at kernel probe.
    #[inline]
    pub fn was_iboot_active(&self) -> bool {
        self.iboot_active
    }

    /// Marks the engine as fully running once IOMFB startup finishes.
    #[inline]
    pub fn mark_running(&mut self) {
        self.state = EngineState::Running;
    }

    /// Marks the engine crashed after an RTKit crash callback.
    #[inline]
    pub fn mark_crashed(&mut self) {
        self.state = EngineState::Crashed;
    }

    /// Brings the engine from `ColdOff` or `Parked` up to `Booting` (RTKit awake).
    pub fn wake(&mut self, ops: &dyn LifecycleOps) -> Result<()> {
        match self.state {
            EngineState::Running => return Ok(()),
            EngineState::Booting => {
                // Already powered (e.g. iBoot-active engine being adopted):
                // acquire Linux PM domain refcounts so genpd keeps them active,
                // then ensure ASC CPU_RUN is asserted, PMP reported, and RTKit woken.
                ops.power_fe(true)?;
                if self.model == PowerModel::DirectPmgrCpu {
                    ops.power_cpu(true)?;
                }
                ops.pmp_report(true)?;
                ops.set_asc_cpu_run(true)?;
                ops.rtkit_wake(false)?;
                return Ok(());
            }
            EngineState::Parked => {
                self.state = EngineState::Booting;
                ops.pmp_report(true)?;
                if self.model == PowerModel::ProtectedHostEp30 {
                    ops.second_host_power(true)?;
                }
                ops.rtkit_wake(true)?;
                return Ok(());
            }
            EngineState::ColdOff | EngineState::Crashed => {}
        }

        self.state = EngineState::Booting;
        ops.pmp_report(true)?;
        ops.power_fe(true)?;

        match self.model {
            PowerModel::DirectPmgrCpu => {
                ops.power_cpu(true)?;
                ops.set_asc_cpu_run(true)?;
                ops.rtkit_wake(false)?;
            }
            PowerModel::PmpReportOnly => {
                // NEVER touch EL1-locked `ps_dispext*_cpu` (causes SError on T6040/T6041/T6050).
                if !ops.is_asc_running() {
                    ops.set_asc_cpu_run(true)?;
                }
                ops.rtkit_wake(false)?;
            }
            PowerModel::ProtectedHostEp30 => {
                ops.second_host_power(true)?;
                ops.rtkit_wake(false)?;
            }
        }
        Ok(())
    }

    /// Retires or parks an unused engine to save power (`supports_retirement`).
    pub fn sleep(&mut self, ops: &dyn LifecycleOps, retain: bool) -> Result<()> {
        if self.state == EngineState::ColdOff {
            return Ok(());
        }

        let _ = ops.rtkit_sleep(retain);

        if retain && self.state != EngineState::Crashed {
            if self.model == PowerModel::ProtectedHostEp30 {
                let _ = ops.second_host_power(false);
            }
            let _ = ops.pmp_report(false);
            self.state = EngineState::Parked;
            return Ok(());
        }

        match self.model {
            PowerModel::DirectPmgrCpu => {
                let _ = ops.set_asc_cpu_run(false);
                let _ = ops.power_cpu(false);
                let _ = ops.power_fe(false);
            }
            PowerModel::PmpReportOnly => {
                let _ = ops.power_fe(false);
            }
            PowerModel::ProtectedHostEp30 => {
                let _ = ops.second_host_power(false);
                let _ = ops.power_fe(false);
            }
        }
        let _ = ops.pmp_report(false);
        self.state = EngineState::ColdOff;
        Ok(())
    }
}
