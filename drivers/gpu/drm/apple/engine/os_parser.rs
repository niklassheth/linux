// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Safe zero-copy Rust parser for Apple DCP's `0xd3` binary serialized
//! property blobs (`TimingElements`, `ColorElements`, `DisplayAttributes`,
//! `EPICName`/`EPICUnit` announcements, and `powerlog` mNits telemetry).
//!
//! Replaces the 1,093-line C `parser.c` with strict bounds checks and
//! recursion-depth guards against untrusted firmware blobs.

use kernel::prelude::*;

/// Magic header word at the start of every DCP serialized property blob.
pub(crate) const DCP_PARSE_HEADER: u32 = 0xd3;

/// Maximum nesting depth accepted from untrusted firmware blobs.
const MAX_PARSE_DEPTH: u8 = 16;

/// Tag types in DCP's binary serializer (`bits 28..24`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u8)]
pub(crate) enum TagType {
    Dictionary = 1,
    Array = 2,
    Int64 = 4,
    String = 9,
    Blob = 10,
    Bool = 11,
}

impl TagType {
    fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::Dictionary),
            2 => Ok(Self::Array),
            4 => Ok(Self::Int64),
            9 => Ok(Self::String),
            10 => Ok(Self::Blob),
            11 => Ok(Self::Bool),
            _ => Err(EINVAL),
        }
    }
}

/// Decoded 32-bit DCP serializer tag.
#[derive(Copy, Clone, Debug)]
pub(crate) struct ParseTag {
    pub(crate) size: usize,
    pub(crate) ty: TagType,
}

