// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Rust-owned Apple Silicon Display Co-Processor (DCP) DRM driver (`appledrm`).
//!
//! Architecture:
//! - `config`: Declarative per-SoC `ChipConfig` tables (M4 / M4 Pro / M4 Max / M5 / M5 Pro OLED).
//! - `transport`: Rust AFK/EPIC ringbuffer, DPTX, DPAV, AV audio, and System endpoints.
//! - `engine`: Layer-1 self-contained `DcpEngine` platform driver + IOMFB RPC + `0xd3` parser.
//! - `port`: Layer-2 physical output ports (`FixedHdmi`, `TypecDp`, `EdpPanel` / OLED).
//! - `xbar` + `coordinator`: Layer-3 `DisplayXbar` route allocator & `DisplayFabric` pool.
//! - `kms` + `shim`: Multi-plane (`1..=4`) atomic KMS, 24 MHz hw-timestamp vblank, and
//!   headless-safe DRM card registration.

#![recursion_limit = "2048"]

mod common;
mod config;
mod coordinator;
mod engine;
mod hw;
mod iface;
mod iomfb_rpc;
mod kms;
mod port;
mod shim;
mod transport;
mod wire;
mod xbar;

use kernel::{c_str, driver, platform, prelude::*};

use crate::coordinator::{DisplayFabricDriver, DisplayPortDriver};
use crate::engine::DcpEngineDriver;

/// RAII guard for the global [`coordinator`] fabric singleton.
struct FabricRegistration;

impl FabricRegistration {
    fn new() -> Result<Self> {
        coordinator::init_fabric()?;
        Ok(Self)
    }
}

impl Drop for FabricRegistration {
    fn drop(&mut self) {
        coordinator::exit_fabric();
    }
}

/// RAII guard for the optional `apple,dpaudio` platform driver.
#[cfg(CONFIG_DRM_APPLE_AUDIO)]
struct AudioRegistration;

#[cfg(CONFIG_DRM_APPLE_AUDIO)]
impl AudioRegistration {
    fn new() -> Result<Self> {
        // SAFETY: registers the `apple,dpaudio` platform driver once during module init.
        let rc = unsafe { shim::appledrm_audio_register() };
        kernel::error::to_result(rc)?;
        Ok(Self)
    }
}

#[cfg(CONFIG_DRM_APPLE_AUDIO)]
impl Drop for AudioRegistration {
    fn drop(&mut self) {
        // SAFETY: unregisters the `apple,dpaudio` platform driver on module exit.
        unsafe {
            shim::appledrm_audio_unregister();
        }
    }
}

/// Top-level `appledrm` kernel module registering the Layer-1 engine, Layer-2
/// output port, and Layer-3 display-subsystem platform drivers.
///
/// Field declaration order defines teardown (drop) order:
/// 1. `fabric_drv`, `port_drv`, `engine_drv` unbind all platform devices first.
/// 2. `audio_reg` unregisters the audio platform driver.
/// 3. `fabric_reg` tears down the global fabric singleton and cancels delayed work.
#[pin_data]
pub struct AppleDrmModule {
    #[pin]
    fabric_drv: driver::Registration<platform::Adapter<DisplayFabricDriver>>,
    #[pin]
    port_drv: driver::Registration<platform::Adapter<DisplayPortDriver>>,
    #[pin]
    engine_drv: driver::Registration<platform::Adapter<DcpEngineDriver>>,
    #[cfg(CONFIG_DRM_APPLE_AUDIO)]
    _audio_reg: AudioRegistration,
    _fabric_reg: FabricRegistration,
}

impl kernel::InPlaceModule for AppleDrmModule {
    fn init(module: &'static ThisModule) -> impl PinInit<Self, Error> {
        // Initialize fabric & audio guards before registering any platform
        // driver so probes immediately see the live fabric. If any later
        // registration fails, `audio_res` and `fabric_res` are dropped
        // automatically; on module exit, fields drop in declaration order
        // (platform drivers -> audio -> fabric).
        let fabric_res = FabricRegistration::new();
        #[cfg(CONFIG_DRM_APPLE_AUDIO)]
        let audio_res = match &fabric_res {
            Ok(_) => AudioRegistration::new(),
            Err(e) => Err(*e),
        };
        try_pin_init!(Self {
            fabric_drv <- {
                if let Err(e) = &fabric_res {
                    return Err(*e);
                }
                #[cfg(CONFIG_DRM_APPLE_AUDIO)]
                if let Err(e) = &audio_res {
                    return Err(*e);
                }
                driver::Registration::new(c_str!("apple-display-subsystem"), module)
            },
            port_drv <- driver::Registration::new(c_str!("apple-display-port"), module),
            engine_drv <- driver::Registration::new(c_str!("apple-dcp-engine"), module),
            #[cfg(CONFIG_DRM_APPLE_AUDIO)]
            _audio_reg: audio_res?,
            _fabric_reg: fabric_res?,
        })
    }
}

module! {
    type: AppleDrmModule,
    name: "appledrm",
    authors: ["The Gravity Linux Contributors"],
    description: "Apple Silicon Rust DCP DRM display driver (M4+ / M5+)",
    license: "GPL",
}
