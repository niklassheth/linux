// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Display color pipeline: 3x3 CTM conversion (`set_matrix`) and SDR
//! color-mode selection.

use crate::engine::os_parser::ParsedColorMode;
use crate::hw::wire_common::SetMatrixReq;
use crate::wire::{Le32, Le64};

/// Converts a DRM 3x3 CTM (`s31.32` sign-magnitude `u64` entries) into the
/// signed 32.32 fixed-point `SetMatrixReq` expected by `IOMFB::set_matrix`.
pub(crate) fn build_ctm_matrix_req(drm_ctm: Option<&[u64; 9]>) -> SetMatrixReq {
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

/// Selects the highest-scoring firmware SDR color mode.
///
/// Matches Apple IOMFB `ColorMode` wire enums (`EOTF`: 0=SDR;
/// `PixelEncoding`: 0=RGB, 1=YCbCr420, 2=YCbCr444, 3=YCbCr422). Strongly prefers
/// SDR RGB (<=10 bpc) over YCbCr444 over fallback SDR, and returns any virtual
/// bootstrap color mode when present.
pub(crate) fn select_color_mode(modes: &[ParsedColorMode]) -> Option<(u32, Option<u32>)> {
    const EOTF_SDR_GAMMA: u32 = 0;
    const FMT_RGB: u32 = 0;
    const FMT_YCBCR444: u32 = 2;

    let mut bootstrap: Option<&ParsedColorMode> = None;
    let mut best_sdr_rgb: Option<&ParsedColorMode> = None;
    let mut best_sdr_444: Option<&ParsedColorMode> = None;
    let mut best_sdr: Option<&ParsedColorMode> = None;
    let mut best_any: Option<&ParsedColorMode> = None;

    for cm in modes {
        if cm.score < 0 {
            continue;
        }
        if cm.is_virtual {
            if bootstrap.map_or(true, |cur| cm.score > cur.score) {
                bootstrap = Some(cm);
            }
            continue;
        }
        if best_any.map_or(true, |cur| cm.score > cur.score) {
            best_any = Some(cm);
        }
        if cm.eotf == EOTF_SDR_GAMMA {
            if cm.pixel_encoding == FMT_RGB && cm.depth <= 10 {
                if best_sdr_rgb.map_or(true, |cur| cm.score > cur.score) {
                    best_sdr_rgb = Some(cm);
                }
            } else if cm.pixel_encoding == FMT_YCBCR444 && cm.depth <= 10 {
                if best_sdr_444.map_or(true, |cur| cm.score > cur.score) {
                    best_sdr_444 = Some(cm);
                }
            }
            if best_sdr.map_or(true, |cur| cm.score > cur.score) {
                best_sdr = Some(cm);
            }
        }
    }

    let boot_id = bootstrap.map(|b| b.id);
    best_sdr_rgb
        .or(best_sdr_444)
        .or(best_sdr)
        .or(best_any)
        .or_else(|| modes.first())
        .map(|m| (m.id, boot_id))
}
