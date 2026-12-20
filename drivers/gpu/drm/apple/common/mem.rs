// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Zero-trust DCP memory descriptor table and display-register allowlist.
//!
//! Firmware never receives real kernel virtual addresses. Every allocation or
//! register mapping is tracked behind an opaque [`MemDescId`] (`0..128`) and
//! every physical-mapping request from firmware is bounds-checked against the
//! DT-declared display register windows using overflow-safe arithmetic.

use kernel::prelude::*;

/// Maximum concurrent DCP memory descriptors (matches `DCP_MAX_MAPPINGS`).
pub(crate) const MAX_MAPPINGS: usize = 128;

/// Maximum DT display register windows (matches `MAX_DISP_REGISTERS`).
pub(crate) const MAX_DISP_REGISTERS: usize = 7;

/// Page alignment expected by the display IOMMU (`SZ_16K`).
pub(crate) const IOMMU_PAGE_SIZE: u64 = 16 * 1024;

/// Opaque memory descriptor token handed to firmware.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct MemDescId(pub(crate) u32);

/// Allowed physical register window populated from device tree.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub(crate) struct PhysRange {
    /// Inclusive physical start address.
    pub(crate) start: u64,
    /// Inclusive physical end address (`resource->end`).
    pub(crate) end: u64,
}

impl PhysRange {
    /// Returns the inclusive byte length (`end - start + 1`).
    #[inline]
    pub(crate) const fn len(self) -> u64 {
        self.end.saturating_sub(self.start).saturating_add(1)
    }
}

/// Kind of resource owned by an occupied [`MemTable`] slot.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum MemEntryKind {
    /// Coherent DMA buffer allocated via `D451` (`allocate_buffer`).
    DmaBuffer {
        /// DVA assigned by the display DART.
        dva: u64,
        /// Requested size aligned to 4 KiB.
        logical_size: u64,
        /// Actual 16 KiB-aligned allocation size.
        mapped_size: u64,
        /// Whether currently mapped into the PIODMA IOMMU domain.
        piodma_mapped: bool,
    },
}

/// Zero-trust slot table and display-register allowlist shared by all chips.
pub(crate) struct MemTable {
    slots: [Option<MemEntryKind>; MAX_MAPPINGS],
    disp_regs: [Option<PhysRange>; MAX_DISP_REGISTERS],
    nr_disp_regs: usize,
}

impl MemTable {
    /// Initializes an empty memory descriptor table in place.
    pub(crate) fn init() -> impl Init<Self> {
        init!(Self {
            slots <- pin_init::init_array_from_fn(|_| None),
            disp_regs: [None; MAX_DISP_REGISTERS],
            nr_disp_regs: 0,
        })
    }

    /// Registers a DT-declared display register window at an explicit slot index.
    pub(crate) fn set_disp_reg(&mut self, index: usize, range: PhysRange) -> Result<()> {
        if index >= MAX_DISP_REGISTERS || range.start > range.end {
            return Err(EINVAL);
        }
        self.disp_regs[index] = Some(range);
        if index + 1 > self.nr_disp_regs {
            self.nr_disp_regs = index + 1;
        }
        Ok(())
    }

    /// Looks up a DT-declared display register window by index (`D411` `map_reg`).
    pub(crate) fn get_disp_reg(&self, index: u32) -> Result<PhysRange> {
        let idx = usize::try_from(index).map_err(|_| EINVAL)?;
        if idx >= MAX_DISP_REGISTERS {
            return Err(EINVAL);
        }
        self.disp_regs[idx].ok_or(EINVAL)
    }

    /// Reserves the lowest free non-zero [`MemDescId`] slot (`1..MAX_MAPPINGS`)
    /// and stores `entry`. Slot `0` is reserved because DCP firmware treats
    /// `mem_desc_id == 0` as an allocation failure.
    pub(crate) fn insert(&mut self, entry: MemEntryKind) -> Result<MemDescId> {
        for (i, slot) in self.slots.iter_mut().enumerate().skip(1) {
            if slot.is_none() {
                *slot = Some(entry);
                return Ok(MemDescId(i as u32));
            }
        }
        Err(ENOSPC)
    }

    /// Updates whether a `DmaBuffer` slot is currently mapped in the PIODMA IOMMU.
    pub(crate) fn set_piodma_mapped(&mut self, id: MemDescId, mapped: bool) {
        if let Some(Some(MemEntryKind::DmaBuffer { piodma_mapped, .. })) =
            self.slots.get_mut(id.0 as usize)
        {
            *piodma_mapped = mapped;
        }
    }

    /// Validates a firmware-supplied `buffer` ID for PIODMA mapping (`D201`).
    pub(crate) fn validate_piodma_map(&self, raw_id: u64) -> Result<(MemDescId, u64, u64)> {
        let idx = usize::try_from(raw_id).map_err(|_| EINVAL)?;
        if idx == 0 {
            return Err(EINVAL);
        }
        let entry = self.slots.get(idx).and_then(|s| *s).ok_or(EINVAL)?;
        let MemEntryKind::DmaBuffer {
            dva, mapped_size, ..
        } = entry;
        Ok((MemDescId(idx as u32), dva, mapped_size))
    }

    /// Validates a firmware-supplied `(buffer, dva)` pair for PIODMA unmap (`D202`).
    pub(crate) fn validate_piodma_unmap(&self, raw_id: u64, expected_dva: u64) -> Result<(MemDescId, u64)> {
        let idx = usize::try_from(raw_id).map_err(|_| EINVAL)?;
        if idx == 0 {
            return Err(EINVAL);
        }
        let entry = self.slots.get(idx).and_then(|s| *s).ok_or(EINVAL)?;
        let MemEntryKind::DmaBuffer {
            dva, mapped_size, ..
        } = entry;
        if dva != expected_dva {
            return Err(EINVAL);
        }
        Ok((MemDescId(idx as u32), mapped_size))
    }

    /// Releases a firmware-supplied `mem_desc_id` (`D454`/`D456`), guarding
    /// against out-of-range IDs and double-frees.
    pub(crate) fn release(&mut self, raw_id: u32) -> Result<MemEntryKind> {
        let idx = usize::try_from(raw_id).map_err(|_| EINVAL)?;
        if idx == 0 {
            return Err(EINVAL);
        }
        let slot = self.slots.get_mut(idx).ok_or(EINVAL)?;
        slot.take().ok_or(ENOENT)
    }
}
