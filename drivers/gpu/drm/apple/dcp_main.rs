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

/// Top-level `appledrm` kernel module registering the Layer-1 engine, Layer-2
/// output port, and Layer-3 display-subsystem platform drivers.
#[pin_data(PinnedDrop)]
pub struct AppleDrmModule {
    #[pin]
    engine_drv: driver::Registration<platform::Adapter<DcpEngineDriver>>,
    #[pin]
    port_drv: driver::Registration<platform::Adapter<DisplayPortDriver>>,
    #[pin]
    fabric_drv: driver::Registration<platform::Adapter<DisplayFabricDriver>>,
}

impl kernel::InPlaceModule for AppleDrmModule {
    fn init(module: &'static ThisModule) -> impl PinInit<Self, Error> {
        let init_res = coordinator::init_fabric();
        #[cfg(CONFIG_DRM_APPLE_AUDIO)]
        let audio_res = {
            // SAFETY: registers the `apple,dpaudio` platform driver once during module init.
            let rc = unsafe { shim::appledrm_audio_register() };
            kernel::error::to_result(rc)
        };
        try_pin_init!(Self {
            engine_drv <- {
                init_res?;
                #[cfg(CONFIG_DRM_APPLE_AUDIO)]
                audio_res?;
                driver::Registration::new(c_str!("apple-dcp-engine"), module)
            },
            port_drv <- driver::Registration::new(c_str!("apple-display-port"), module),
            fabric_drv <- driver::Registration::new(c_str!("apple-display-subsystem"), module),
        })
    }
}

#[pinned_drop]
impl PinnedDrop for AppleDrmModule {
    fn drop(self: Pin<&mut Self>) {
        #[cfg(CONFIG_DRM_APPLE_AUDIO)]
        // SAFETY: unregisters the `apple,dpaudio` platform driver on module exit.
        unsafe {
            shim::appledrm_audio_unregister();
        }
        coordinator::exit_fabric();
    }
}

module! {
    type: AppleDrmModule,
    name: "appledrm",
    authors: ["The Gravity Linux Contributors"],
    description: "Apple Silicon Rust DCP DRM display driver (M4+ / M5+)",
    license: "GPL",
}
