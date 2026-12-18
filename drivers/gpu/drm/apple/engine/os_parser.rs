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
pub const DCP_PARSE_HEADER: u32 = 0xd3;

/// Maximum nesting depth accepted from untrusted firmware blobs.
const MAX_PARSE_DEPTH: u8 = 16;

/// Tag types in DCP's binary serializer (`bits 28..24`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u8)]
pub enum TagType {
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
pub struct ParseTag {
    pub size: usize,
    pub ty: TagType,
    pub last: bool,
}

/// Zero-copy cursor over an immutable firmware serialized byte slice.
pub struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    /// Initializes a cursor after validating the `0xd3` 32-bit header word.
    pub fn new(buf: &'a [u8]) -> Result<Self> {
        let mut c = Self { buf, pos: 0 };
        let hdr = c.read_u32()?;
        if hdr != DCP_PARSE_HEADER {
            return Err(EINVAL);
        }
        Ok(c)
    }

    /// Reads `n` raw bytes without advancing past `self.buf.len()`.
    pub fn read_bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or(EINVAL)?;
        if end > self.buf.len() {
            return Err(EINVAL);
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    /// Reads a little-endian `u32`.
    pub fn read_u32(&mut self) -> Result<u32> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Aligns cursor up to a 4-byte boundary and reads the next [`ParseTag`].
    pub fn read_tag(&mut self) -> Result<ParseTag> {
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
        let last = (word >> 31) != 0;
        Ok(ParseTag { size, ty, last })
    }

    /// Reads a tag and validates its expected [`TagType`].
    pub fn read_tag_of(&mut self, expected: TagType) -> Result<ParseTag> {
        let tag = self.read_tag()?;
        if tag.ty != expected {
            return Err(EINVAL);
        }
        Ok(tag)
    }

    /// Reads a UTF-8 string value, trimming any trailing NUL byte.
    pub fn read_string(&mut self) -> Result<&'a str> {
        let tag = self.read_tag_of(TagType::String)?;
        let bytes = self.read_bytes(tag.size)?;
        let trimmed = match bytes.iter().position(|&b| b == 0) {
            Some(i) => &bytes[..i],
            None => bytes,
        };
        core::str::from_utf8(trimmed).map_err(|_| EINVAL)
    }

    /// Reads a signed 64-bit integer value.
    pub fn read_i64(&mut self) -> Result<i64> {
        let _ = self.read_tag_of(TagType::Int64)?;
        let b = self.read_bytes(8)?;
        Ok(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    /// Reads a boolean value (stored in tag `size != 0`, zero payload bytes).
    pub fn read_bool(&mut self) -> Result<bool> {
        let tag = self.read_tag_of(TagType::Bool)?;
        Ok(tag.size != 0)
    }

    /// Reads a raw byte blob.
    pub fn read_blob(&mut self) -> Result<&'a [u8]> {
        let tag = self.read_tag_of(TagType::Blob)?;
        self.read_bytes(tag.size)
    }

    /// Skips one arbitrary serialized object (bounded by [`MAX_PARSE_DEPTH`]).
    pub fn skip(&mut self) -> Result<()> {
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
pub struct Dimension {
    pub active: u32,
    pub total: u32,
    pub front_porch: u32,
    pub sync_width: u32,
    pub precise_sync_rate: i64,
}

/// One firmware-advertised color mode inside `ColorElements` / `TimingElements`.
#[derive(Copy, Clone, Default, Debug)]
pub struct ParsedColorMode {
    pub id: u32,
    pub colorimetry: u32,
    pub depth: u32,
    pub dynamic_range: u32,
    pub eotf: u32,
    pub pixel_encoding: u32,
    pub score: i64,
    pub is_virtual: bool,
}

/// One firmware-advertised timing mode inside `TimingElements`.
#[derive(Default, Debug)]
pub struct ParsedTimingMode {
    pub id: u32,
    pub h: Dimension,
    pub v: Dimension,
    pub min_vrr: u32,
    pub max_vrr: u32,
    pub is_preferred: bool,
    pub is_virtual: bool,
    pub score: i64,
    pub color_modes: KVec<ParsedColorMode>,
}

impl ParsedTimingMode {
    /// Fallibly clones this parsed timing mode using `GFP_KERNEL`.
    pub fn try_clone(&self) -> Result<Self> {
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
    pub fn is_vrr(&self) -> bool {
        self.min_vrr > 0 && self.max_vrr > self.min_vrr
    }

    /// Computes vertical refresh rate in Hz (rounded) from `v.precise_sync_rate` (16.16 fixed).
    pub fn vrefresh_hz(&self) -> u32 {
        if self.v.precise_sync_rate <= 0 {
            return 60;
        }
        (((self.v.precise_sync_rate as u64) + 0x8000) >> 16) as u32
    }

    /// Computes DRM pixel clock in kHz from `h.total * v.total * v.precise_sync_rate / 2^16 / 1000`.
    pub fn clock_khz(&self) -> u32 {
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
pub struct ParsedDisplayAttrs {
    pub width_mm: u32,
    pub height_mm: u32,
    pub max_nits: u32,
    pub min_nits: u32,
}

/// Parsed AFK/EPIC announcement metadata (`EPICName` + `EPICUnit`).
#[derive(Clone, Debug)]
pub struct ParsedEpicAnnounce {
    pub name: [u8; 64],
    pub name_len: usize,
    pub unit: i64,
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

impl ParsedEpicAnnounce {
    /// Returns the parsed `EPICName` as a `&str`.
    pub fn name_str(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len]).unwrap_or("")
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
pub fn parse_timing_elements(blob: &[u8]) -> Result<KVec<ParsedTimingMode>> {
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
pub fn parse_color_elements(blob: &[u8]) -> Result<KVec<ParsedColorMode>> {
    let mut c = Cursor::new(blob)?;
    parse_color_modes_array(&mut c)
}

/// Parses `DisplayAttributes` dictionary for physical dimensions and luminance range.
pub fn parse_display_attributes(blob: &[u8]) -> Result<ParsedDisplayAttrs> {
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
pub fn parse_epic_announce(blob: &[u8]) -> Result<ParsedEpicAnnounce> {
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

/// Parses a `powerlog-service` dictionary for actual display brightness in millinits.
pub fn parse_powerlog_mnits(blob: &[u8]) -> Result<u32> {
    let mut c = Cursor::new(blob)?;
    let dict = c.read_tag_of(TagType::Dictionary)?;
    let mut mnits: Option<u32> = None;
    for _ in 0..dict.size {
        let key = c.read_string()?;
        if key == "mNits" {
            let v = c.read_i64()?;
            if v >= 0 {
                mnits = Some(v.clamp(0, u32::MAX as i64) as u32);
            }
        } else {
            c.skip()?;
        }
    }
    mnits.ok_or(ENOENT)
}
