// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer 3: Display crossbar (`dpxbar`) topology & exclusive route allocator.
//!
//! Tracks which floating [`EngineId`]s can reach which physical [`PortId`]s
//! (directly populating DRM `encoder.possible_crtcs`) and guarantees that no
//! two ports ever select the same crossbar UFP or mux control simultaneously.

use kernel::prelude::*;

use crate::port::PortId;

/// Unique identifier for a registered Layer-1 `DcpEngine`.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug)]
pub(crate) struct EngineId(pub(crate) u32);

/// One valid crossbar route connecting `engine` to `port`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct XbarEdge {
    /// Source display engine.
    pub(crate) engine: EngineId,
    /// Destination physical output port.
    pub(crate) port: PortId,
    /// Upstream-facing port (UFP) index on the crossbar (`mux-index`).
    pub(crate) ufp_index: u32,
}

/// Active programmed route held while a port is connected to an engine.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct ActiveRoute {
    /// Claimed display engine.
    pub(crate) engine: EngineId,
    /// Connected physical output port.
    pub(crate) port: PortId,
    /// Selected crossbar UFP mux index.
    pub(crate) ufp_index: u32,
}

/// Display crossbar routing table owned directly by [`FabricState`] under
/// `DisplayFabric::state` (no separate mutex, eliminating `xbar <-> fabric`
/// lock inversion).
pub(crate) struct DisplayXbar {
    edges: KVec<XbarEdge>,
    active: KVec<ActiveRoute>,
    affinity: KVec<(PortId, EngineId)>,
    max_active_displays: u32,
}

impl DisplayXbar {
    /// Creates an empty crossbar router.
    pub(crate) fn new() -> Self {
        Self {
            edges: KVec::new(),
            active: KVec::new(),
            affinity: KVec::new(),
            max_active_displays: 0,
        }
    }

    /// Sets an optional global cap on simultaneously active display routes (`0` = unlimited).
    pub(crate) fn set_max_active_displays(&mut self, max_displays: u32) {
        self.max_active_displays = max_displays;
    }

    /// Registers a hardware-reachable `(engine, port, ufp_index)` crossbar edge.
    pub(crate) fn add_edge(&mut self, edge: XbarEdge) -> Result<()> {
        if !self.edges.iter().any(|e| *e == edge) {
            self.edges.push(edge, GFP_KERNEL)?;
            self.edges
                .as_mut_slice()
                .sort_unstable_by_key(|e| (e.port.0, e.engine.0));
        }
        Ok(())
    }

    /// Returns whether `engine` can drive `port` via a registered crossbar edge.
    pub(crate) fn can_route(&self, port: PortId, engine: EngineId) -> bool {
        self.edges
            .iter()
            .any(|e| e.port == port && e.engine == engine)
    }

    /// Claims an idle reachable usable engine for `port`, skipping dead engines:
    /// 1. `preferred` if free, reachable, and usable (e.g. iBoot-lit engine for handoff),
    /// 2. the last engine used by `port` (affinity) if usable,
    /// 3. the lowest-ID idle reachable usable engine.
    pub(crate) fn claim_route(
        &mut self,
        port: PortId,
        preferred: Option<EngineId>,
        usable: impl Fn(EngineId) -> bool,
    ) -> Result<ActiveRoute> {
        if let Some(existing) = self.active.iter().find(|r| r.port == port) {
            return Ok(*existing);
        }

        if !self.edges.iter().any(|e| e.port == port) {
            return Err(ENODEV);
        }

        if self.max_active_displays > 0
            && (self.active.len() as u32) >= self.max_active_displays
        {
            return Err(EBUSY);
        }

        let affinity_eng = self
            .affinity
            .iter()
            .find(|(p, _)| *p == port)
            .map(|(_, e)| *e);

        let mut chosen_edge: Option<XbarEdge> = None;

        for candidate in [preferred, affinity_eng].into_iter().flatten() {
            if !usable(candidate) {
                continue;
            }
            if let Some(edge) = self
                .edges
                .iter()
                .find(|e| e.port == port && e.engine == candidate)
                .copied()
            {
                if !self.active.iter().any(|r| r.engine == edge.engine) {
                    chosen_edge = Some(edge);
                    break;
                }
            }
        }

        if chosen_edge.is_none() {
            chosen_edge = self
                .edges
                .iter()
                .find(|e| {
                    e.port == port
                        && usable(e.engine)
                        && !self.active.iter().any(|r| r.engine == e.engine)
                })
                .copied();
        }

        let chosen = chosen_edge.ok_or(EBUSY)?;

        let route = ActiveRoute {
            engine: chosen.engine,
            port,
            ufp_index: chosen.ufp_index,
        };
        self.active.push(route, GFP_KERNEL)?;
        if let Some(entry) = self.affinity.iter_mut().find(|(p, _)| *p == port) {
            entry.1 = chosen.engine;
        } else {
            let _ = self.affinity.push((port, chosen.engine), GFP_KERNEL);
        }
        Ok(route)
    }

    /// Releases the active route owned by `port`, returning the freed `ActiveRoute`.
    pub(crate) fn release_route(&mut self, port: PortId) -> Option<ActiveRoute> {
        let idx = self.active.iter().position(|r| r.port == port)?;
        Some(self.active.swap_remove(idx))
    }

    /// Looks up the engine currently routed to `port`, if any.
    pub(crate) fn engine_for_port(&self, port: PortId) -> Option<EngineId> {
        self.active
            .iter()
            .find(|r| r.port == port)
            .map(|r| r.engine)
    }

    /// Looks up the port currently driven by `engine`, if any.
    pub(crate) fn port_for_engine(&self, engine: EngineId) -> Option<PortId> {
        self.active
            .iter()
            .find(|r| r.engine == engine)
            .map(|r| r.port)
    }
}
