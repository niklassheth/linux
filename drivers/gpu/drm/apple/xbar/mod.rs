// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Layer 3: Display crossbar (`dpxbar`) topology & exclusive route allocator.
//!
//! Tracks which floating [`EngineId`]s can reach which physical [`PortId`]s
//! (directly populating DRM `encoder.possible_crtcs`) and guarantees that no
//! two ports ever select the same crossbar UFP or mux control simultaneously.

use kernel::prelude::*;
use kernel::sync::{Arc, Mutex};

use crate::port::PortId;

/// Unique identifier for a registered Layer-1 `DcpEngine`.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug)]
pub struct EngineId(pub u32);

/// One valid crossbar route connecting `engine` to `port`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct XbarEdge {
    /// Source display engine.
    pub engine: EngineId,
    /// Destination physical output port.
    pub port: PortId,
    /// Upstream-facing port (UFP) index on the crossbar (`mux-index`).
    pub ufp_index: u32,
}

/// Active programmed route held while a port is connected to an engine.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct ActiveRoute {
    /// Claimed display engine.
    pub engine: EngineId,
    /// Connected physical output port.
    pub port: PortId,
    /// Selected crossbar UFP mux index.
    pub ufp_index: u32,
}

struct XbarInner {
    edges: KVec<XbarEdge>,
    active: KVec<ActiveRoute>,
}

/// Thread-safe display crossbar routing table.
#[pin_data]
pub struct DisplayXbar {
    #[pin]
    inner: Mutex<XbarInner>,
}

impl DisplayXbar {
    /// Creates an empty crossbar router.
    pub fn new() -> Result<Arc<Self>> {
        let inner = XbarInner {
            edges: KVec::new(),
            active: KVec::new(),
        };
        Arc::pin_init(
            try_pin_init!(Self {
                inner <- kernel::new_mutex!(inner, "dcp_xbar"),
            }),
            GFP_KERNEL,
        )
    }

    /// Registers a hardware-reachable `(engine, port, ufp_index)` crossbar edge.
    pub fn add_edge(&self, edge: XbarEdge) -> Result<()> {
        let mut inner = self.inner.lock();
        if !inner.edges.iter().any(|e| *e == edge) {
            inner.edges.push(edge, GFP_KERNEL)?;
        }
        Ok(())
    }

    /// Returns a bitmask of `EngineId`s that can drive `port` (for DRM `possible_crtcs`).
    pub fn possible_engines_mask(&self, port: PortId) -> u32 {
        let inner = self.inner.lock();
        let mut mask = 0u32;
        for edge in inner.edges.iter() {
            if edge.port == port && edge.engine.0 < 32 {
                mask |= 1u32 << edge.engine.0;
            }
        }
        mask
    }

    /// Claims an idle reachable engine for `port` (preferring `preferred` if free
    /// and reachable, e.g. the iBoot-lit engine for flicker-free handoff).
    pub fn claim_route(&self, port: PortId, preferred: Option<EngineId>) -> Result<ActiveRoute> {
        let mut inner = self.inner.lock();

        if let Some(existing) = inner.active.iter().find(|r| r.port == port) {
            return Ok(*existing);
        }

        // First try the preferred engine (e.g. iBoot active engine).
        if let Some(pref) = preferred {
            if let Some(edge) = inner
                .edges
                .iter()
                .find(|e| e.port == port && e.engine == pref)
                .copied()
            {
                if !inner.active.iter().any(|r| r.engine == edge.engine) {
                    let route = ActiveRoute {
                        engine: edge.engine,
                        port,
                        ufp_index: edge.ufp_index,
                    };
                    inner.active.push(route, GFP_KERNEL)?;
                    return Ok(route);
                }
            }
        }

        // Otherwise pick the first idle reachable engine.
        let chosen = inner
            .edges
            .iter()
            .find(|e| e.port == port && !inner.active.iter().any(|r| r.engine == e.engine))
            .copied()
            .ok_or(EBUSY)?;

        let route = ActiveRoute {
            engine: chosen.engine,
            port,
            ufp_index: chosen.ufp_index,
        };
        inner.active.push(route, GFP_KERNEL)?;
        Ok(route)
    }

    /// Releases the active route owned by `port`, returning the freed `ActiveRoute`.
    pub fn release_route(&self, port: PortId) -> Option<ActiveRoute> {
        let mut inner = self.inner.lock();
        let idx = inner.active.iter().position(|r| r.port == port)?;
        Some(inner.active.swap_remove(idx))
    }

    /// Looks up the engine currently routed to `port`, if any.
    pub fn engine_for_port(&self, port: PortId) -> Option<EngineId> {
        let inner = self.inner.lock();
        inner
            .active
            .iter()
            .find(|r| r.port == port)
            .map(|r| r.engine)
    }

    /// Looks up the port currently driven by `engine`, if any.
    pub fn port_for_engine(&self, engine: EngineId) -> Option<PortId> {
        let inner = self.inner.lock();
        inner
            .active
            .iter()
            .find(|r| r.engine == engine)
            .map(|r| r.port)
    }
}
