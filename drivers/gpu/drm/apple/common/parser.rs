// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Zero-trust parsers for DCP compact OSObject dicts.

use crate::iface::RefreshIntervals;

/// Parses a firmware `IOMFBDisplayRefresh` compact OSObject dictionary
/// (`'d'` count followed by `'s'` key + `'n'` u64 entries), matching
/// `dcp_parse_refresh_intervals()` in `iomfb_v26_6.c` with strict bounds checks.
pub(crate) fn parse_refresh_intervals(data: &[u8]) -> Option<RefreshIntervals> {
    if data.len() < 5 || data[0] != b'd' {
        return None;
    }
    let count = u32::from_le_bytes([data[1], data[2], data[3], data[4]]) as usize;
    if count > data.len() / 14 {
        return None;
    }

    let mut pos = 5usize;
    let mut result = RefreshIntervals::default();

    for _ in 0..count {
        if data.len() - pos < 5 || data[pos] != b's' {
            return None;
        }
        pos += 1;
        let key_len =
            u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;

        if key_len >= data.len() - pos || data[pos + key_len] != 0 {
            return None;
        }
        let key = &data[pos..pos + key_len];
        pos += key_len + 1;

        if data.len() - pos < 9 || data[pos] != b'n' {
            return None;
        }
        pos += 1;
        let val = u64::from_le_bytes([
            data[pos],
            data[pos + 1],
            data[pos + 2],
            data[pos + 3],
            data[pos + 4],
            data[pos + 5],
            data[pos + 6],
            data[pos + 7],
        ]);
        pos += 8;

        match key {
            b"displayMinRefreshIntervalMachTime" => result.minimum = val,
            b"displayMaxRefreshIntervalMachTime" => result.maximum = val,
            b"displayRefreshStepMachTime" => result.step = val,
            _ => {}
        }
    }

    if !result.is_valid_vrr() {
        return None;
    }
    Some(result)
}