/// Zero-copy cursor over an immutable firmware serialized byte slice.
pub(crate) struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    /// Initializes a cursor after validating the `0xd3` 32-bit header word.
    pub(crate) fn new(buf: &'a [u8]) -> Result<Self> {
        let mut c = Self { buf, pos: 0 };
        let hdr = c.read_u32()?;
        if hdr != DCP_PARSE_HEADER {
            return Err(EINVAL);
        }
        Ok(c)
    }

    /// Reads `n` raw bytes without advancing past `self.buf.len()`.
    pub(crate) fn read_bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or(EINVAL)?;
        if end > self.buf.len() {
            return Err(EINVAL);
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    /// Reads a little-endian `u32`.
    pub(crate) fn read_u32(&mut self) -> Result<u32> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Aligns cursor up to a 4-byte boundary and reads the next [`ParseTag`].
    pub(crate) fn read_tag(&mut self) -> Result<ParseTag> {
        let aligned = (self.pos + 3) & !3;
        if aligned > self.buf.len() {
            return Err(EINVAL);
        }
        self.pos = aligned;
        let word = self.read_u32()?;
        let padding = (word >> 29) & 0x3;
        if padding != 0 {
            return Err(EINVAL);
        }
        let size = (word & 0x00ff_ffff) as usize;
        let ty = TagType::from_u8(((word >> 24) & 0x1f) as u8)?;
        Ok(ParseTag { size, ty })
    }

    /// Reads a tag and validates its expected [`TagType`].
    pub(crate) fn read_tag_of(&mut self, expected: TagType) -> Result<ParseTag> {
        let tag = self.read_tag()?;
        if tag.ty != expected {
            return Err(EINVAL);
        }
        Ok(tag)
    }

    /// Reads a UTF-8 string value, trimming any trailing NUL byte.
    pub(crate) fn read_string(&mut self) -> Result<&'a str> {
        let tag = self.read_tag_of(TagType::String)?;
        let bytes = self.read_bytes(tag.size)?;
        let trimmed = match bytes.iter().position(|&b| b == 0) {
            Some(i) => &bytes[..i],
            None => bytes,
        };
        core::str::from_utf8(trimmed).map_err(|_| EINVAL)
    }

    /// Reads a signed 64-bit integer value.
    pub(crate) fn read_i64(&mut self) -> Result<i64> {
        let _ = self.read_tag_of(TagType::Int64)?;
        let b = self.read_bytes(8)?;
        Ok(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    /// Reads a boolean value (stored in tag `size != 0`, zero payload bytes).
    pub(crate) fn read_bool(&mut self) -> Result<bool> {
        let tag = self.read_tag_of(TagType::Bool)?;
        Ok(tag.size != 0)
    }

    /// Skips one arbitrary serialized object (bounded by [`MAX_PARSE_DEPTH`]).
    pub(crate) fn skip(&mut self) -> Result<()> {
        self.skip_depth(0)
    }

    fn skip_depth(&mut self, depth: u8) -> Result<()> {
        if depth >= MAX_PARSE_DEPTH {
            return Err(EINVAL);
        }
        let tag = self.read_tag()?;
        match tag.ty {
            TagType::Dictionary => {
                for _ in 0..tag.size {
                    self.skip_depth(depth + 1)?;
                    self.skip_depth(depth + 1)?;
                }
                Ok(())
            }
            TagType::Array => {
                for _ in 0..tag.size {
                    self.skip_depth(depth + 1)?;
                }
                Ok(())
            }
            TagType::Int64 => {
                let _ = self.read_bytes(8)?;
                Ok(())
            }
            TagType::String | TagType::Blob => {
                let _ = self.read_bytes(tag.size)?;
                Ok(())
            }
            TagType::Bool => Ok(()),
        }
    }
}

/// Parsed horizontal or vertical video timing dimension.
#[derive(Copy, Clone, Default, Debug)]
pub(crate) struct Dimension {
    pub(crate) active: u32,
    pub(crate) total: u32,
    pub(crate) front_porch: u32,
    pub(crate) sync_width: u32,
    pub(crate) precise_sync_rate: i64,
}

/// One firmware-advertised color mode inside `ColorElements` / `TimingElements`.
#[derive(Copy, Clone, Default, Debug)]
pub(crate) struct ParsedColorMode {
    pub(crate) id: u32,
    pub(crate) colorimetry: u32,
    pub(crate) depth: u32,
    pub(crate) dynamic_range: u32,
    pub(crate) eotf: u32,
    pub(crate) pixel_encoding: u32,
    pub(crate) score: i64,
    pub(crate) is_virtual: bool,
}

/// One firmware-advertised timing mode inside `TimingElements`.
#[derive(Default, Debug)]
pub(crate) struct ParsedTimingMode {
    pub(crate) id: u32,
    pub(crate) h: Dimension,
    pub(crate) v: Dimension,
    pub(crate) min_vrr: u32,
    pub(crate) max_vrr: u32,
    pub(crate) is_preferred: bool,
    pub(crate) is_virtual: bool,
    pub(crate) score: i64,
    pub(crate) color_modes: KVec<ParsedColorMode>,
}

impl ParsedTimingMode {
    /// Fallibly clones this parsed timing mode using `GFP_KERNEL`.
    pub(crate) fn try_clone(&self) -> Result<Self> {
        let mut color_modes = KVec::with_capacity(self.color_modes.len(), GFP_KERNEL)?;
        for &c in self.color_modes.iter() {
            color_modes.push(c, GFP_KERNEL)?;
        }
        Ok(Self {
            id: self.id,
            h: self.h,
            v: self.v,
            min_vrr: self.min_vrr,
            max_vrr: self.max_vrr,
            is_preferred: self.is_preferred,
            is_virtual: self.is_virtual,
            score: self.score,
            color_modes,
        })
    }
    /// Returns true if this mode supports Variable Refresh Rate.
    #[inline]
    pub(crate) fn is_vrr(&self) -> bool {
        self.min_vrr > 0 && self.max_vrr > self.min_vrr
    }

    /// Computes vertical refresh rate in Hz (rounded) from `v.precise_sync_rate` (16.16 fixed).
    pub(crate) fn vrefresh_hz(&self) -> u32 {
        if self.v.precise_sync_rate <= 0 {
            return 60;
        }
        (((self.v.precise_sync_rate as u64) + 0x8000) >> 16) as u32
    }

    /// Computes DRM pixel clock in kHz from `h.total * v.total * v.precise_sync_rate / 2^16 / 1000`.
    pub(crate) fn clock_khz(&self) -> u32 {
        let pixels = (self.h.total as u64).saturating_mul(self.v.total as u64);
        let rate = if self.v.precise_sync_rate > 0 {
            self.v.precise_sync_rate as u64
        } else {
            60u64 << 16
        };
        let hz = (pixels.saturating_mul(rate)) >> 16;
        (hz / 1000) as u32
    }
}

/// Parsed physical display attributes from `DisplayAttributes`.
#[derive(Copy, Clone, Default, Debug)]
pub(crate) struct ParsedDisplayAttrs {
    pub(crate) width_mm: u32,
    pub(crate) height_mm: u32,
    pub(crate) max_nits: u32,
    pub(crate) min_nits: u32,
}

/// Parsed AFK/EPIC announcement metadata (`EPICName` + `EPICUnit`).
#[derive(Clone, Debug)]
pub(crate) struct ParsedEpicAnnounce {
    pub(crate) name: [u8; 64],
    pub(crate) name_len: usize,
    pub(crate) unit: i64,
}

impl Default for ParsedEpicAnnounce {
    fn default() -> Self {
        Self {
            name: [0; 64],
            name_len: 0,
            unit: 0,
        }
    }
}

fn parse_dimension(c: &mut Cursor<'_>) -> Result<Dimension> {
    let tag = c.read_tag_of(TagType::Dictionary)?;
    let mut dim = Dimension::default();
    for _ in 0..tag.size {
        let key = c.read_string()?;
        match key {
            "Active" => dim.active = c.read_i64()?.clamp(0, u32::MAX as i64) as u32,
            "Total" => dim.total = c.read_i64()?.clamp(0, u32::MAX as i64) as u32,
            "FrontPorch" => dim.front_porch = c.read_i64()?.clamp(0, u32::MAX as i64) as u32,
            "SyncWidth" => dim.sync_width = c.read_i64()?.clamp(0, u32::MAX as i64) as u32,
            "PreciseSyncRate" => dim.precise_sync_rate = c.read_i64()?,
            _ => c.skip()?,
        }
    }
    Ok(dim)
}

fn parse_color_modes_array(c: &mut Cursor<'_>) -> Result<KVec<ParsedColorMode>> {
    let arr = c.read_tag_of(TagType::Array)?;
    let mut out = KVec::new();
    for _ in 0..arr.size {
        let dict = c.read_tag_of(TagType::Dictionary)?;
        let mut cm = ParsedColorMode::default();
        for _ in 0..dict.size {
            let key = c.read_string()?;
            match key {
                "ID" => cm.id = c.read_i64()?.clamp(0, u32::MAX as i64) as u32,
                "Colorimetry" => cm.colorimetry = c.read_i64()?.clamp(0, u32::MAX as i64) as u32,
                "Depth" => cm.depth = c.read_i64()?.clamp(0, u32::MAX as i64) as u32,
                "DynamicRange" => cm.dynamic_range = c.read_i64()?.clamp(0, u32::MAX as i64) as u32,
                "EOTF" => cm.eotf = c.read_i64()?.clamp(0, u32::MAX as i64) as u32,
                "PixelEncoding" => cm.pixel_encoding = c.read_i64()?.clamp(0, u32::MAX as i64) as u32,
                "Score" => cm.score = c.read_i64()?,
                "IsVirtual" => cm.is_virtual = c.read_bool()?,
                _ => c.skip()?,
            }
        }
        out.push(cm, GFP_KERNEL)?;
    }
    Ok(out)
}

/// Parses a `TimingElements` binary serialized array into typed timing modes.
pub(crate) fn parse_timing_elements(blob: &[u8]) -> Result<KVec<ParsedTimingMode>> {
    let mut c = Cursor::new(blob)?;
    let arr = c.read_tag_of(TagType::Array)?;
    let mut modes = KVec::new();
    for _ in 0..arr.size {
        let dict = c.read_tag_of(TagType::Dictionary)?;
        let mut m = ParsedTimingMode::default();
        for _ in 0..dict.size {
            let key = c.read_string()?;
            match key {
                "ID" => m.id = c.read_i64()?.clamp(0, u32::MAX as i64) as u32,
                "HorizontalAttributes" => m.h = parse_dimension(&mut c)?,
                "VerticalAttributes" => m.v = parse_dimension(&mut c)?,
                "MinimumVariableRefreshRate" => {
                    m.min_vrr = c.read_i64()?.clamp(0, u32::MAX as i64) as u32;
                }
                "MaximumVariableRefreshRate" => {
                    m.max_vrr = c.read_i64()?.clamp(0, u32::MAX as i64) as u32;
                }
                "IsPreferred" => m.is_preferred = c.read_bool()?,
                "IsVirtual" => m.is_virtual = c.read_bool()?,
                "Score" => m.score = c.read_i64()?,
                "ColorModes" => m.color_modes = parse_color_modes_array(&mut c)?,
                _ => c.skip()?,
            }
        }
        if m.h.active > 0 && m.v.active > 0 && !m.is_virtual {
            modes.push(m, GFP_KERNEL)?;
        }
    }
    Ok(modes)
}

/// Parses a standalone `ColorElements` serialized array.
pub(crate) fn parse_color_elements(blob: &[u8]) -> Result<KVec<ParsedColorMode>> {
    let mut c = Cursor::new(blob)?;
    parse_color_modes_array(&mut c)
}

/// Parses `DisplayAttributes` dictionary for physical dimensions and luminance range.
pub(crate) fn parse_display_attributes(blob: &[u8]) -> Result<ParsedDisplayAttrs> {
    let mut c = Cursor::new(blob)?;
    let dict = c.read_tag_of(TagType::Dictionary)?;
    let mut attrs = ParsedDisplayAttrs::default();
    for _ in 0..dict.size {
        let key = c.read_string()?;
        match key {
            "MaxHorizontalImageSize" => {
                attrs.width_mm = (c.read_i64()?.clamp(0, 100_000) as u32).saturating_mul(10);
            }
            "MaxVerticalImageSize" => {
                attrs.height_mm = (c.read_i64()?.clamp(0, 100_000) as u32).saturating_mul(10);
            }
            "MaxLuminance" | "MaxNits" => {
                attrs.max_nits = c.read_i64()?.clamp(0, 10_000) as u32;
            }
            "MinLuminance" | "MinNits" => {
                attrs.min_nits = c.read_i64()?.clamp(0, 10_000) as u32;
            }
            _ => c.skip()?,
        }
    }
    Ok(attrs)
}

/// Parses an AFK/EPIC service announcement dictionary (`EPICName` / `EPICUnit`).
pub(crate) fn parse_epic_announce(blob: &[u8]) -> Result<ParsedEpicAnnounce> {
    let mut c = Cursor::new(blob)?;
    let dict = c.read_tag_of(TagType::Dictionary)?;
    let mut out = ParsedEpicAnnounce::default();
    for _ in 0..dict.size {
        let key = c.read_string()?;
        match key {
            "EPICName" => {
                let s = c.read_string()?;
                let n = core::cmp::min(s.len(), out.name.len());
                out.name[..n].copy_from_slice(&s.as_bytes()[..n]);
                out.name_len = n;
            }
            "EPICUnit" => {
                out.unit = c.read_i64()?;
            }
            _ => c.skip()?,
        }
    }
    if out.name_len == 0 {
        return Err(ENOENT);
    }
    Ok(out)
}
