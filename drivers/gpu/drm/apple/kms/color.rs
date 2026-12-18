// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Display color pipeline: 3x3 CTM conversion (`set_matrix`), SDR/HDR10/EDR
//! color-mode selection, and future `drm_colorop` pipeline plumbing.

use crate::config::HdrCaps;
use crate::engine::os_parser::ParsedColorMode;
use crate::hw::wire_common::SetMatrixReq;
use crate::wire::{Le32, Le64};

/// Target output color intent derived from DRM connector properties & HDR metadata.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum ColorIntent {
    /// Standard sRGB / SDR output.
    Sdr,
    /// HDR10 PQ (SMPTE ST 2084) + BT.2020 output.
    Hdr10Pq,
}

/// Converts a DRM 3x3 CTM (`s31.32` sign-magnitude `u64` entries) into the
/// signed 32.32 fixed-point `SetMatrixReq` expected by `IOMFB::set_matrix`.
pub fn build_ctm_matrix_req(drm_ctm: Option<&[u64; 9]>) -> SetMatrixReq {
    let mut req = SetMatrixReq::default();
    req.location = Le32::new(0);
    match drm_ctm {
        Some(entries) => {
            req.matrix_null = 0;
            for i in 0..9 {
                let raw = entries[i];
                let mag = (raw & !(1u64 << 63)) as i64;
                let signed = if (raw & (1u64 << 63)) != 0 {
                    -mag
                } else {
                    mag
                };
                req.matrix[i] = Le64::new(signed as u64);
            }
        }
        None => {
            // Identity matrix in 32.32 fixed-point (`1 << 32`).
            req.matrix_null = 0;
            let one = 1u64 << 32;
            req.matrix[0] = Le64::new(one);
            req.matrix[4] = Le64::new(one);
            req.matrix[8] = Le64::new(one);
        }
    }
    req
}

/// Selects the highest-scoring firmware color mode matching `intent` and `caps`.
///
/// Also returns an optional SDR bootstrap color mode ID for two-step 26.6
/// modesets when transitioning directly into HDR10.
pub fn select_color_mode(
    caps: &HdrCaps,
    modes: &[ParsedColorMode],
    intent: ColorIntent,
) -> Option<(u32, Option<u32>)> {
    let want_hdr = intent == ColorIntent::Hdr10Pq && caps.supports_hdr10;

    let mut best_sdr: Option<&ParsedColorMode> = None;
    let mut best_hdr: Option<&ParsedColorMode> = None;

    for cm in modes {
        if cm.is_virtual {
            continue;
        }
        // Apple ColorMode encoding: EOTF 2 / DynamicRange 1..=2 denotes PQ HDR10;
        // EOTF 0 / DynamicRange 0 denotes SDR.
        let is_hdr = cm.eotf == 2 || cm.dynamic_range >= 1;
        if is_hdr {
            if best_hdr.map_or(true, |cur| cm.score > cur.score) {
                best_hdr = Some(cm);
            }
        } else if best_sdr.map_or(true, |cur| cm.score > cur.score) {
            best_sdr = Some(cm);
        }
    }

    if want_hdr {
        if let Some(hdr) = best_hdr {
            return Some((hdr.id, best_sdr.map(|s| s.id)));
        }
    }
    best_sdr
        .or(best_hdr)
        .or_else(|| modes.first())
        .map(|m| (m.id, None))
}
