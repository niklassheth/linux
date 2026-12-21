// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer 3: Display crossbar (`dpxbar`) topology & exclusive route allocator.
//!
//! Tracks which floating [`EngineId`]s can reach which physical [`PortId`]s
//! (directly populating DRM `encoder.possible_crtcs`) and guarantees that no
//! two ports ever select the same crossbar UFP or mux control simultaneously.

use kernel::prelude::*;
use kernel::sync::{Arc, Mutex};

use crate::engine::lifecycle::EngineUsability;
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

struct XbarInner {
    edges: KVec<XbarEdge>,
    active: KVec<ActiveRoute>,
    affinity: KVec<(PortId, EngineId)>,
    max_active_displays: u32,
}

/// Thread-safe display crossbar routing table.
#[pin_data]
pub(crate) struct DisplayXbar {
    #[pin]
    inner: Mutex<XbarInner>,
}

impl DisplayXbar {
    /// Creates an empty crossbar router.
    pub(crate) fn new() -> Result<Arc<Self>> {
        let inner = XbarInner {
            edges: KVec::new(),
            active: KVec::new(),
            affinity: KVec::new(),
            max_active_displays: 0,
        };
        Arc::pin_init(
            try_pin_init!(Self {
                inner <- kernel::new_mutex!(inner, "dcp_xbar"),
            }),
            GFP_KERNEL,
        )
    }

    /// Sets an optional global cap on simultaneously active display routes (`0` = unlimited).
    pub(crate) fn set_max_active_displays(&self, max_displays: u32) {
        self.inner.lock().max_active_displays = max_displays;
    }

    /// Registers a hardware-reachable `(engine, port, ufp_index)` crossbar edge.
    pub(crate) fn add_edge(&self, edge: XbarEdge) -> Result<()> {
        let mut inner = self.inner.lock();
        if !inner.edges.iter().any(|e| *e == edge) {
            inner.edges.push(edge, GFP_KERNEL)?;
            inner
                .edges
                .as_mut_slice()
                .sort_unstable_by_key(|e| (e.port.0, e.engine.0));
        }
        Ok(())
    }

    /// Returns whether `port` has at least one hardware crossbar edge.
    pub(crate) fn has_edges_for_port(&self, port: PortId) -> bool {
        self.inner.lock().edges.iter().any(|e| e.port == port)
    }

    /// Returns whether `engine` can drive `port` via a registered crossbar edge.
    pub(crate) fn can_route(&self, port: PortId, engine: EngineId) -> bool {
        self.inner
            .lock()
            .edges
            .iter()
            .any(|e| e.port == port && e.engine == engine)
    }

    /// Claims an idle reachable engine for `port`, preferring healthy engines over
    /// recoverable failed ones, and skipping dead engines completely:
    /// 1. `preferred` if free, reachable, and healthy (e.g. iBoot-lit engine for handoff),
    /// 2. the last engine used by `port` (affinity) if healthy,
    /// 3. the lowest-ID idle reachable healthy engine,
    /// 4. only if no healthy engine is reachable/free, a `Recoverable` idle engine.
    pub(crate) fn claim_route(
        &self,
        port: PortId,
        preferred: Option<EngineId>,
        usability: impl Fn(EngineId) -> EngineUsability,
    ) -> Result<ActiveRoute> {
        let mut inner = self.inner.lock();

        if let Some(existing) = inner.active.iter().find(|r| r.port == port) {
            return Ok(*existing);
        }

        if !inner.edges.iter().any(|e| e.port == port) {
            return Err(ENODEV);
        }

        if inner.max_active_displays > 0
            && (inner.active.len() as u32) >= inner.max_active_displays
        {
            return Err(EBUSY);
        }

        let affinity_eng = inner
            .affinity
            .iter()
            .find(|(p, _)| *p == port)
            .map(|(_, e)| *e);

        let mut chosen_edge: Option<XbarEdge> = None;

        // Pass 1: healthy preferred / affinity / lowest-ID idle engine.
        for candidate in [preferred, affinity_eng].into_iter().flatten() {
            if usability(candidate) != EngineUsability::Healthy {
                continue;
            }
            if let Some(edge) = inner
                .edges
                .iter()
                .find(|e| e.port == port && e.engine == candidate)
                .copied()
            {
                if !inner.active.iter().any(|r| r.engine == edge.engine) {
                    chosen_edge = Some(edge);
                    break;
                }
            }
        }

        if chosen_edge.is_none() {
            chosen_edge = inner
                .edges
                .iter()
                .find(|e| {
                    e.port == port
                        && usability(e.engine) == EngineUsability::Healthy
                        && !inner.active.iter().any(|r| r.engine == e.engine)
                })
                .copied();
        }

        // Pass 2: if no healthy engine is available, allow a recoverable engine
        // so single-engine ports (e.g. internal panel or fixed HDMI) can recover.
        let chosen = match chosen_edge {
            Some(e) => e,
            None => inner
                .edges
                .iter()
                .find(|e| {
                    e.port == port
                        && usability(e.engine) == EngineUsability::Recoverable
                        && !inner.active.iter().any(|r| r.engine == e.engine)
                })
                .copied()
                .ok_or(EBUSY)?,
        };

        let route = ActiveRoute {
            engine: chosen.engine,
            port,
            ufp_index: chosen.ufp_index,
        };
        inner.active.push(route, GFP_KERNEL)?;
        if let Some(entry) = inner.affinity.iter_mut().find(|(p, _)| *p == port) {
            entry.1 = chosen.engine;
        } else {
            let _ = inner.affinity.push((port, chosen.engine), GFP_KERNEL);
        }
        Ok(route)
    }

    /// Releases the active route owned by `port`, returning the freed `ActiveRoute`.
    pub(crate) fn release_route(&self, port: PortId) -> Option<ActiveRoute> {
        let mut inner = self.inner.lock();
        let idx = inner.active.iter().position(|r| r.port == port)?;
        Some(inner.active.swap_remove(idx))
    }

    /// Looks up the engine currently routed to `port`, if any.
    pub(crate) fn engine_for_port(&self, port: PortId) -> Option<EngineId> {
        let inner = self.inner.lock();
        inner
            .active
            .iter()
            .find(|r| r.port == port)
            .map(|r| r.engine)
    }

    /// Looks up the port currently driven by `engine`, if any.
    pub(crate) fn port_for_engine(&self, engine: EngineId) -> Option<PortId> {
        let inner = self.inner.lock();
        inner
            .active
            .iter()
            .find(|r| r.engine == engine)
            .map(|r| r.port)
    }
}
