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
/// Matches Apple IOMFB `ColorMode` wire enums (`EOTF`: 0=SDR, 2=ST2084 PQ;
/// `PixelEncoding`: 0=RGB, 1=YCbCr420, 2=YCbCr444, 3=YCbCr422; `DynamicRange`:
/// 0=Full, 1=Limited). Strongly prefers SDR RGB (<=10 bpc) over YCbCr444 over
/// fallback SDR, and returns any virtual bootstrap color mode when present.
pub fn select_color_mode(
    caps: &HdrCaps,
    modes: &[ParsedColorMode],
    intent: ColorIntent,
) -> Option<(u32, Option<u32>)> {
    const EOTF_SDR_GAMMA: u32 = 0;
    const EOTF_ST_2084_PQ: u32 = 2;
    const FMT_RGB: u32 = 0;
    const FMT_YCBCR444: u32 = 2;

    let want_hdr = intent == ColorIntent::Hdr10Pq && caps.supports_hdr10;

    let mut bootstrap: Option<&ParsedColorMode> = None;
    let mut best_sdr_rgb: Option<&ParsedColorMode> = None;
    let mut best_sdr_444: Option<&ParsedColorMode> = None;
    let mut best_sdr: Option<&ParsedColorMode> = None;
    let mut best_hdr_rgb: Option<&ParsedColorMode> = None;
    let mut best_hdr: Option<&ParsedColorMode> = None;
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
        } else if cm.eotf == EOTF_ST_2084_PQ {
            if cm.pixel_encoding == FMT_RGB && cm.depth <= 10 {
                if best_hdr_rgb.map_or(true, |cur| cm.score > cur.score) {
                    best_hdr_rgb = Some(cm);
                }
            }
            if best_hdr.map_or(true, |cur| cm.score > cur.score) {
                best_hdr = Some(cm);
            }
        }
    }

    let boot_id = bootstrap.map(|b| b.id);
    let chosen_sdr = best_sdr_rgb.or(best_sdr_444).or(best_sdr);
    if want_hdr {
        if let Some(hdr) = best_hdr_rgb.or(best_hdr) {
            return Some((hdr.id, chosen_sdr.map(|s| s.id).or(boot_id)));
        }
    }
    chosen_sdr
        .or(best_any)
        .or_else(|| modes.first())
        .map(|m| (m.id, boot_id))
}
