// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! DCP memory descriptor table and display-register allowlist.
//!
//! Firmware never receives real kernel virtual addresses. Every allocation is
//! owned by an RAII [`DcpBuffer`] inside [`MemTable`] behind an opaque
//! [`MemDescId`] (`1..128`), guaranteeing PIODMA unmap-before-free on release,
//! cold reset, and teardown.

use core::ptr::NonNull;

use kernel::prelude::*;
use kernel::sync::Arc;

use crate::engine::EngineTransportBridge;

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

/// RAII coherent DMA buffer allocated on behalf of DCP firmware (`D451`).
///
/// Dropping a `DcpBuffer` unmaps any active PIODMA IOMMU mapping *before*
/// freeing the underlying coherent DMA allocation.
pub(crate) struct DcpBuffer {
    bridge: Arc<EngineTransportBridge>,
    cpu_ptr: NonNull<u8>,
    dva: u64,
    mapped_size: u64,
    piodma_mapped: bool,
}

// SAFETY: `DcpBuffer` uniquely owns its coherent DMA allocation, which may be
// accessed and freed from any thread.
unsafe impl Send for DcpBuffer {}

impl DcpBuffer {
    /// Allocates a coherent DMA buffer of `mapped_size` bytes for DCP firmware.
    pub(crate) fn alloc(bridge: Arc<EngineTransportBridge>, mapped_size: u64) -> Result<Self> {
        let size = usize::try_from(mapped_size).map_err(|_| EINVAL)?;
        let (raw, dva) = bridge.dma_alloc_dcp(size)?;
        let cpu_ptr = NonNull::new(raw).ok_or(ENOMEM)?;
        Ok(Self {
            bridge,
            cpu_ptr,
            dva,
            mapped_size,
            piodma_mapped: false,
        })
    }

    #[inline]
    pub(crate) fn cpu_ptr(&self) -> *mut u8 {
        self.cpu_ptr.as_ptr()
    }

    #[inline]
    pub(crate) fn dva(&self) -> u64 {
        self.dva
    }

    #[inline]
    pub(crate) fn mapped_size(&self) -> u64 {
        self.mapped_size
    }

    /// Maps this buffer into the PIODMA IOMMU domain if not already mapped.
    pub(crate) fn map_piodma(&mut self) -> Result<u64> {
        if self.piodma_mapped {
            return Ok(self.dva);
        }
        let (iova, mapped) =
            self.bridge
                .piodma_map(self.cpu_ptr.as_ptr(), self.dva, self.mapped_size as usize)?;
        self.piodma_mapped = mapped;
        Ok(iova)
    }

    /// Unmaps this buffer from the PIODMA IOMMU domain if currently mapped.
    pub(crate) fn unmap_piodma(&mut self) {
        if self.piodma_mapped {
            self.bridge
                .piodma_unmap(self.dva, self.mapped_size as usize);
            self.piodma_mapped = false;
        }
    }
}

impl Drop for DcpBuffer {
    fn drop(&mut self) {
        self.unmap_piodma();
        self.bridge
            .dma_free_dcp(self.cpu_ptr.as_ptr(), self.dva, self.mapped_size as usize);
    }
}

/// Single-owner slot table and display-register allowlist shared by all chips.
pub(crate) struct MemTable {
    slots: [Option<DcpBuffer>; MAX_MAPPINGS],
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
    /// and stores `buf`. Slot `0` is reserved because DCP firmware treats
    /// `mem_desc_id == 0` as an allocation failure.
    pub(crate) fn insert(&mut self, buf: DcpBuffer) -> Result<MemDescId> {
        for (i, slot) in self.slots.iter_mut().enumerate().skip(1) {
            if slot.is_none() {
                *slot = Some(buf);
                return Ok(MemDescId(i as u32));
            }
        }
        Err(ENOSPC)
    }

    /// Maps the buffer identified by `raw_id` into PIODMA (`D201`).
    pub(crate) fn map_piodma(&mut self, raw_id: u64) -> Result<(MemDescId, u64)> {
        let idx = usize::try_from(raw_id).map_err(|_| EINVAL)?;
        if idx == 0 {
            return Err(EINVAL);
        }
        let buf = self.slots.get_mut(idx).and_then(|s| s.as_mut()).ok_or(EINVAL)?;
        let iova = buf.map_piodma()?;
        Ok((MemDescId(idx as u32), iova))
    }

    /// Validates `(raw_id, expected_dva)` and unmaps it from PIODMA (`D202`).
    pub(crate) fn unmap_piodma(&mut self, raw_id: u64, expected_dva: u64) -> Result<()> {
        let idx = usize::try_from(raw_id).map_err(|_| EINVAL)?;
        if idx == 0 {
            return Err(EINVAL);
        }
        let buf = self.slots.get_mut(idx).and_then(|s| s.as_mut()).ok_or(EINVAL)?;
        if buf.dva() != expected_dva {
            return Err(EINVAL);
        }
        buf.unmap_piodma();
        Ok(())
    }

    /// Removes and returns a firmware-supplied `mem_desc_id` (`D454`/`D456`)
    /// so the caller can drop the [`DcpBuffer`] outside `IomfbCore::state`.
    pub(crate) fn take(&mut self, raw_id: u32) -> Result<DcpBuffer> {
        let idx = usize::try_from(raw_id).map_err(|_| EINVAL)?;
        if idx == 0 {
            return Err(EINVAL);
        }
        let slot = self.slots.get_mut(idx).ok_or(EINVAL)?;
        slot.take().ok_or(ENOENT)
    }

    /// Releases a firmware-supplied `mem_desc_id` (`D454`/`D456`), unmapping
    /// PIODMA and freeing the coherent DMA allocation via `DcpBuffer::drop`.
    #[allow(dead_code)]
    pub(crate) fn release(&mut self, raw_id: u32) -> Result<()> {
        let buf = self.take(raw_id)?;
        drop(buf);
        Ok(())
    }

    /// Releases every firmware-allocated buffer (called on cold reset/teardown).
    pub(crate) fn clear(&mut self) {
        for slot in self.slots.iter_mut() {
            let _ = slot.take();
        }
    }
}
