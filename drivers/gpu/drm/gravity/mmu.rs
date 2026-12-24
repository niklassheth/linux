// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Per-VM live UAT address spaces (`Vm`), live additive `VM_BIND`, deferred
//! unmap tracking, fast BO pinning, and device-wide MMU / slot ownership
//! (`MmuManager`).

#![expect(dead_code)]

use core::ptr::NonNull;
use core::sync::atomic::{
    AtomicBool,
    AtomicU32,
    AtomicU64,
    Ordering, //
};

use kernel::{
    bindings,
    device::{
        Bound,
        Device, //
    },
    drm::gem::{
        BaseObject,
        IntoGEMObject, //
    },
    page::PAGE_SIZE,
    prelude::*,
    sync::{
        aref::ARef,
        new_mutex,
        Arc,
        Mutex, //
    },
    time::{
        Delta,
        Instant,
        Monotonic, //
    },
    uapi, //
};

use crate::{
    alloc::{
        AllocOrder,
        VaAllocator, //
    },
    boot::FirmwareSession,
    fw::{
        proto::layout,
        render::{
            TVB_CONTEXT_BASE,
            TVB_CONTEXT_LIMIT, //
        }, //
    },
    gem::{
        is_dmabuf_bo,
        Bo,
        ExportWatch, //
    },
    hw::{
        regs::uat,
        AsidRetire,
        OperandPoolSpec,
        UatConfig,
        UpperRootPolicy, //
    },
    mem::dsb_sy,
    pgtable::{
        user_leaf_iommu_prot,
        UatPageTable, //
    },
    pool::{
        tvb::{
            CachedCompactTvb,
            TvbBlockPages,
            MAX_ACTIVE_PB_SLOTS, //
        },
        VmRenderPools, //
    },
    queue::Queue,
    slots::{
        AsidAcquire,
        AsidAllocator,
        EventGridAllocator,
        OperandBankAllocator,
        PbSlotAllocator, //
    },
    transport::scheduled_compute::UnifiedOperandPages, //
};

/// Minimum userspace GPU VA exposed in `drm_asahi_params_global::vm_start` (`16 KiB`).
pub(crate) const VM_USER_START: u64 = uat::PAGE_SIZE as u64;
/// Maximum userspace GPU VA exposed in `drm_asahi_params_global::vm_end` (`4 TiB - 32 KiB`).
pub(crate) const VM_USER_END: u64 = (1u64 << 42) - 2 * (uat::PAGE_SIZE as u64);
/// Minimum kernel-reserved VA window size inside a user VM (`1 GiB`).
pub(crate) const VM_KERNEL_MIN_SIZE: u64 = 0x4000_0000;
/// Base of the dynamic firmware allocation arena (`+5 GiB` above
/// [`layout::FW_DESCRIPTOR_WINDOW_BASE`], safely above all static boot objects
/// on both `G16S`/`G16C` and `G17P`, while staying within the 64 GiB register
/// locator reach).
pub(crate) const FW_DYNAMIC_ARENA_BASE: u64 = 0xffff_fc22_0000_0000;
/// Size of the dynamic firmware allocation arena (`58 GiB`).
pub(crate) const FW_DYNAMIC_ARENA_SIZE: u64 = 58u64 << 30;

/// Maximum number of VMs a single open DRM file may own simultaneously.
pub(crate) const MAX_VMS_PER_FILE: usize = 128;
/// Maximum number of persistent queues a single open DRM file may own simultaneously.
/// Bounded to prevent a single unprivileged process from exhausting hardware resources.
pub(crate) const MAX_QUEUES_PER_FILE: usize = 128;

/// Allowed `DRM_ASAHI_VM_BIND` flag bits.
pub(crate) const ALLOWED_BIND_FLAGS: u32 = uapi::drm_asahi_bind_flags_DRM_ASAHI_BIND_UNBIND
    | uapi::drm_asahi_bind_flags_DRM_ASAHI_BIND_READ
    | uapi::drm_asahi_bind_flags_DRM_ASAHI_BIND_WRITE
    | uapi::drm_asahi_bind_flags_DRM_ASAHI_BIND_SINGLE_PAGE;

/// Device-wide shared compute operand pool backing owned by [`MmuSlots`] on
/// chips with [`crate::hw::OperandPoolSpec::SharedComputeAndUpperRender`].
///
/// Because firmware's device-wide compute operand ring indexes one shared
/// directory and returns freed pages into those slots, every VM maps these
/// exact same physical pages at identical VAs.
pub(crate) struct SharedComputeBacking {
    pub(crate) directory_va: u64,
    pub(crate) table_va: u64,
    pub(crate) state_va: u64,
    pub(crate) support_va: u64,
    pub(crate) aux_va: u64,
    pub(crate) render_directory_va: u64,
    pub(crate) render_table_va: u64,
    pub(crate) render_support_va: u64,
    pub(crate) render_aux_va: u64,
    pub(crate) num_buffers: u32,
    pub(crate) spans: KVec<(u64, KVVec<u64>, bool)>,
    pub(crate) upper_aliases: KVec<(u64, KVVec<u64>)>,
    _pages: KVec<KVVec<KernelPage>>,
}

/// Device-wide hardware slot allocators and firmware VA arena shared by
/// [`MmuManager`], [`Vm`], and [`Queue`] without reference cycles.
/// Cached firmware-bound upper-root render operand pool (`G17G`) retained across
/// VM teardown so `support_va`/`aux_va` are never unmapped while firmware is live
/// and `aux_ordinal` remains strictly monotonic per `operand_bank`.
#[derive(Copy, Clone, Debug)]
pub(crate) struct CachedRenderOperand {
    pub(crate) operand_bank: u32,
    pub(crate) support_va: u64,
    pub(crate) aux_va: u64,
    pub(crate) aux_ordinal: u32,
}

#[pin_data]
pub(crate) struct MmuSlots {
    firmware: Arc<Mutex<KBox<FirmwareSession>>>,
    /// Copy of the chip's operand pool parameters, readable without the
    /// firmware lock.
    operand_pool: OperandPoolSpec,
    #[pin]
    asids: Mutex<AsidAllocator>,
    #[pin]
    grids: Mutex<EventGridAllocator>,
    #[pin]
    pb_slots: Mutex<PbSlotAllocator>,
    #[pin]
    operand_banks: Mutex<OperandBankAllocator>,
    #[pin]
    operand_bank_tags: Mutex<KBox<[Option<(u64, u32)>; layout::MAX_OPERAND_BANKS]>>,
    #[pin]
    fw_arena: Mutex<VaAllocator>,
    #[pin]
    shared_compute: Mutex<Option<SharedComputeBacking>>,
    #[pin]
    unified_operands: Mutex<KVec<UnifiedOperandSlot>>,
    #[pin]
    cached_tvbs: Mutex<KVec<Option<CachedCompactTvb>>>,
    #[pin]
    cached_render_operands: Mutex<KVec<Option<CachedRenderOperand>>>,
    #[pin]
    lane_pool: Mutex<crate::queue::ScheduledLanePool>,
    next_vm_id: AtomicU32,
    next_queue_id: AtomicU32,
}

impl MmuSlots {
    /// Construct a new device-wide [`MmuSlots`] allocator set parameterized by [`crate::hw::ChipConfig`].
    pub(crate) fn new(
        chip: &crate::hw::ChipConfig,
        firmware: Arc<Mutex<KBox<FirmwareSession>>>,
    ) -> Result<Arc<Self>> {
        let uat_cfg = &chip.uat;
        let mut asids = AsidAllocator::new();
        for boot_asid in 1..=uat_cfg.reserved_boot_asids {
            asids.reserve_boot_asid(boot_asid)?;
        }
        let mut operand_banks = OperandBankAllocator::new(layout::MAX_OPERAND_BANKS);
        for _ in 0..chip.operand_pool.reserved_boot_banks() {
            let _ = operand_banks.alloc();
        }
        let fw_arena = VaAllocator::new(uat_cfg.fw_arena_base, uat_cfg.fw_arena_size)?;
        let mut cached_tvbs = KVec::with_capacity(MAX_ACTIVE_PB_SLOTS as usize, GFP_KERNEL)?;
        for _ in 0..(MAX_ACTIVE_PB_SLOTS as usize) {
            cached_tvbs.push(None, GFP_KERNEL)?;
        }
        let mut cached_render_operands = KVec::with_capacity(uat::MAX_CONTEXTS, GFP_KERNEL)?;
        for _ in 0..uat::MAX_CONTEXTS {
            cached_render_operands.push(None, GFP_KERNEL)?;
        }
        Arc::pin_init(
            try_pin_init!(Self {
                firmware,
                operand_pool: chip.operand_pool,
                asids <- new_mutex!(asids),
                grids <- new_mutex!(EventGridAllocator::new()),
                pb_slots <- new_mutex!(PbSlotAllocator::new(layout::MAX_PB_SLOTS)),
                operand_banks <- new_mutex!(operand_banks),
                operand_bank_tags <- new_mutex!(KBox::new([None; layout::MAX_OPERAND_BANKS], GFP_KERNEL)?),
                fw_arena <- new_mutex!(fw_arena),
                shared_compute <- new_mutex!(None),
                unified_operands <- new_mutex!(KVec::new()),
                cached_tvbs <- new_mutex!(cached_tvbs),
                cached_render_operands <- new_mutex!(cached_render_operands),
                lane_pool <- new_mutex!(crate::queue::ScheduledLanePool::new()),
                next_vm_id: AtomicU32::new(1),
                next_queue_id: AtomicU32::new(1),
            }),
            GFP_KERNEL,
        )
    }

    /// Access the shared [`FirmwareSession`] mutex for tearing down per-VM/queue
    /// firmware mappings, DMA allocations, and `TTBAT` slots on drop.
    #[inline]
    pub(crate) fn firmware(&self) -> &Arc<Mutex<KBox<FirmwareSession>>> {
        &self.firmware
    }

    /// Access the device-wide shared compute operand pool mutex.
    pub(crate) fn shared_compute(&self) -> &Mutex<Option<SharedComputeBacking>> {
        &self.shared_compute
    }

    /// Access the per-ASID unified operand pools (`G17S`/`G17C`).
    ///
    /// Locked after the firmware session and `VmRenderPools`, before `VmInner`.
    pub(crate) fn unified_operands(&self) -> &Mutex<KVec<UnifiedOperandSlot>> {
        &self.unified_operands
    }

    /// Returns `true` if `asid` has a populated unified operand pool.
    pub(crate) fn has_unified_operand(&self, asid: u16) -> bool {
        self.unified_operands
            .lock()
            .iter()
            .any(|s| s.asid == asid && s.backing.is_some())
    }

    /// Unmap the unified operand pool of `asid` from `vm`, which lost that ASID.
    pub(crate) fn detach_unified_operand(&self, vm: &Vm<'_>, asid: u16) {
        let operands = self.unified_operands.lock();
        let Some(slot) = operands.iter().find(|s| s.asid == asid) else {
            return;
        };
        if vm.unified_operand_key() != Some((asid, slot.generation)) {
            return;
        }
        if let Some(backing) = slot.backing.as_ref() {
            for (va, phys, _) in backing.spans.iter() {
                vm.unmap_existing_kernel_pages(*va, phys.len() * uat::PAGE_SIZE);
            }
        }
        vm.set_unified_operand_key(None);
        vm.clear_operand_pool();
    }

    /// Free the unified operand pool of `asid` and clear its `GlobalBank` slots.
    ///
    /// The GPU must be done with the pool: the caller has quiesced the firmware
    /// and cleared `TTBAT[asid]`. Nothing is freed once firmware has crashed.
    pub(crate) fn release_unified_operand(&self, asid: u16, fw: &mut FirmwareSession) {
        let crate::hw::OperandPoolSpec::DeviceSharedUnified { global_bank_va, .. } =
            fw.chip().operand_pool
        else {
            return;
        };
        if fw.has_crashed() {
            return;
        }
        let mut operands = self.unified_operands.lock();
        let Some(slot) = operands
            .iter_mut()
            .find(|s| s.asid == asid && s.backing.is_some())
        else {
            return;
        };
        // G17S firmware caches GlobalBank[asid] entries across ASID reuse;
        // zeroing the bank and freeing its pages causes peer0 firmware faults
        // on the next client that reuses this ASID. Keep the per-ASID pool
        // backing live for reuse (detach_unified_operand still unmaps it from
        // the departing VM to prevent cross-ASID aliasing).
        let _ = (global_bank_va, slot);
    }

    /// Access the device-wide pooled Scheduled compute/render lane allocator.
    pub(crate) fn lane_pool(&self) -> &Mutex<crate::queue::ScheduledLanePool> {
        &self.lane_pool
    }

    /// Release all pooled Scheduled hardware lanes during driver unbind.
    pub(crate) fn release_lane_pool(&self, fw: &mut FirmwareSession) {
        let mut pool = self.lane_pool.lock();
        pool.release_all(self, fw);
    }

    /// Allocate a globally unique non-zero VM identifier without ever wrapping
    /// back onto live low IDs.
    pub(crate) fn alloc_vm_id(&self) -> Result<u32> {
        self.next_vm_id
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                if cur == 0 || cur == u32::MAX {
                    None
                } else {
                    Some(cur + 1)
                }
            })
            .map_err(|_| ENOSPC)
    }

    /// Allocate a globally unique non-zero queue identifier without ever
    /// wrapping back onto live low IDs.
    pub(crate) fn alloc_queue_id(&self) -> Result<u32> {
        self.next_queue_id
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                if cur == 0 || cur == u32::MAX {
                    None
                } else {
                    Some(cur + 1)
                }
            })
            .map_err(|_| ENOSPC)
    }

    /// Look up the currently resident hardware ASID (`1..=63`) for `vm_id`, if any.
    pub(crate) fn lookup_vm_asid(&self, vm_id: u32) -> Option<u16> {
        self.asids.lock().lookup(vm_id)
    }

    /// [`Self::lookup_vm_asid`] for the shrinker: never blocks, and reports a
    /// contended allocator lock as "no ASID known".
    fn try_lookup_vm_asid(&self, vm_id: u32) -> Option<u16> {
        self.asids.try_lock()?.lookup(vm_id)
    }

    /// Pin or reuse a sticky hardware ASID (`1..=63`) for `vm_id`.
    pub(crate) fn pin_vm_asid(&self, vm_id: u32) -> Result<AsidAcquire> {
        self.asids.lock().pin_for_vm(vm_id)
    }

    /// Unpin a previously pinned ASID while leaving it sticky-resident.
    pub(crate) fn unpin_vm_asid(&self, asid: u16, vm_id: u32) -> Result {
        self.asids.lock().unpin(asid, vm_id)
    }

    /// Release a VM's sticky ASID on VM destruction.
    pub(crate) fn release_vm_asid(&self, vm_id: u32) -> Result<Option<u16>> {
        self.asids.lock().release_vm(vm_id)
    }

    /// Allocate a dynamic range inside the 64 GiB firmware descriptor window.
    pub(crate) fn alloc_fw_va(&self, size: u64, align: u64) -> Result<u64> {
        self.fw_arena
            .lock()
            .alloc(size, align, AllocOrder::LowFirst)
    }

    /// Return a dynamic range to the 64 GiB firmware descriptor window.
    pub(crate) fn free_fw_va(&self, va: u64, size: u64) -> Result {
        self.fw_arena.lock().free(va, size)
    }

    /// Access the hardware event-grid allocator.
    pub(crate) fn grids(&self) -> &Mutex<EventGridAllocator> {
        &self.grids
    }

    /// Access the dynamic Parameter Buffer slot allocator (`0..1024`).
    pub(crate) fn pb_slots(&self) -> &Mutex<PbSlotAllocator> {
        &self.pb_slots
    }

    /// Access the dynamic shader operand bank allocator (`0..512`).
    pub(crate) fn operand_banks(&self) -> &Mutex<OperandBankAllocator> {
        &self.operand_banks
    }

    /// Allocate a hardware operand bank matching `(directory_va, total_pages)`
    /// if an idle bank already initialized in hardware exists (returning
    /// `(bank, true)`), otherwise allocate a fresh untouched bank (`(bank, false)`).
    pub(crate) fn alloc_operand_bank_tagged(
        &self,
        directory_va: u64,
        total_pages: u32,
    ) -> Result<(u32, bool)> {
        let mut alloc = self.operand_banks.lock();
        let tags = self.operand_bank_tags.lock();
        for idx in 0..(layout::MAX_OPERAND_BANKS as u32) {
            if tags[idx as usize] == Some((directory_va, total_pages))
                && alloc.alloc_exact(idx).is_ok()
            {
                return Ok((idx, true));
            }
        }
        for idx in 0..(layout::MAX_OPERAND_BANKS as u32) {
            if tags[idx as usize].is_none() && alloc.alloc_exact(idx).is_ok() {
                return Ok((idx, false));
            }
        }
        let bank = alloc.alloc()?;
        Ok((bank, false))
    }

    /// Record that `bank` is live in hardware for `(directory_va, total_pages)`.
    pub(crate) fn mark_operand_bank_tag(&self, bank: u32, directory_va: u64, total_pages: u32) {
        let mut tags = self.operand_bank_tags.lock();
        if let Some(slot) = tags.get_mut(bank as usize) {
            *slot = Some((directory_va, total_pages));
        }
    }

    /// Take a previously retired firmware `PBState` entry cached for `pb_slot`, if present.
    pub(crate) fn take_cached_tvb(&self, pb_slot: u32) -> Option<CachedCompactTvb> {
        let mut cache = self.cached_tvbs.lock();
        cache.get_mut(pb_slot as usize).and_then(Option::take)
    }

    /// Return a live firmware `PBState` entry to the per-slot cache on VM teardown
    /// so subsequent VMs reuse the firmware-bound `ParameterManager` without
    /// rebinding `pb_slot` to a different `PBState`.
    pub(crate) fn put_cached_tvb(&self, entry: CachedCompactTvb) -> Option<CachedCompactTvb> {
        let idx = entry.pb_slot as usize;
        let mut cache = self.cached_tvbs.lock();
        if let Some(slot) = cache.get_mut(idx) {
            slot.replace(entry)
        } else {
            Some(entry)
        }
    }

    /// Take the cached upper-root render operand pool (`G17G`) bound 1:1 to `asid`.
    pub(crate) fn take_cached_render_operand(&self, asid: u16) -> Option<CachedRenderOperand> {
        self.cached_render_operands
            .lock()
            .get_mut(usize::from(asid))
            .and_then(Option::take)
    }

    /// Return an upper-root render operand pool (`G17G`) to the per-ASID cache
    /// on ASID eviction or VM teardown so `operand_bank == asid` (`4..=63`),
    /// `support_va`/`aux_va` remain mapped, and `aux_ordinal` stays strictly monotonic.
    pub(crate) fn put_cached_render_operand(&self, asid: u16, entry: CachedRenderOperand) -> bool {
        let mut cache = self.cached_render_operands.lock();
        if let Some(slot) = cache.get_mut(usize::from(asid)) {
            *slot = Some(entry);
            true
        } else {
            false
        }
    }

    /// Release all cached upper-root render operand pools during driver unbind
    /// while `firmware` is still live.
    pub(crate) fn release_cached_render_operands(&self, fw: &mut FirmwareSession) {
        let mut entries = {
            let mut cache = self.cached_render_operands.lock();
            core::mem::replace(&mut *cache, KVec::new())
        };
        while let Some(slot) = entries.pop() {
            if let Some(entry) = slot {
                if entry.support_va != 0 {
                    fw.unmap_and_free_fw(entry.support_va, uat::PAGE_SIZE);
                    let _ = self.free_fw_va(entry.support_va, uat::PAGE_SIZE as u64);
                }
                if entry.aux_va != 0 {
                    fw.unmap_and_free_fw(entry.aux_va, uat::PAGE_SIZE);
                    let _ = self.free_fw_va(entry.aux_va, uat::PAGE_SIZE as u64);
                }
                let _ = self.operand_banks().lock().free(entry.operand_bank);
            }
        }
    }

    /// Release all cached firmware `PBState` DMA pages and `fw_arena` VAs
    /// during driver unbind while `firmware` is still live.
    pub(crate) fn release_cached_tvbs(
        &self,
        fw: &mut FirmwareSession,
        sgx_io: Option<&crate::driver::SgxIoMem<'_>>,
    ) {
        let mut entries = KVec::new();
        {
            let mut cache = self.cached_tvbs.lock();
            for slot in cache.iter_mut() {
                if let Some(entry) = slot.take() {
                    let _ = entries.push(entry, GFP_KERNEL);
                }
            }
        }
        if entries.is_empty() {
            return;
        }
        if fw.flush_fw_cache_with_sgx(sgx_io).is_err() {
            // Firmware is crashed or timed out; retain ASC-cached pages until
            // `FirmwareSession::drop` stops RTKit and frees `FirmwareMemory`.
            return;
        }
        for entry in entries {
            entry.release_fw_after_flush(self, fw);
        }
    }
}

struct VmEntry<'drm> {
    owner_file_id: u64,
    vm: Arc<Vm<'drm>>,
}

struct QueueEntry<'drm> {
    owner_file_id: u64,
    queue: Arc<Queue<'drm>>,
}

/// A closed VM waiting for the GPU to let go of its state.
struct RetiringVm<'drm> {
    vm: Arc<Vm<'drm>>,
    /// When the VM's last work was found to have finished, and the number of GPU
    /// idle periods until then.
    finished: Option<(Instant<Monotonic>, u64)>,
}

/// How long a closed VM waits for the GPU to go idle and write its state back.
/// After that, engine maintenance forces it. Other renders do displace the state,
/// but with many clients some of it stays for longer than 1000 renders.
const VM_RETIRE_MAX: Delta = Delta::from_millis(250);

/// Device-wide MMU, VM/queue registry, and slot-namespace manager owned by
/// [`crate::driver::GravityRegistrationData`].
///
/// Field order guarantees all [`Queue`] instances drop before their [`Vm`]s
/// (and their device-bound `IoPageTable<'drm, AppleUat>`) on unbind.
#[pin_data]
pub(crate) struct MmuManager<'drm> {
    #[pin]
    queues: Mutex<KVec<QueueEntry<'drm>>>,
    /// Closed/destroyed queues parked until their final `GravityJob` drops from
    /// `drm_gpu_scheduler::work_free_job`, guaranteeing `Queue::drop` ->
    /// `drm_sched_fini()` never executes from inside `work_tdr` / `work_free_job`
    /// or `poll_active_jobs()`.
    #[pin]
    retiring_queues: Mutex<KVec<Arc<Queue<'drm>>>>,
    #[pin]
    vms: Mutex<KVec<VmEntry<'drm>>>,
    /// Closed VMs whose finished work may still have state in the GPU, see
    /// [`crate::hw::AsidRetire::Deferred`].
    #[pin]
    retiring_vms: Mutex<KVec<RetiringVm<'drm>>>,
    slots: Arc<MmuSlots>,
}

impl<'drm> MmuManager<'drm> {
    /// Construct a new registration-owned [`MmuManager`].
    pub(crate) fn new(slots: Arc<MmuSlots>) -> impl PinInit<Self> {
        pin_init!(Self {
            queues <- new_mutex!(KVec::new()),
            retiring_queues <- new_mutex!(KVec::new()),
            vms <- new_mutex!(KVec::new()),
            retiring_vms <- new_mutex!(KVec::new()),
            slots,
        })
    }

    /// Shared hardware slot and firmware VA allocators.
    #[inline]
    pub(crate) fn slots(&self) -> &Arc<MmuSlots> {
        &self.slots
    }

    /// Register a newly created [`Vm`] owned by `file_id`, enforcing `MAX_VMS_PER_FILE`.
    pub(crate) fn register_vm(&self, file_id: u64, vm: Arc<Vm<'drm>>) -> Result {
        let mut vms = self.vms.lock();
        let count = vms.iter().filter(|e| e.owner_file_id == file_id).count();
        if count >= MAX_VMS_PER_FILE {
            return Err(ENOSPC);
        }
        vms.push(
            VmEntry {
                owner_file_id: file_id,
                vm,
            },
            GFP_KERNEL,
        )?;
        Ok(())
    }

    /// Unbind every mapping of `bo` across all live VMs owned by `file_id`.
    ///
    /// Called from [`crate::gem::BoData::close`] on `DRM_IOCTL_GEM_CLOSE` so
    /// closed BOs (e.g. Mesa `agx-bo-reaper`) unpin and release backing shmem
    /// pages immediately instead of staying pinned for the lifetime of the VM.
    pub(crate) fn unbind_bo_for_file(&self, file_id: u64, bo: &Bo) -> Result {
        let mut file_vms: KVec<Arc<Vm<'drm>>> = KVec::new();
        {
            let vms = self.vms.lock();
            for e in vms.iter() {
                if e.owner_file_id == file_id {
                    file_vms.push(e.vm.clone(), GFP_KERNEL)?;
                }
            }
        }
        for vm in file_vms {
            let _ = vm.unbind_bo(bo);
        }
        Ok(())
    }

    /// Look up a [`Vm`] belonging to `file_id`.
    pub(crate) fn find_vm(&self, file_id: u64, vm_id: u32) -> Result<Arc<Vm<'drm>>> {
        let vms = self.vms.lock();
        vms.iter()
            .find(|e| e.owner_file_id == file_id && e.vm.id() == vm_id)
            .map(|e| e.vm.clone())
            .ok_or(ENOENT)
    }

    /// Borrow any live [`Vm`] by its globally unique `vm_id` without cloning or
    /// dropping an `Arc<Vm>` (safe while caller holds `firmware.lock()`, because
    /// `Vm::drop` also locks `firmware.lock()`).
    pub(crate) fn with_vm_by_id<R>(&self, vm_id: u32, f: impl FnOnce(&Vm<'drm>) -> R) -> Option<R> {
        {
            let vms = self.vms.lock();
            if let Some(entry) = vms.iter().find(|e| e.vm.id() == vm_id) {
                return Some(f(&entry.vm));
            }
        }
        {
            let retiring = self.retiring_vms.lock();
            if let Some(entry) = retiring.iter().find(|e| e.vm.id() == vm_id) {
                return Some(f(&entry.vm));
            }
        }
        let rq = self.retiring_queues.lock();
        rq.iter()
            .find(|q| q.vm().id() == vm_id)
            .map(|q| f(q.vm()))
    }

    /// Drop a VM that its owner closed, once the GPU holds no more state for it.
    ///
    /// The caller must run [`Self::sweep_retiring_vms`] until it returns `false`.
    pub(crate) fn retire_vm(&self, vm: Arc<Vm<'drm>>) {
        if vm.defers_teardown() {
            let mut retiring = self.retiring_vms.lock();
            if retiring.reserve(1, GFP_KERNEL).is_ok() {
                let _ = retiring.push_within_capacity(RetiringVm { vm, finished: None });
                return;
            }
        }
        // `Vm::drop` clears `TTBAT[asid]`, releases FW DMA/VAs, and unmaps.
        drop(vm);
    }

    /// Drop the closed VMs that the GPU is done with. Returns `true` if some remain.
    pub(crate) fn sweep_retiring_vms(&self) -> bool {
        let mut overdue = false;
        {
            let mut retiring = self.retiring_vms.lock();
            if retiring.is_empty() {
                return false;
            }
            let now = self.slots.lane_pool().lock().idle_periods();
            for entry in retiring.iter_mut() {
                if entry.vm.has_in_flight_work() {
                    entry.finished = None;
                    continue;
                }
                let (since, then) = entry.finished.get_or_insert((Instant::now(), now));
                if now != *then {
                    entry.vm.gpu_state_retired.store(true, Ordering::Relaxed);
                } else if since.elapsed() >= VM_RETIRE_MAX {
                    overdue = true;
                }
            }
        }
        if overdue {
            self.flush_retiring_vms();
        } else {
            self.drop_retired_vms();
        }
        !self.retiring_vms.lock().is_empty()
    }

    /// Make the GPU let go of every closed VM without running work, and drop them.
    /// Stalls all clients for a few milliseconds.
    fn flush_retiring_vms(&self) {
        let power = match self.retiring_vms.lock().first() {
            Some(entry) => entry.vm.power().clone(),
            None => return,
        };
        let _pm = power.runtime_get().ok();
        {
            // Under `firmware.lock()`, so that no ASID is evicted meanwhile.
            let mut fw = self.slots.firmware().lock();
            let retiring = self.retiring_vms.lock();
            if retiring.iter().all(|e| e.vm.has_in_flight_work()) {
                return;
            }
            fw.quiesce_before_asid_clear();
            for entry in retiring.iter().filter(|e| !e.vm.has_in_flight_work()) {
                entry.vm.gpu_state_retired.store(true, Ordering::Relaxed);
            }
        }
        self.drop_retired_vms();
    }

    fn drop_retired_vms(&self) {
        loop {
            let entry = {
                let mut retiring = self.retiring_vms.lock();
                let idx = retiring
                    .iter()
                    .position(|e| e.vm.gpu_state_retired.load(Ordering::Relaxed));
                match idx.and_then(|idx| retiring.remove(idx).ok()) {
                    Some(entry) => entry,
                    None => return,
                }
            };
            // Off-lock: `Vm::drop` takes `firmware.lock()`.
            drop(entry);
        }
    }

    /// Returns `true` if `file_id` owns a VM with identifier `vm_id`.
    pub(crate) fn has_vm(&self, file_id: u64, vm_id: u32) -> bool {
        self.vms
            .lock()
            .iter()
            .any(|e| e.owner_file_id == file_id && e.vm.id() == vm_id)
    }

    /// Remove and return a [`Vm`] owned by `file_id`, failing with `EBUSY` if
    /// any queue still references it or GPU work is still in flight.
    ///
    /// Holds both `queues` and `vms` locks simultaneously (consistent `queues -> vms`
    /// order) to eliminate any TOCTOU window with concurrent `QUEUE_CREATE`.
    pub(crate) fn remove_vm(&self, file_id: u64, vm_id: u32) -> Result<Arc<Vm<'drm>>> {
        let queues = self.queues.lock();
        if queues
            .iter()
            .any(|e| e.owner_file_id == file_id && e.queue.vm().id() == vm_id)
        {
            return Err(EBUSY);
        }
        let mut vms = self.vms.lock();
        let idx = vms
            .iter()
            .position(|e| e.owner_file_id == file_id && e.vm.id() == vm_id)
            .ok_or(ENOENT)?;
        if vms[idx].vm.has_in_flight_work() {
            return Err(EBUSY);
        }
        Ok(vms.remove(idx).map_err(|_| ENOENT)?.vm)
    }

    /// Compute the fair per-file queue limit for the calling process.
    ///
    /// Privileged processes (`CAP_SYS_ADMIN`, e.g. compositor/display server)
    /// may open up to `MAX_QUEUES_PER_FILE` queues; unprivileged clients are
    /// capped to half the chip's total queue budget so one client cannot starve
    /// KWin or sibling apps on 32-queue (`G16G`/`G17G`) hardware.
    pub(crate) fn per_file_queue_limit(&self, chip: &crate::hw::ChipConfig) -> usize {
        // SAFETY: `capable()` is safe to call from ioctl process context.
        if unsafe { bindings::capable(bindings::CAP_SYS_ADMIN as i32) } {
            return MAX_QUEUES_PER_FILE;
        }
        if chip.scheduled_profile().is_some() {
            // Scheduled chips dynamically multiplex queues over pooled hardware lanes.
            return 64;
        }
        let hw_total = if let Some(mp) = chip.microseq_profile() {
            ((mp.max_event_slots.saturating_sub(mp.first_event_slot)) / 3) as usize
        } else {
            MAX_QUEUES_PER_FILE
        };
        MAX_QUEUES_PER_FILE.min(hw_total.saturating_sub(6).max(24))
    }

    /// Pre-check per-file queue quota before allocating firmware queue storage.
    pub(crate) fn check_queue_quota(&self, file_id: u64, chip: &crate::hw::ChipConfig) -> Result {
        let limit = self.per_file_queue_limit(chip);
        let count = self
            .queues
            .lock()
            .iter()
            .filter(|e| e.owner_file_id == file_id)
            .count();
        if count >= limit {
            return Err(ENOSPC);
        }
        Ok(())
    }

    /// Register a newly created [`Queue`] owned by `file_id`, verifying atomically
    /// under `queues -> vms` lock order that the target VM is still live and
    /// enforcing the fair per-file queue cap.
    pub(crate) fn register_queue(
        &self,
        file_id: u64,
        chip: &crate::hw::ChipConfig,
        queue: Arc<Queue<'drm>>,
    ) -> Result {
        let limit = self.per_file_queue_limit(chip);
        let mut queues = self.queues.lock();
        let count = queues.iter().filter(|e| e.owner_file_id == file_id).count();
        if count >= limit {
            return Err(ENOSPC);
        }
        let vm_id = queue.vm().id();
        let vm_live = self
            .vms
            .lock()
            .iter()
            .any(|e| e.owner_file_id == file_id && e.vm.id() == vm_id);
        if !vm_live {
            return Err(ENOENT);
        }
        // Pre-reserve retirement capacity so retiring every live queue is OOM-safe.
        {
            let mut retiring = self.retiring_queues.lock();
            let cur_len = retiring.len();
            let needed = cur_len.saturating_add(queues.len()).saturating_add(1);
            if retiring.capacity() < needed {
                retiring.reserve(needed - cur_len, GFP_KERNEL)?;
            }
        }
        queues.push(
            QueueEntry {
                owner_file_id: file_id,
                queue,
            },
            GFP_KERNEL,
        )?;
        Ok(())
    }

    /// Look up a [`Queue`] belonging to `file_id`.
    pub(crate) fn find_queue(&self, file_id: u64, queue_id: u32) -> Result<Arc<Queue<'drm>>> {
        let queues = self.queues.lock();
        queues
            .iter()
            .find(|e| e.owner_file_id == file_id && e.queue.id() == queue_id)
            .map(|e| e.queue.clone())
            .ok_or(ENOENT)
    }

    /// Remove and return a [`Queue`] belonging to `file_id`.
    pub(crate) fn remove_queue(&self, file_id: u64, queue_id: u32) -> Result<Arc<Queue<'drm>>> {
        let mut queues = self.queues.lock();
        let idx = queues
            .iter()
            .position(|e| e.owner_file_id == file_id && e.queue.id() == queue_id)
            .ok_or(ENOENT)?;
        Ok(queues.remove(idx).map_err(|_| ENOENT)?.queue)
    }

    /// Park a closed/killed queue until all `ActiveJob` and `GravityJob` refs
    /// have dropped (`!queue.has_live_job_refs()`). Capacity was pre-reserved in
    /// [`Self::register_queue`].
    ///
    /// Uses a `SeqCst` Dekker pair with `QueueJobRef::drop()` +
    /// `schedule_reap_if_retiring()` while holding `self.retiring_queues` so
    /// `retiring_queues_pending` can never underflow or miss a wake-up.
    pub(crate) fn retire_queue(
        &self,
        driver_data: &crate::driver::GravityDriverData,
        queue: Arc<Queue<'drm>>,
    ) {
        if !queue.has_live_job_refs() {
            drop(queue);
            return;
        }
        let mut retiring = self.retiring_queues.lock();
        driver_data.note_retiring_queue();
        if !queue.has_live_job_refs() {
            driver_data.clear_retiring_queues(1);
            drop(retiring);
            drop(queue);
            return;
        }
        if retiring.push(queue, GFP_KERNEL).is_err() {
            // `register_queue()` pre-reserves capacity so this branch is unreachable.
            driver_data.clear_retiring_queues(1);
        }
    }

    /// Drop any retired queues whose `drm_gpu_scheduler` jobs have all freed
    /// (`!q.has_live_job_refs()`), strictly off-lock on a safe context
    /// (`reap_work` or ioctl boundary, never `work_tdr`/`work_free_job`).
    pub(crate) fn sweep_retiring_queues(&self, driver_data: &crate::driver::GravityDriverData) {
        loop {
            let ready = {
                let mut retiring = self.retiring_queues.lock();
                if let Some(idx) = retiring.iter().position(|q| !q.has_live_job_refs()) {
                    let removed = retiring.remove(idx).ok();
                    if removed.is_some() {
                        driver_data.clear_retiring_queues(1);
                    }
                    removed
                } else {
                    None
                }
            };
            match ready {
                Some(q) => drop(q),
                None => break,
            }
        }
    }

    /// Close every registered queue and tear down its `drm_sched` entity
    /// synchronously (called during driver unbind before `drm_sched_fini`).
    pub(crate) fn close_all_queues(&self) {
        let mut idx = 0usize;
        loop {
            let next = {
                let queues = self.queues.lock();
                let q = queues.get(idx).map(|e| e.queue.clone());
                idx += 1;
                q
            };
            match next {
                Some(queue) => queue.kill(),
                None => break,
            }
        }
    }

    /// Drain and drop every registered queue, retired queue, and VM while
    /// `firmware` is still live (called during driver unbind before
    /// `FirmwareSession` shuts down).
    pub(crate) fn drain_all_resources(&self) {
        let queues = {
            let mut q = self.queues.lock();
            core::mem::replace(&mut *q, KVec::new())
        };
        for entry in queues {
            entry.queue.kill();
            drop(entry.queue);
        }
        let retiring = {
            let mut r = self.retiring_queues.lock();
            core::mem::replace(&mut *r, KVec::new())
        };
        for queue in retiring {
            queue.kill();
            drop(queue);
        }
        let vms = {
            let mut v = self.vms.lock();
            core::mem::replace(&mut *v, KVec::new())
        };
        for entry in vms {
            drop(entry.vm);
        }
        let retiring = {
            let mut r = self.retiring_vms.lock();
            core::mem::replace(&mut *r, KVec::new())
        };
        drop(retiring);
    }

    /// Pop one queue owned by `file_id` without allocating (strictly OOM-safe).
    pub(crate) fn pop_file_queue(&self, file_id: u64) -> Option<Arc<Queue<'drm>>> {
        let mut queues = self.queues.lock();
        let idx = queues.iter().position(|e| e.owner_file_id == file_id)?;
        queues.remove(idx).ok().map(|e| e.queue)
    }

    /// Pop one VM owned by `file_id` without allocating (strictly OOM-safe).
    pub(crate) fn pop_file_vm(&self, file_id: u64) -> Option<Arc<Vm<'drm>>> {
        let mut vms = self.vms.lock();
        let idx = vms.iter().position(|e| e.owner_file_id == file_id)?;
        vms.remove(idx).ok().map(|e| e.vm)
    }

    /// Total bytes of driver-owned `KernelPage` pool memory currently backing
    /// all live VMs owned by `file_id` (reported via `/proc/<pid>/fdinfo`).
    pub(crate) fn file_kernel_pool_bytes(&self, file_id: u64) -> u64 {
        let vms = self.vms.lock();
        vms.iter()
            .filter(|e| e.owner_file_id == file_id)
            .map(|e| e.vm.kernel_pool_bytes())
            .fold(0u64, u64::saturating_add)
    }

    /// Shrinker `count_objects`: resident pages in evictable regions of all VMs.
    pub(crate) fn shrink_count(&self) -> u64 {
        let Some(vms) = self.vms.try_lock() else {
            return 0;
        };
        vms.iter()
            .map(|e| e.vm.evictable_pages.load(Ordering::Relaxed))
            .sum()
    }

    /// Shrinker `scan_objects`: evict up to `nr_to_scan` pages from idle VMs
    /// and return the number freed. Runs in reclaim context, so it only
    /// try-locks and never allocates.
    pub(crate) fn shrink_scan(&self, nr_to_scan: u64) -> u64 {
        let Some(vms) = self.vms.try_lock() else {
            return 0;
        };
        let mut freed = 0;
        for entry in vms.iter() {
            if freed >= nr_to_scan {
                break;
            }
            freed += entry.vm.evict_idle(nr_to_scan - freed);
        }
        freed
    }
}

/// One live userspace VA mapping inside a [`Vm`].
struct VmMapping {
    va: u64,
    range: u64,
    bo: ARef<Bo>,
    sgt_pin: Arc<kernel::drm::gem::shmem::PinnedSGTable<crate::gem::BoData>>,
    bo_offset: u64,
    iommu_prot: u32,
    single_page: bool,
}

impl VmMapping {
    #[inline]
    const fn end(&self) -> u64 {
        self.va + self.range
    }
}

/// Mapping marked closing while GPU work is in flight, awaiting quiescence
/// before clearing PTEs, issuing targeted ASID `TLBI`, and dropping the BO ref.
struct DeferredUnmap {
    va: u64,
    range: u64,
    /// Work sequence active at unmap time; safe to unmap once all active works
    /// have `seq > retire_after_seq` (or `active_work_seqs` is empty).
    retire_after_seq: u64,
    _sgt_pin: Arc<kernel::drm::gem::shmem::PinnedSGTable<crate::gem::BoData>>,
    _bo: ARef<Bo>,
}

/// Insert `val` at `idx` in `vec`, shifting trailing elements right.
#[inline]
fn kvec_insert<T>(vec: &mut KVec<T>, idx: usize, val: T) -> Result {
    vec.push(val, GFP_KERNEL)?;
    vec[idx..].rotate_right(1);
    Ok(())
}

/// Per-VM lazy compute operand-pool (`FList`) state allocated inside the VM's
/// `kernel_start..kernel_end` VA window and paired with firmware `support` /
/// `auxiliary` pages.
#[derive(Copy, Clone, Debug)]
pub(crate) struct VmOperandPool {
    /// Low GPU VA of the operand page-list directory.
    pub(crate) directory_va: u64,
    /// Low GPU VA of the operand buffer descriptor table (`64 B` stride).
    pub(crate) table_va: u64,
    /// Low GPU VA of the compute operand state region (`operand_state_va`).
    pub(crate) state_va: u64,
    /// Firmware high VA of the `FList` support header page.
    pub(crate) support_va: u64,
    /// Firmware high VA of the auxiliary state page.
    pub(crate) aux_va: u64,
    /// Number of backing operand buffers populated.
    pub(crate) num_buffers: u32,
    /// Assigned hardware operand dispatch bank (`0..512` on `G16S`/`G16C`; `1` on `G17P`).
    pub(crate) operand_bank: u32,
    /// `true` if `operand_bank` was leased from [`MmuManager::operand_banks`] and
    /// must be released when this VM drops.
    pub(crate) owns_operand_bank: bool,
    /// `true` if `support_va` and `aux_va` are private to this VM and must be
    /// unmapped/freed when this VM drops.
    pub(crate) owns_support_pages: bool,
    /// Last ASID on which `0x20` registration was completed (`G16S`/`G16C`),
    /// or `Some(asid)` once initialized on `G17P`.
    pub(crate) registered_asid: Option<u16>,
}

/// Owned order-0 zeroed kernel RAM page allocated from the normal page
/// allocator (never CMA) for coherent GPU VM-kernel regions.
pub(crate) struct KernelPage {
    raw: NonNull<bindings::page>,
}

// SAFETY: An owned `struct page` may be moved or accessed under lock across threads.
unsafe impl Send for KernelPage {}
// SAFETY: Shared references only read metadata or perform serialized mappings.
unsafe impl Sync for KernelPage {}

impl KernelPage {
    pub(crate) fn alloc_zeroed() -> Result<Self> {
        // SAFETY: `alloc_pages(..., 0)` allocates a single zeroed order-0 page
        // accounted to the requesting task's cgroup (`__GFP_ACCOUNT`).
        let ptr = unsafe {
            bindings::alloc_pages(
                bindings::GFP_KERNEL_ACCOUNT | bindings::__GFP_ZERO,
                0,
            )
        };
        let raw = NonNull::new(ptr).ok_or(ENOMEM)?;
        Ok(Self { raw })
    }

    #[inline]
    pub(crate) fn phys(&self) -> u64 {
        // SAFETY: `self.raw` owns a valid `struct page`.
        unsafe { bindings::page_to_phys(self.raw.as_ptr()) as u64 }
    }

    pub(crate) fn write_at(&mut self, offset: usize, src: &[u8]) -> Result {
        if offset.checked_add(src.len()).is_none_or(|e| e > PAGE_SIZE) {
            return Err(EINVAL);
        }
        // SAFETY: `self.raw` is a valid owned page and `offset + src.len() <= PAGE_SIZE`.
        unsafe {
            let dst = bindings::kmap_local_page(self.raw.as_ptr()).cast::<u8>();
            core::ptr::copy_nonoverlapping(src.as_ptr(), dst.add(offset), src.len());
            bindings::kunmap_local(dst.cast());
        }
        Ok(())
    }

    fn zero_range(&mut self, offset: usize, len: usize) -> Result {
        if offset.checked_add(len).is_none_or(|e| e > PAGE_SIZE) {
            return Err(EINVAL);
        }
        // SAFETY: `self.raw` is a valid owned page and `offset + len <= PAGE_SIZE`.
        unsafe {
            let dst = bindings::kmap_local_page(self.raw.as_ptr()).cast::<u8>();
            core::ptr::write_bytes(dst.add(offset), 0, len);
            bindings::kunmap_local(dst.cast());
        }
        Ok(())
    }
}

impl Drop for KernelPage {
    fn drop(&mut self) {
        // SAFETY: `self.raw` was allocated with `alloc_pages(..., 0)` and is owned by `self`.
        unsafe { bindings::__free_pages(self.raw.as_ptr(), 0) };
    }
}

/// Page-backed VM-kernel region allocated from normal RAM (never CMA) and
/// mapped coherently (`PTE_GPU_SHARED_RW`) into the VM's live `UatPageTable`.
struct KernelRegion {
    va: u64,
    size: u64,
    /// Empty while the shrinker has evicted the backing of an `evictable` region.
    pages: KVVec<KernelPage>,
    /// Zero-filled region in the primary page table whose contents are not
    /// needed while the VM has no work in flight: the shrinker may then unmap
    /// and free its pages, and [`Vm::repopulate_evicted`] maps fresh zeroed
    /// pages at the same VA before the next job.
    evictable: bool,
}

/// Start of the kernel-reserved low compact render aperture (`0x10_0000_4000`).
/// Leaves `[0x10_0000_0000, 0x10_0000_4000)` available to userspace for Mesa's
/// fixed `LIBAGX_PRINTF_BUFFER_ADDRESS` (`1 << 36`, 16 KiB) while covering all
/// chip-specific fixed compact render state (`extra_control_regions >= +0x4000`).
const COMPACT_RESERVED_START: u64 = TVB_CONTEXT_BASE + uat::PAGE_SIZE as u64;
/// Base of the dynamic compact render VA sub-arena (`+16 MiB` above `0x10_0000_0000`,
/// safely above fixed metadata & initial TVB blocks, below Mesa's `context_heap`).
pub(crate) const COMPACT_DYNAMIC_BASE: u64 = TVB_CONTEXT_BASE + 0x0100_0000;
/// Fallback compact render VA sub-arena size when `kernel_start < TVB_CONTEXT_LIMIT` (`48 MiB`).
const COMPACT_DYNAMIC_SIZE_LOW_KERNEL: u64 = 0x0300_0000;
/// Top-of-compact-aperture overflow window (`0x10_c000_0000..0x11_0000_0000`, `1 GiB`)
/// used for TVB growth blocks when `kernel_start` lies above `TVB_CONTEXT_LIMIT`.
const COMPACT_HIGH_OVERFLOW_BASE: u64 = TVB_CONTEXT_LIMIT - 0x4000_0000;
const COMPACT_HIGH_OVERFLOW_SIZE: u64 = 0x4000_0000;

/// Size of one operand bank descriptor in the firmware `GlobalBank` array.
pub(crate) const GLOBAL_BANK_SIZE: usize = 0x40;

/// Unified operand pool of one hardware ASID (`G17S`/`G17C`).
///
/// The firmware pages stay allocated when the pool is freed, since queues and
/// firmware may still name them. They are rewritten for the next pool.
pub(crate) struct UnifiedOperandSlot {
    pub(crate) asid: u16,
    /// Changes whenever `backing` is replaced, so a VM can tell whether the pool
    /// it has mapped is still the current one.
    pub(crate) generation: u64,
    pub(crate) compute_support_va: u64,
    pub(crate) compute_aux_va: u64,
    pub(crate) render_support_va: u64,
    pub(crate) render_aux_va: u64,
    pub(crate) backing: Option<SharedComputeBacking>,
}

impl SharedComputeBacking {
    /// Allocate a page-backed span with `pattern` repeated across all `size` bytes.
    ///
    /// Used for operand free-page rings. Only the contents repeat: every page of
    /// the span has its own memory. The hardware pushes to and pops from the ring
    /// through GPU caches that are not coherent between two addresses of the same
    /// page, so a ring that aliases itself loses and duplicates free pages when a
    /// stale line is written back over newer entries.
    pub(crate) fn alloc_span_tiled(
        pages_store: &mut KVec<KVVec<KernelPage>>,
        size: usize,
        pattern: &[u8],
    ) -> Result<KVVec<u64>> {
        if pattern.is_empty()
            || (pattern.len() & (uat::PAGE_SIZE - 1)) != 0
            || (size % pattern.len()) != 0
        {
            return Err(EINVAL);
        }
        Self::alloc_span_with(pages_store, size, |off| {
            let src = off % pattern.len();
            Some(&pattern[src..src + uat::PAGE_SIZE])
        })
    }

    /// Allocate a page-backed span, optionally initialized with `init_data` and
    /// zeroed past its end.
    pub(crate) fn alloc_span(
        pages_store: &mut KVec<KVVec<KernelPage>>,
        size: usize,
        init_data: Option<&[u8]>,
    ) -> Result<KVVec<u64>> {
        Self::alloc_span_with(pages_store, size, |off| {
            let src = init_data?.get(off..)?;
            Some(&src[..src.len().min(uat::PAGE_SIZE)])
        })
    }

    /// Allocate `size` bytes of zeroed pages, fill each from `contents(offset)`,
    /// and return their physical addresses. Ownership moves to `pages_store`.
    fn alloc_span_with<'a>(
        pages_store: &mut KVec<KVVec<KernelPage>>,
        size: usize,
        contents: impl Fn(usize) -> Option<&'a [u8]>,
    ) -> Result<KVVec<u64>> {
        if size == 0 || (size & (uat::PAGE_SIZE - 1)) != 0 {
            return Err(EINVAL);
        }
        let num_pages = size / uat::PAGE_SIZE;
        let mut pages = KVVec::with_capacity(num_pages, GFP_KERNEL)?;
        let mut phys = KVVec::with_capacity(num_pages, GFP_KERNEL)?;
        for idx in 0..num_pages {
            let mut page = KernelPage::alloc_zeroed()?;
            if let Some(src) = contents(idx * uat::PAGE_SIZE) {
                page.write_at(0, src)?;
            }
            let pa = page.phys();
            if (pa & !uat::PTE_ADDR_MASK) != 0 {
                return Err(ERANGE);
            }
            pages.push(page, GFP_KERNEL)?;
            phys.push(pa, GFP_KERNEL)?;
        }
        dsb_sy();
        pages_store.push(pages, GFP_KERNEL)?;
        Ok(phys)
    }

    pub(crate) fn new(
        directory_va: u64,
        table_va: u64,
        state_va: u64,
        support_va: u64,
        aux_va: u64,
        num_buffers: u32,
        spans: KVec<(u64, KVVec<u64>, bool)>,
        upper_aliases: KVec<(u64, KVVec<u64>)>,
        pages: KVec<KVVec<KernelPage>>,
    ) -> Self {
        Self {
            directory_va,
            table_va,
            state_va,
            support_va,
            aux_va,
            render_directory_va: directory_va,
            render_table_va: table_va,
            render_support_va: 0,
            render_aux_va: 0,
            num_buffers,
            spans,
            upper_aliases,
            _pages: pages,
        }
    }

    pub(crate) fn with_render_bank(
        mut self,
        render_directory_va: u64,
        render_table_va: u64,
        render_support_va: u64,
        render_aux_va: u64,
    ) -> Self {
        self.render_directory_va = render_directory_va;
        self.render_table_va = render_table_va;
        self.render_support_va = render_support_va;
        self.render_aux_va = render_aux_va;
        self
    }
}

/// Lazily initialized per-VM compute preemption save areas, robustness page,
/// and CDM flush stream shared across pooled hardware compute lanes.
pub(crate) struct VmComputeScratch {
    pub(crate) save_area_va: u64,
    pub(crate) robustness_va: u64,
    pub(crate) cdm_flush_va: u64,
    mapped_save_slots: usize,
    save_slot_in_use: u64,
}

/// Most memory that [`Vm::prealloc_tvb_blocks`] allocates for one job, to spread
/// the cost of zeroing it over several submissions.
const SPARE_TVB_BYTES_PER_JOB: usize = 4 << 20;

/// TVB blocks allocated ahead of a VM's next mid-render growth, so that it doesn't
/// have to be done while the GPU waits and the firmware lock is held.
struct SpareTvbBlocks {
    blocks: KVec<TvbBlockPages>,
    block_size: usize,
    /// How many blocks to keep, zero until the VM's TVB pool has grown once.
    want: usize,
}

impl SpareTvbBlocks {
    const fn new() -> Self {
        Self {
            blocks: KVec::new(),
            block_size: 0,
            want: 0,
        }
    }

    #[inline]
    fn missing(&self) -> usize {
        self.want.saturating_sub(self.blocks.len())
    }
}

struct VmInner<'drm> {
    pgtable: UatPageTable<'drm>,
    /// Optional per-VM upper root (`TTBAT[asid].ttb1`), active when `UpperRootPolicy::PerVmUpperTable`.
    upper_pgtable: Option<UatPageTable<'drm>>,
    /// Optional zeroed dummy page mapped at `IOVA_UNK_PAGE` on M1/M2.
    _dummy_unk_page: Option<KernelPage>,
    kernel_va: VaAllocator,
    compact_va: VaAllocator,
    compact_high_va: Option<VaAllocator>,
    /// Active `(va, size)` ranges reserved from `compact_high_va`, guarded under
    /// `Vm::inner` to eliminate any TOCTOU window with concurrent `VM_BIND`.
    compact_high_allocs: KVec<(u64, u64)>,
    kernel_regions: KVec<KernelRegion>,
    upper_regions: KVec<KernelRegion>,
    aliased_render_ranges: KVec<(u64, u64)>,
    upper_aliased_ranges: KVec<(u64, u64)>,
    operand_pool: Option<VmOperandPool>,
    /// `(asid, generation)` of the unified operand pool mapped into this VM.
    unified_operand_key: Option<(u16, u64)>,
    /// Pages for this VM's next unified operand pool, allocated ahead of taking
    /// the firmware lock. Always `None` while `unified_operand_key` is set.
    spare_operand_pages: Option<UnifiedOperandPages>,
    spare_tvb: SpareTvbBlocks,
    render_pools: Option<Arc<Mutex<VmRenderPools>>>,
    /// PB slot owned by this VM when the chip ties PB slots to render grid pairs
    /// (`GridAllocSpec::pb_slot_per_render_pair`); freed when the VM drops.
    render_pb_slot: Option<u32>,
    compute_scratch: Option<VmComputeScratch>,
    mappings: KVec<VmMapping>,
    deferred_unmaps: KVec<DeferredUnmap>,
    dmabuf_bos: Arc<KVec<(ARef<Bo>, bool)>>,
    /// `dmabuf_bos` no longer matches `mappings`.
    dmabuf_stale: bool,
    in_flight_works: u32,
    /// Sequence number of the last submission, or zero if there was none yet.
    work_seq: u64,
    active_work_seqs: KVec<u64>,
    /// Set once this VM gave up its ASID for good and `TTBAT` was cleared.
    context_cleared: bool,
}

/// Fixed-size set of unmapped VA ranges to invalidate with one TLB flush.
struct TlbRanges {
    ranges: [(u64, u64); 8],
    len: usize,
    /// Flush the whole ASID, because `ranges` overflowed.
    flush_asid: bool,
}

impl TlbRanges {
    #[inline]
    const fn new() -> Self {
        Self {
            ranges: [(0, 0); 8],
            len: 0,
            flush_asid: false,
        }
    }

    #[inline]
    const fn is_empty(&self) -> bool {
        self.len == 0 && !self.flush_asid
    }

    /// Add `[va, va + range)`, merging it with the previous range if adjacent.
    #[inline]
    fn record(&mut self, va: u64, range: u64) {
        if range == 0 || self.flush_asid {
            return;
        }
        if self.len > 0 {
            let (prev_va, prev_len) = self.ranges[self.len - 1];
            if prev_va.saturating_add(prev_len) == va {
                self.ranges[self.len - 1].1 = prev_len.saturating_add(range);
                return;
            }
        }
        if self.len < self.ranges.len() {
            self.ranges[self.len] = (va, range);
            self.len += 1;
        } else {
            self.flush_asid = true;
        }
    }

    /// Invalidate all recorded ranges in the TLB entries of `asid`.
    fn flush(&self, asid: u16) {
        if self.flush_asid {
            crate::mem::tlbi_aside1os(asid);
        } else {
            crate::mem::tlbi_va_ranges(asid, &self.ranges[..self.len]);
        }
    }
}

/// Stack-resident batch of pending GPU UAT TLB invalidations accumulated across
/// ops in a single `DRM_IOCTL_ASAHI_VM_BIND` call and flushed once on exit.
pub(crate) struct VmTlbBatch {
    tlb: TlbRanges,
    observed_asid: Option<u16>,
    retired_pins: KVec<Arc<kernel::drm::gem::shmem::PinnedSGTable<crate::gem::BoData>>>,
    retired_bos: KVec<ARef<Bo>>,
}

impl VmTlbBatch {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            tlb: TlbRanges::new(),
            observed_asid: None,
            retired_pins: KVec::new(),
            retired_bos: KVec::new(),
        }
    }

    #[inline]
    fn defer_pin(
        &mut self,
        pin: Arc<kernel::drm::gem::shmem::PinnedSGTable<crate::gem::BoData>>,
    ) {
        let _ = self.retired_pins.push(pin, GFP_KERNEL);
    }

    #[inline]
    fn defer_bo(&mut self, bo: ARef<Bo>) {
        let _ = self.retired_bos.push(bo, GFP_KERNEL);
    }

    #[inline]
    fn record(&mut self, asid: Option<u16>, va: u64, range: u64) {
        if range == 0 {
            return;
        }
        if let Some(a) = asid {
            if self.observed_asid.is_some_and(|prev| prev != a) {
                self.tlb.flush_asid = true;
            }
            self.observed_asid = Some(a);
        }
        self.tlb.record(va, range);
    }

    /// Issue one coalesced GPU TLB invalidation for all recorded VA ranges,
    /// then drop any retired shmem SGTable pins so unbound BOs become evictable
    /// only after GPU TLBs have been shot down.
    #[inline]
    pub(crate) fn flush(&mut self, vm: &Vm<'_>) {
        if !self.tlb.is_empty() {
            let live_asid = vm.slots.lookup_vm_asid(vm.vm_id).or(self.observed_asid);
            if let Some(a) = live_asid {
                self.tlb.flush(a);
            }
            self.tlb = TlbRanges::new();
            self.observed_asid = None;
        }
        self.retired_pins.clear();
        self.retired_bos.clear();
    }
}

/// BO and shmem `PinnedSGTable` references detached under `Vm::inner` that MUST
/// be dropped strictly after `Vm::inner` is unlocked.
///
/// Dropping a `PinnedSGTable` or the final `ARef<Bo>` calls `dma_resv_lock()`
/// inside `drm_gem_shmem_put_pages_sgt()`, so dropping them while holding
/// `Vm::inner` would invert lock ordering against callers that hold `dma_resv`.
pub(crate) struct RetiredRefs {
    deferred: KVec<DeferredUnmap>,
    pins: KVec<Arc<kernel::drm::gem::shmem::PinnedSGTable<crate::gem::BoData>>>,
    bos: KVec<ARef<Bo>>,
    dmabuf_snaps: KVec<Arc<KVec<(ARef<Bo>, bool)>>>,
}

impl RetiredRefs {
    #[inline]
    fn new() -> Self {
        Self {
            deferred: KVec::new(),
            pins: KVec::new(),
            bos: KVec::new(),
            dmabuf_snaps: KVec::new(),
        }
    }
}

impl VmInner<'_> {
    /// Returns `true` if the GPU may hold cached translations of this VM.
    ///
    /// An ASID is only ever pinned for a job, after [`Vm::begin_work`] has set
    /// `work_seq` under the `Vm::inner` lock. Before the first job there is
    /// nothing to flush, and since the caller holds the lock, a page-table change
    /// it made is visible before the ASID is pinned and installed. After the last
    /// one, clearing `TTBAT` has flushed the TLB and nothing can refill it.
    ///
    /// Having no ASID right now is not enough. A VM whose ASID was taken by
    /// another one stays installed in `TTBAT` until the new owner replaces it.
    #[inline]
    fn may_be_cached(&self) -> bool {
        self.work_seq != 0 && !self.context_cleared
    }

    /// Flush the TLB after unmapping pages from a VM which has no ASID to target.
    #[inline]
    fn flush_without_asid(&self) {
        if self.may_be_cached() {
            crate::mem::tlbi_vmalle1os();
        }
    }

    /// Unmap/trim all live user mappings overlapping `[addr, end)`.
    ///
    /// When `in_flight_works == 0`, clears PTEs immediately, issues targeted
    /// ASID `TLBI`, and moves removed BO/pin references into `retired` to drop
    /// off-lock. When GPU work is in flight, moves removed ranges to
    /// `deferred_unmaps` until work retires.
    fn detach_overlapping(
        &mut self,
        asid: Option<u16>,
        addr: u64,
        end: u64,
        retired: &mut RetiredRefs,
    ) -> Result {
        self.detach_overlapping_batched(asid, addr, end, None, retired)
    }

    fn detach_overlapping_batched(
        &mut self,
        asid: Option<u16>,
        addr: u64,
        end: u64,
        mut batch: Option<&mut VmTlbBatch>,
        retired: &mut RetiredRefs,
    ) -> Result {
        // Pre-reserve worst-case vector growth BEFORE mutating `self.mappings`
        // or page tables so OOM can never leave torn PTEs or drop BOs under lock.
        let start_idx = self.mappings.partition_point(|m| m.end() <= addr);
        let mut overlap_count = 0usize;
        for m in self.mappings[start_idx..].iter() {
            if m.va >= end {
                break;
            }
            overlap_count += 1;
        }
        if overlap_count == 0 {
            return Ok(());
        }
        self.mappings.reserve(2, GFP_KERNEL)?;
        if self.in_flight_works != 0 {
            self.deferred_unmaps.reserve(overlap_count, GFP_KERNEL)?;
        } else if let Some(ref mut b) = batch {
            b.retired_pins.reserve(overlap_count, GFP_KERNEL)?;
            b.retired_bos.reserve(overlap_count, GFP_KERNEL)?;
        } else {
            retired.pins.reserve(overlap_count, GFP_KERNEL)?;
            retired.bos.reserve(overlap_count, GFP_KERNEL)?;
        }

        let mut idx = start_idx;
        let mut mutated = false;
        let mut touched_dmabuf = false;

        while idx < self.mappings.len() {
            let m_va = self.mappings[idx].va;
            let m_end = self.mappings[idx].end();

            if m_end <= addr {
                idx += 1;
                continue;
            }
            if m_va >= end {
                break;
            }

            mutated = true;
            let overlap_start = addr.max(m_va);
            let overlap_end = end.min(m_end);
            let overlap_len = overlap_end - overlap_start;

            let old = self.mappings.remove(idx).map_err(|_| EINVAL)?;
            if !touched_dmabuf && is_dmabuf_bo(&old.bo) {
                touched_dmabuf = true;
            }

            // Preserve any un-overlapped left prefix.
            if m_va < overlap_start {
                let left_len = overlap_start - m_va;
                kvec_insert(
                    &mut self.mappings,
                    idx,
                    VmMapping {
                        va: m_va,
                        range: left_len,
                        bo: old.bo.clone(),
                        sgt_pin: old.sgt_pin.clone(),
                        bo_offset: old.bo_offset,
                        iommu_prot: old.iommu_prot,
                        single_page: old.single_page,
                    },
                )?;
                idx += 1;
            }

            // Preserve any un-overlapped right suffix.
            if overlap_end < m_end {
                let right_len = m_end - overlap_end;
                let right_bo_offset = if old.single_page {
                    old.bo_offset
                } else {
                    old.bo_offset + (overlap_end - m_va)
                };
                kvec_insert(
                    &mut self.mappings,
                    idx,
                    VmMapping {
                        va: overlap_end,
                        range: right_len,
                        bo: old.bo.clone(),
                        sgt_pin: old.sgt_pin.clone(),
                        bo_offset: right_bo_offset,
                        iommu_prot: old.iommu_prot,
                        single_page: old.single_page,
                    },
                )?;
            }

            if self.in_flight_works == 0 {
                let _ = self.pgtable.unmap_range(overlap_start, overlap_len)?;
                if let Some(ref mut b) = batch {
                    b.defer_pin(old.sgt_pin);
                    b.defer_bo(old.bo);
                } else {
                    let _ = retired.pins.push_within_capacity(old.sgt_pin);
                    let _ = retired.bos.push_within_capacity(old.bo);
                }
            } else {
                self.deferred_unmaps.push(
                    DeferredUnmap {
                        va: overlap_start,
                        range: overlap_len,
                        retire_after_seq: self.work_seq,
                        _sgt_pin: old.sgt_pin,
                        _bo: old.bo,
                    },
                    GFP_KERNEL,
                )?;
            }
        }

        if mutated {
            if self.in_flight_works == 0 {
                // Break-before-make: shoot down cached `nG = 1` GPU UAT TLB
                // entries for this VM's resident ASID before reusing the VA or
                // unpinning backing shmem pages.
                if let Some(ref mut b) = batch {
                    b.record(asid, addr, end - addr);
                } else if let Some(a) = asid {
                    crate::mem::tlbi_va_range(a, addr, end - addr);
                } else {
                    self.flush_without_asid();
                }
            }
            if touched_dmabuf {
                self.dmabuf_stale = true;
            }
        }
        Ok(())
    }

    /// Unmap all deferred ranges that no work in flight can use any more, flush
    /// the TLB once for all of them, and move their references into `retired` to
    /// drop off-lock.
    ///
    /// `resident_asid` looks up the current ASID of this VM. It is called after
    /// the PTEs are gone, so that a job which pins an ASID meanwhile either has
    /// its ASID flushed here or never sees the old PTEs.
    fn drain_deferred(
        &mut self,
        resident_asid: impl FnOnce() -> Option<u16>,
        retired: &mut RetiredRefs,
    ) -> Result {
        if self.deferred_unmaps.is_empty() {
            return Ok(());
        }
        let min_active = self.active_work_seqs.iter().copied().min();
        let mut tlb = TlbRanges::new();
        // An entry that fails to unmap stays queued, and so keeps its pages. The
        // flush below must still cover the ones before it.
        let mut res = Ok(());
        if min_active.is_none() && retired.deferred.is_empty() {
            // Fast OOM-proof full drain: unmap every deferred entry in place,
            // then move the whole vector into `retired` with zero allocation.
            for item in self.deferred_unmaps.iter() {
                tlb.record(item.va, item.range);
                if let Err(e) = self.pgtable.unmap_range(item.va, item.range) {
                    res = Err(e);
                    break;
                }
            }
            if res.is_ok() {
                retired.deferred = core::mem::take(&mut self.deferred_unmaps);
            }
        } else {
            let mut idx = 0usize;
            while idx < self.deferred_unmaps.len() {
                let item = &self.deferred_unmaps[idx];
                if min_active.is_some_and(|min_seq| item.retire_after_seq >= min_seq) {
                    idx += 1;
                    continue;
                }
                if retired.deferred.reserve(1, GFP_KERNEL).is_err() {
                    // Leave remaining entries queued rather than dropping a
                    // `PinnedSGTable` under `Vm::inner`.
                    break;
                }
                tlb.record(item.va, item.range);
                if let Err(e) = self.pgtable.unmap_range(item.va, item.range) {
                    res = Err(e);
                    break;
                }
                if let Ok(item) = self.deferred_unmaps.remove(idx) {
                    let _ = retired.deferred.push_within_capacity(item);
                }
            }
        }
        let unmapped_any = !tlb.is_empty();
        if unmapped_any {
            match resident_asid() {
                Some(asid) => tlb.flush(asid),
                None => self.flush_without_asid(),
            }
        }
        if unmapped_any && self.in_flight_works == 0 {
            if self.dmabuf_stale && !self.dmabuf_bos.is_empty() {
                if retired.dmabuf_snaps.reserve(1, GFP_NOWAIT).is_ok() {
                    if let Ok(empty) = Arc::new(KVec::new(), GFP_NOWAIT) {
                        let old = core::mem::replace(&mut self.dmabuf_bos, empty);
                        let _ = retired.dmabuf_snaps.push_within_capacity(old);
                    }
                }
            }
        }
        res
    }

    fn rebuild_dmabuf_bos(&mut self, retired: &mut RetiredRefs) -> Result {
        let mut raw_list: KVec<(usize, ARef<Bo>, bool)> = KVec::new();
        for m in self.mappings.iter() {
            if !is_dmabuf_bo(&m.bo) {
                continue;
            }
            let writable = (m.iommu_prot & bindings::IOMMU_WRITE) != 0;
            // SAFETY: `m.bo` is a valid live GEM object.
            let resv_key = unsafe { (*m.bo.as_raw()).resv as usize };
            raw_list.push((resv_key, m.bo.clone(), writable), GFP_KERNEL)?;
        }
        raw_list.sort_unstable_by_key(|entry| entry.0);
        let mut dedup: KVec<(ARef<Bo>, bool)> = KVec::with_capacity(raw_list.len(), GFP_KERNEL)?;
        let mut prev_key = 0usize;
        for (key, bo, writable) in raw_list {
            if !dedup.is_empty() && key == prev_key {
                if let Some(last) = dedup.last_mut() {
                    last.1 |= writable;
                }
            } else {
                prev_key = key;
                dedup.push((bo, writable), GFP_KERNEL)?;
            }
        }
        retired.dmabuf_snaps.reserve(1, GFP_KERNEL)?;
        let old = core::mem::replace(&mut self.dmabuf_bos, Arc::new(dedup, GFP_KERNEL)?);
        let _ = retired.dmabuf_snaps.push_within_capacity(old);
        self.dmabuf_stale = false;
        Ok(())
    }
}

/// A few VA spans that cover every kernel-owned range outside the fixed windows.
///
/// Spans only ever grow, so lockless readers may see too large a span but never
/// miss a range recorded before. An address outside all of them is not
/// kernel-owned; one inside must be checked against the exact ranges.
struct ExclusionSpans {
    /// `(start, end)` of each span, with `end == 0` from the first unused one on.
    spans: [(AtomicU64, AtomicU64); 8],
}

impl ExclusionSpans {
    const fn new() -> Self {
        Self {
            spans: [const { (AtomicU64::new(0), AtomicU64::new(0)) }; 8],
        }
    }

    /// Cover `[start, end)`. Callers must serialize through the `Vm::inner` lock.
    fn record(&self, start: u64, end: u64) {
        let mut nearest = None;
        for span in self.spans.iter() {
            let s_start = span.0.load(Ordering::Relaxed);
            let s_end = span.1.load(Ordering::Relaxed);
            let gap = if s_end == 0 {
                // Prefer an unused span to covering a gap between two ranges.
                1
            } else {
                start.saturating_sub(s_end).max(s_start.saturating_sub(end))
            };
            if nearest.is_none_or(|(best, _, _)| gap < best) {
                nearest = Some((gap, span, s_end == 0));
            }
            if s_end == 0 {
                break;
            }
        }
        let Some((_, span, unused)) = nearest else {
            return;
        };
        if unused {
            // Publishing `end` makes the span visible, so it goes last.
            span.0.store(start, Ordering::Relaxed);
            span.1.store(end, Ordering::Release);
        } else {
            span.0.fetch_min(start, Ordering::Release);
            span.1.fetch_max(end, Ordering::Release);
        }
    }

    /// Returns `true` if `[start, end)` overlaps any span.
    #[inline]
    fn overlaps(&self, start: u64, end: u64) -> bool {
        for (s_start, s_end) in self.spans.iter() {
            let s_end = s_end.load(Ordering::Acquire);
            if s_end == 0 {
                break;
            }
            if start < s_end && end > s_start.load(Ordering::Acquire) {
                return true;
            }
        }
        false
    }
}

/// State of a [`Vm`] that a new job needs, read once by [`Vm::begin_work`].
pub(crate) struct VmWorkState {
    /// PRIME-exported/imported `dma_buf` BOs mapped in the VM.
    pub(crate) dmabuf_bos: Arc<KVec<(ARef<Bo>, bool)>>,
    pub(crate) has_operand_pool: bool,
    pub(crate) has_render_pools: bool,
    /// The VM has a unified operand pool mapped.
    pub(crate) has_unified_operand: bool,
    /// The pages for the next unified operand pool are already allocated.
    has_spare_operand_pages: bool,
    /// `(count, size)` of the spare TVB blocks which are not allocated yet.
    missing_tvb_blocks: (usize, usize),
}

/// Name and process ID of the process that created a [`Vm`].
pub(crate) struct VmOwner {
    comm: [u8; bindings::TASK_COMM_LEN as usize],
    tgid: i32,
}

impl VmOwner {
    fn current() -> Self {
        let task = kernel::current!();
        let leader = task.group_leader();
        let mut comm = [0u8; bindings::TASK_COMM_LEN as usize];
        // SAFETY: `leader` is a live task and `comm` is a fixed-size array embedded in
        // `task_struct`. A concurrent rename can at worst tear the diagnostic string.
        let src = unsafe { core::ptr::addr_of!((*leader.as_ptr()).comm).read_volatile() };
        for (dst, c) in comm.iter_mut().zip(src.iter()) {
            *dst = *c as u8;
        }
        Self {
            comm,
            tgid: task.tgid(),
        }
    }
}

impl kernel::fmt::Display for VmOwner {
    fn fmt(&self, f: &mut kernel::fmt::Formatter<'_>) -> kernel::fmt::Result {
        for &c in self.comm.iter().take_while(|&&c| c != 0) {
            let c = if c.is_ascii_graphic() { c as char } else { '?' };
            core::fmt::Write::write_char(f, c)?;
        }
        write!(f, "[{}]", self.tgid)
    }
}

/// Per-client GPU virtual memory address space owning a single live 16 KiB
/// [`UatPageTable`] bound to the device's `'drm` registration lifetime.
#[pin_data(PinnedDrop)]
pub(crate) struct Vm<'drm> {
    vm_id: u32,
    /// Process that created this VM, for hang and fault reports.
    owner: VmOwner,
    uat_cfg: UatConfig,
    kernel_start: u64,
    kernel_end: u64,
    /// Physical address of the root of `VmInner::pgtable`, which never changes.
    root_phys: u64,
    /// Physical address of the root of `VmInner::upper_pgtable`, if there is one.
    upper_root_phys: Option<u64>,
    /// Per-VM upper bound of the kernel-owned bottom compact render aperture
    /// (`COMPACT_DYNAMIC_BASE + compact_size`, i.e., `0x10_0400_0000` on `G16*`
    /// and `0x10_0800_0000` on `G17P`, matching Mesa's `context_heap` base).
    compact_reserved_end: u64,
    slots: Arc<MmuSlots>,
    sgx: Arc<crate::driver::SgxIoMem<'drm>>,
    power: Arc<crate::power::PowerController>,
    /// Covers the kernel/alias/overflow allocations outside the static excluded
    /// windows, so that [`Self::is_valid_user_range`] rarely needs the lock.
    extra_exclusions: ExclusionSpans,
    /// Resident bytes backed by driver-owned `KernelPage` regions in this VM.
    kernel_pool_bytes: AtomicU64,
    /// Resident pages in evictable regions (what the shrinker could free).
    evictable_pages: AtomicU64,
    /// Notified when a BO that this VM may have mapped is exported.
    export_watch: Arc<ExportWatch>,
    /// Set when the shrinker evicts a region; cleared by [`Self::repopulate_evicted`].
    has_evicted: AtomicBool,
    /// Set once the GPU holds no more state for this closed VM, so that its ASID
    /// can be cleared without further synchronization.
    gpu_state_retired: AtomicBool,
    #[pin]
    inner: Mutex<VmInner<'drm>>,
}

impl<'drm> Vm<'drm> {
    /// Validate `kernel_start..kernel_end` against `uat_cfg` and construct a new live [`Vm`].
    pub(crate) fn new(
        dev: &'drm Device<Bound>,
        slots: Arc<MmuSlots>,
        sgx: Arc<crate::driver::SgxIoMem<'drm>>,
        power: Arc<crate::power::PowerController>,
        uat_cfg: UatConfig,
        kernel_start: u64,
        kernel_end: u64,
    ) -> Result<Arc<Self>> {
        let mask = uat::PAGE_OFFSET_MASK;
        if (kernel_start & mask) != 0
            || (kernel_end & mask) != 0
            || kernel_start < uat_cfg.vm_start
            || kernel_end > uat_cfg.vm_end
            || kernel_end <= kernel_start
            || (kernel_end - kernel_start) < uat_cfg.vm_kernel_min_size
        {
            return Err(EINVAL);
        }
        if let Some((res_base, res_size)) = uat_cfg.reserved_user_va {
            let res_end = res_base.saturating_add(res_size);
            if kernel_start < res_end && kernel_end > res_base {
                return Err(EINVAL);
            }
        }

        let vm_id = slots.alloc_vm_id()?;
        let mut pgtable = UatPageTable::new(dev, uat_cfg.ias, uat_cfg.oas)?;
        let upper_pgtable = match uat_cfg.upper_root {
            UpperRootPolicy::PerVmUpperTable { .. } => {
                Some(UatPageTable::new(dev, uat_cfg.ias, uat_cfg.oas)?)
            }
            _ => None,
        };
        let dummy_unk_page = if let Some(unk_va) = uat_cfg.dummy_unk_page_va {
            let page = KernelPage::alloc_zeroed()?;
            let prot = user_leaf_iommu_prot(true, true).ok_or(EINVAL)?;
            pgtable.map_range(unk_va, page.phys(), uat::PAGE_SIZE as u64, prot)?;
            Some(page)
        } else {
            None
        };

        let kernel_va = VaAllocator::new(kernel_start, kernel_end - kernel_start)?;
        let compact_size = if uat_cfg.compact_dynamic_size == 0 {
            COMPACT_DYNAMIC_SIZE_LOW_KERNEL
        } else if kernel_start >= TVB_CONTEXT_LIMIT {
            uat_cfg.compact_dynamic_size
        } else {
            COMPACT_DYNAMIC_SIZE_LOW_KERNEL
        };
        let compact_reserved_end = COMPACT_DYNAMIC_BASE + compact_size;
        let compact_va = VaAllocator::new(COMPACT_DYNAMIC_BASE, compact_size)?;
        let compact_high_va =
            if uat_cfg.has_compact_high_overflow && kernel_start >= TVB_CONTEXT_LIMIT {
                Some(VaAllocator::new(
                    COMPACT_HIGH_OVERFLOW_BASE,
                    COMPACT_HIGH_OVERFLOW_SIZE,
                )?)
            } else {
                None
            };
        let dummy_bytes = if dummy_unk_page.is_some() {
            uat::PAGE_SIZE as u64
        } else {
            0
        };
        let dmabuf_bos = Arc::new(KVec::new(), GFP_KERNEL)?;
        let export_watch = ExportWatch::new()?;
        let root_phys = pgtable.root_phys();
        let upper_root_phys = upper_pgtable.as_ref().map(|pt| pt.root_phys());

        Arc::pin_init(
            try_pin_init!(Self {
                vm_id,
                owner: VmOwner::current(),
                uat_cfg,
                kernel_start,
                kernel_end,
                root_phys,
                upper_root_phys,
                compact_reserved_end,
                slots,
                sgx,
                power,
                extra_exclusions: ExclusionSpans::new(),
                kernel_pool_bytes: AtomicU64::new(dummy_bytes),
                evictable_pages: AtomicU64::new(0),
                export_watch,
                has_evicted: AtomicBool::new(false),
                gpu_state_retired: AtomicBool::new(false),
                inner <- new_mutex!(VmInner {
                    pgtable,
                    upper_pgtable,
                    _dummy_unk_page: dummy_unk_page,
                    kernel_va,
                    compact_va,
                    compact_high_va,
                    compact_high_allocs: KVec::new(),
                    kernel_regions: KVec::new(),
                    upper_regions: KVec::new(),
                    aliased_render_ranges: KVec::new(),
                    upper_aliased_ranges: KVec::new(),
                    operand_pool: None,
                    unified_operand_key: None,
                    spare_operand_pages: None,
                    spare_tvb: SpareTvbBlocks::new(),
                    render_pools: None,
                    render_pb_slot: None,
                    compute_scratch: None,
                    mappings: KVec::new(),
                    deferred_unmaps: KVec::new(),
                    dmabuf_bos,
                    dmabuf_stale: false,
                    in_flight_works: 0,
                    work_seq: 0,
                    active_work_seqs: KVec::new(),
                    context_cleared: false,
                }),
            }),
            GFP_KERNEL,
        )
    }

    /// Globally unique VM identifier returned to userspace.
    #[inline]
    pub(crate) const fn id(&self) -> u32 {
        self.vm_id
    }

    /// Process that created this VM.
    #[inline]
    pub(crate) fn owner(&self) -> &VmOwner {
        &self.owner
    }

    /// Borrow the mapped SGX MMIO bank for control-channel cache flushes.
    #[inline]
    pub(crate) fn sgx(&self) -> &crate::driver::SgxIoMem<'drm> {
        &self.sgx
    }

    /// Borrow the device power controller for runtime-PM-guarded teardown.
    #[inline]
    pub(crate) fn power(&self) -> &Arc<crate::power::PowerController> {
        &self.power
    }

    /// Lower bound of this VM's kernel-reserved GPU VA range.
    #[inline]
    pub(crate) const fn kernel_start(&self) -> u64 {
        self.kernel_start
    }

    /// Exclusive upper bound of this VM's kernel-reserved GPU VA range.
    #[inline]
    pub(crate) const fn kernel_end(&self) -> u64 {
        self.kernel_end
    }

    /// `(asid, generation)` of the unified operand pool mapped into this VM.
    pub(crate) fn unified_operand_key(&self) -> Option<(u16, u64)> {
        self.inner.lock().unified_operand_key
    }

    /// Record which unified operand pool is mapped into this VM.
    pub(crate) fn set_unified_operand_key(&self, key: Option<(u16, u64)>) {
        let unused = {
            let mut inner = self.inner.lock();
            inner.unified_operand_key = key;
            if key.is_some() {
                inner.spare_operand_pages.take()
            } else {
                None
            }
        };
        // Set only if two threads prepared the first job of this VM at once.
        drop(unused);
    }

    /// Take the pages set aside by [`Self::prealloc_unified_operand`], if any.
    pub(crate) fn take_spare_operand_pages(&self) -> Option<UnifiedOperandPages> {
        self.inner.lock().spare_operand_pages.take()
    }

    /// Allocate the pages of a unified operand pool if this VM had none according
    /// to `state`.
    ///
    /// A pool is well over 100 MiB. Allocating and zeroing it takes long enough
    /// to stall every other client if it is left until the firmware lock is held.
    fn prealloc_unified_operand(&self, state: &VmWorkState) -> Result {
        let OperandPoolSpec::DeviceSharedUnified {
            pool_base_va,
            state_size,
            stage,
            ..
        } = self.slots.operand_pool
        else {
            return Ok(());
        };
        if state.has_unified_operand || state.has_spare_operand_pages {
            return Ok(());
        }
        let pages = UnifiedOperandPages::alloc(pool_base_va, state_size, &stage)?;
        // Declared after `pages`, so that these are freed off-lock if another
        // thread was faster.
        let mut inner = self.inner.lock();
        if inner.unified_operand_key.is_none() && inner.spare_operand_pages.is_none() {
            inner.spare_operand_pages = Some(pages);
        }
        Ok(())
    }

    /// Set how many TVB blocks of `block_size` bytes to have ready for this VM's
    /// next mid-render growth. They are allocated along with the following jobs.
    pub(crate) fn set_spare_tvb_blocks(&self, want: usize, block_size: usize) {
        let mut inner = self.inner.lock();
        inner.spare_tvb.want = want;
        inner.spare_tvb.block_size = block_size;
    }

    /// Take all TVB blocks set aside by [`Self::prealloc_tvb_blocks`].
    pub(crate) fn take_spare_tvb_blocks(&self) -> KVec<TvbBlockPages> {
        let blocks = core::mem::replace(&mut self.inner.lock().spare_tvb.blocks, KVec::new());
        let pages: usize = blocks.iter().map(TvbBlockPages::num_pages).sum();
        self.evictable_pages
            .fetch_sub(pages as u64, Ordering::Relaxed);
        blocks
    }

    /// Allocate some of the spare TVB blocks that this VM had missing according to
    /// `state`. On failure, growing the pool has to allocate them instead.
    fn prealloc_tvb_blocks(&self, state: &VmWorkState) -> Result {
        let (missing, size) = state.missing_tvb_blocks;
        if missing == 0 || size == 0 {
            return Ok(());
        }
        let count = missing.min((SPARE_TVB_BYTES_PER_JOB / size).max(1));
        let mut new = KVec::with_capacity(count, GFP_KERNEL)?;
        for _ in 0..count {
            new.push(TvbBlockPages::alloc(size)?, GFP_KERNEL)?;
        }
        // Declared after `new`, so that what other threads made redundant is freed
        // off-lock.
        let mut inner = self.inner.lock();
        let spare = &mut inner.spare_tvb;
        if spare.block_size != size {
            return Ok(());
        }
        spare.blocks.reserve(count, GFP_KERNEL)?;
        while spare.missing() != 0 {
            let Some(block) = new.pop() else {
                break;
            };
            // Counted first, as the shrinker subtracts what it finds in the list.
            self.evictable_pages
                .fetch_add(block.num_pages() as u64, Ordering::Relaxed);
            let _ = spare.blocks.push_within_capacity(block);
        }
        Ok(())
    }

    /// Reserve an exact VA range `[va, va + size)` inside this VM's kernel window.
    pub(crate) fn alloc_kernel_va_at(&self, va: u64, size: u64) -> Result {
        let end = va.checked_add(size).ok_or(EINVAL)?;
        if va < self.kernel_start || end > self.kernel_end {
            return Err(EINVAL);
        }
        self.inner.lock().kernel_va.alloc_fixed(va, size)
    }

    /// Optional physical address of the per-VM upper root (`TTBAT[asid].ttb1`, M5 `G17G`).
    #[inline]
    pub(crate) const fn upper_root_phys(&self) -> Option<u64> {
        self.upper_root_phys
    }

    /// Returns `true` if this VM reserves `[COMPACT_RESERVED_START, self.compact_reserved_end)`
    /// inside its low user UAT page table for kernel render metadata/TVB pools.
    #[inline]
    fn reserves_low_compact_window(&self) -> bool {
        !matches!(
            self.uat_cfg.upper_root,
            UpperRootPolicy::PerVmUpperTable { .. }
        ) && self.uat_cfg.compact_dynamic_size != 0
    }

    /// Resident bytes of driver-owned `KernelPage` pools in this VM.
    #[inline]
    pub(crate) fn kernel_pool_bytes(&self) -> u64 {
        self.kernel_pool_bytes.load(Ordering::Relaxed)
    }

    /// Account `pages` resident pages entering a primary-table region.
    fn account_pages_added(&self, evictable: bool, pages: usize) {
        let bytes = (pages * uat::PAGE_SIZE) as u64;
        self.kernel_pool_bytes.fetch_add(bytes, Ordering::Relaxed);
        if evictable {
            self.evictable_pages
                .fetch_add(pages as u64, Ordering::Relaxed);
        }
    }

    /// Account `pages` resident pages leaving a primary-table region.
    fn account_pages_removed(&self, evictable: bool, pages: usize) {
        let bytes = (pages * uat::PAGE_SIZE) as u64;
        self.kernel_pool_bytes.fetch_sub(bytes, Ordering::Relaxed);
        if evictable {
            self.evictable_pages
                .fetch_sub(pages as u64, Ordering::Relaxed);
        }
    }

    /// Shrinker: if this VM has no work in flight, free its spare TVB blocks, then
    /// unmap and free the backing of evictable regions until about `budget` pages
    /// are freed, keeping the regions and their VA. Returns the number of pages freed.
    ///
    /// Runs in reclaim context: try-locks only, no allocation.
    fn evict_idle(&self, budget: u64) -> u64 {
        let Some(mut guard) = self.inner.try_lock() else {
            return 0;
        };
        if guard.in_flight_works != 0 {
            return 0;
        }
        let VmInner {
            pgtable,
            kernel_regions,
            spare_tvb,
            ..
        } = &mut *guard;

        // These were never mapped, so there is nothing to flush.
        let mut spare_freed = 0u64;
        while spare_freed < budget {
            let Some(block) = spare_tvb.blocks.pop() else {
                break;
            };
            spare_freed += block.num_pages() as u64;
        }
        self.evictable_pages
            .fetch_sub(spare_freed, Ordering::Relaxed);
        let budget = budget.saturating_sub(spare_freed);

        let resident = |r: &&mut KernelRegion| r.evictable && !r.pages.is_empty();

        // Break before make: unmap, flush the TLB, and only then free.
        let mut unmapped = 0u64;
        for reg in kernel_regions.iter_mut().filter(resident) {
            if unmapped >= budget {
                break;
            }
            let _ = pgtable.unmap_range(reg.va, reg.size);
            unmapped += reg.pages.len() as u64;
        }
        if unmapped == 0 {
            return spare_freed;
        }
        match self.slots.try_lookup_vm_asid(self.vm_id) {
            Some(asid) => crate::mem::tlbi_aside1os(asid),
            None => crate::mem::tlbi_vmalle1os(),
        }
        // The walk above unmapped the first resident regions in list order;
        // free exactly those. `clear()` keeps the page vector's capacity.
        let mut freed = 0u64;
        for reg in kernel_regions.iter_mut().filter(resident) {
            if freed >= unmapped {
                break;
            }
            freed += reg.pages.len() as u64;
            reg.pages.clear();
        }
        self.account_pages_removed(true, freed as usize);
        self.has_evicted.store(true, Ordering::Release);
        spare_freed + freed
    }

    /// Allocate and map fresh zeroed pages for one evicted region.
    fn populate_region(pgtable: &mut UatPageTable<'_>, reg: &mut KernelRegion) -> Result {
        let iommu_prot = user_leaf_iommu_prot(true, true).ok_or(EINVAL)?;
        for _ in 0..(reg.size as usize / uat::PAGE_SIZE) {
            let page = KernelPage::alloc_zeroed()?;
            if (page.phys() & !uat::PTE_ADDR_MASK) != 0 {
                return Err(ERANGE);
            }
            // Eviction kept the vector's capacity.
            reg.pages.push_within_capacity(page).map_err(|_| ENOMEM)?;
        }
        crate::mem::dmb_oshst();
        let mut va = reg.va;
        for page in reg.pages.iter() {
            pgtable.map_range(va, page.phys(), uat::PAGE_SIZE as u64, iommu_prot)?;
            va += uat::PAGE_SIZE as u64;
        }
        Ok(())
    }

    /// Map fresh zeroed pages into every region the shrinker evicted, and set
    /// aside the pages for a unified operand pool if the job will need one, and
    /// for the next growth of the TVB pool.
    ///
    /// Called at job creation with the job's work guard held, so the shrinker
    /// leaves this VM alone until the job retires. The caller must not hold the
    /// firmware lock.
    pub(crate) fn repopulate_evicted(&self, state: &VmWorkState) -> Result {
        self.prealloc_unified_operand(state)?;
        let _ = self.prealloc_tvb_blocks(state);
        if !self.has_evicted.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut guard = self.inner.lock();
        let VmInner {
            pgtable,
            kernel_regions,
            ..
        } = &mut *guard;
        let mut failed = None;
        for (idx, reg) in kernel_regions.iter_mut().enumerate() {
            if !reg.evictable || !reg.pages.is_empty() {
                continue;
            }
            if let Err(e) = Self::populate_region(pgtable, reg) {
                let _ = pgtable.unmap_range(reg.va, reg.size);
                failed = Some((idx, e));
                break;
            }
            self.account_pages_added(true, reg.pages.len());
        }
        // Flush like every other path that installs PTEs in a live VM; on
        // failure this also precedes freeing the partly populated region.
        match self.slots.lookup_vm_asid(self.vm_id) {
            Some(asid) => crate::mem::tlbi_aside1os(asid),
            None if failed.is_some() => crate::mem::tlbi_vmalle1os(),
            None => {}
        }
        if let Some((idx, e)) = failed {
            kernel_regions[idx].pages.clear();
            return Err(e);
        }
        self.has_evicted.store(false, Ordering::Release);
        Ok(())
    }

    #[inline]
    fn is_in_static_excluded_window(&self, va: u64, end: u64) -> bool {
        (va >= self.kernel_start && end <= self.kernel_end)
            || (self.reserves_low_compact_window()
                && va >= COMPACT_RESERVED_START
                && end <= self.compact_reserved_end)
            || self
                .uat_cfg
                .reserved_user_va
                .is_some_and(|(rb, rs)| va >= rb && end <= rb.saturating_add(rs))
    }

    #[inline]
    fn note_extra_exclusion_if_needed(&self, va: u64, len: u64) {
        let end = va.saturating_add(len);
        if !self.is_in_static_excluded_window(va, end) {
            self.extra_exclusions.record(va, end);
        }
    }

    /// Validate that a single userspace GPU virtual address (e.g. a submit
    /// control stream, sampler heap, depth/stencil target, or helper buffer)
    /// falls inside the user-controlled VA space and never points into kernel-
    /// reserved regions (including `compact_high_va` TVB overflow blocks).
    #[inline]
    pub(crate) fn is_valid_user_va(&self, va: u64) -> bool {
        va.checked_add(1)
            .is_some_and(|end| self.is_valid_user_range(va, end))
    }

    /// Check that the non-empty half-open user GPU VA range `[start, end)` lies
    /// entirely inside user space and touches no kernel-owned range.
    pub(crate) fn is_valid_user_range(&self, start: u64, end: u64) -> bool {
        if end <= start || !self.is_outside_static_windows(start, end) {
            return false;
        }
        if !self.extra_exclusions.overlaps(start, end) {
            return true;
        }
        let inner = self.inner.lock();
        !(inner
            .kernel_regions
            .iter()
            .any(|r| start < r.va.saturating_add(r.size) && end > r.va)
            || inner
                .aliased_render_ranges
                .iter()
                .any(|&(r_va, r_len)| start < r_va.saturating_add(r_len) && end > r_va)
            || inner
                .compact_high_allocs
                .iter()
                .any(|&(c_va, c_len)| start < c_va.saturating_add(c_len) && end > c_va))
    }

    /// Returns `true` if `[start, end)` is inside the VA space of this chip and
    /// disjoint from the kernel window, any chip-reserved user VA range, and the
    /// low compact render aperture when owned by the kernel in `ttb0`.
    #[inline]
    fn is_outside_static_windows(&self, start: u64, end: u64) -> bool {
        if start < self.uat_cfg.vm_start || end > self.uat_cfg.vm_end {
            return false;
        }
        if start < self.kernel_end && end > self.kernel_start {
            return false;
        }
        if let Some((res_base, res_size)) = self.uat_cfg.reserved_user_va {
            if start < res_base.saturating_add(res_size) && end > res_base {
                return false;
            }
        }
        !(self.reserves_low_compact_window()
            && start < self.compact_reserved_end
            && end > COMPACT_RESERVED_START)
    }

    /// Validate that `[addr, addr + range)` is 16 KiB-aligned and passes
    /// [`Self::is_outside_static_windows`], and return its end.
    fn validate_user_range(&self, addr: u64, range: u64) -> Result<u64> {
        let mask = uat::PAGE_OFFSET_MASK;
        if range == 0 || (addr & mask) != 0 || (range & mask) != 0 {
            return Err(EINVAL);
        }
        let end = addr.checked_add(range).ok_or(EINVAL)?;
        if !self.is_outside_static_windows(addr, end) {
            return Err(EINVAL);
        }
        Ok(end)
    }

    /// Live-bind a GEM BO range into this VM's `UatPageTable`.
    pub(crate) fn bind_bo(
        &self,
        dev: &Device<Bound>,
        addr: u64,
        range: u64,
        bo: ARef<Bo>,
        bo_offset: u64,
        flags: u32,
        mut batch: Option<&mut VmTlbBatch>,
    ) -> Result {
        let end = self.validate_user_range(addr, range)?;
        let mask = uat::PAGE_OFFSET_MASK;
        if (bo_offset & mask) != 0 {
            return Err(EINVAL);
        }
        if let Some(owner_vm) = bo.private_vm_id() {
            if owner_vm != self.vm_id {
                return Err(EPERM);
            }
        }

        let read = (flags & uapi::drm_asahi_bind_flags_DRM_ASAHI_BIND_READ) != 0;
        let write = (flags & uapi::drm_asahi_bind_flags_DRM_ASAHI_BIND_WRITE) != 0;
        let single_page = (flags & uapi::drm_asahi_bind_flags_DRM_ASAHI_BIND_SINGLE_PAGE) != 0;
        let iommu_prot = user_leaf_iommu_prot(read, write).ok_or(EINVAL)?;

        let bo_size = bo.size() as u64;
        const MAX_SINGLE_PAGE_RANGE: u64 = 256 * 1024 * 1024;
        if single_page && range > MAX_SINGLE_PAGE_RANGE {
            return Err(EINVAL);
        }
        let required_end = if single_page {
            bo_offset.checked_add(uat::PAGE_SIZE as u64).ok_or(EINVAL)?
        } else {
            bo_offset.checked_add(range).ok_or(EINVAL)?
        };
        if required_end > bo_size {
            return Err(EINVAL);
        }

        // Pin and obtain a reversible DMA scatter-gather table outside the VM mutex
        // so pages automatically unpin when the final VM mapping drops.
        let sgt_pin = Arc::new(bo.pin_sg_table(dev)?, GFP_KERNEL)?;
        let sgt = sgt_pin.as_sg_table(dev)?;
        bo.watch_export(&self.export_watch)?;

        let wait_start = kernel::time::Instant::<kernel::time::Monotonic>::now();
        let mut retired = RetiredRefs::new();
        let mut inner = loop {
            let mut guard = self.inner.lock();
            if guard
                .kernel_regions
                .iter()
                .any(|r| addr < r.va + r.size && end > r.va)
                || guard
                    .aliased_render_ranges
                    .iter()
                    .any(|&(r_va, r_len)| addr < r_va + r_len && end > r_va)
                || guard
                    .compact_high_allocs
                    .iter()
                    .any(|&(c_va, c_len)| addr < c_va + c_len && end > c_va)
            {
                return Err(ENOSPC);
            }
            // `mappings` is sorted and non-overlapping: locate the first entry
            // with `m.end() > addr` in O(log N).
            let first_ov = guard.mappings.partition_point(|m| m.end() <= addr);
            // Treat a repeated map of the exact same BO, offset, and permissions
            // covering [addr, end) as a no-op (Honeykrisp rebinds its RO shadow).
            if let Some(m) = guard.mappings.get(first_ov) {
                if m.va <= addr
                    && end <= m.end()
                    && m.iommu_prot == iommu_prot
                    && m.single_page == single_page
                    && m.bo_offset + (if m.single_page { 0 } else { addr - m.va }) == bo_offset
                    && core::ptr::eq(&*m.bo, &*bo)
                {
                    return Ok(());
                }
            }
            let overlaps_live = guard
                .mappings
                .get(first_ov)
                .is_some_and(|m| m.va < end);
            let overlaps_live_or_deferred = overlaps_live
                || guard
                    .deferred_unmaps
                    .iter()
                    .any(|d| addr < d.va + d.range && end > d.va);
            if guard.in_flight_works == 0 || !overlaps_live_or_deferred {
                if guard.in_flight_works == 0 {
                    guard.drain_deferred(|| self.slots.lookup_vm_asid(self.vm_id), &mut retired)?;
                }
                break guard;
            }
            drop(guard);
            if wait_start.elapsed().as_millis() >= 15_000 {
                return Err(EBUSY);
            }
            kernel::time::delay::fsleep(kernel::time::Delta::from_micros(200));
        };
        let asid = self.slots.lookup_vm_asid(self.vm_id);
        inner.detach_overlapping(asid, addr, end, &mut retired)?;

        let map_res = if single_page {
            let phys = find_sgt_page_phys(sgt, bo_offset)?;
            inner
                .pgtable
                .map_single_page(addr, phys, range, iommu_prot)
        } else {
            map_sgt_range(&mut inner.pgtable, sgt, bo_offset, addr, range, iommu_prot)
        };

        if let Err(e) = map_res {
            let _ = inner.pgtable.unmap_range(addr, range);
            if let Some(a) = self.slots.lookup_vm_asid(self.vm_id).or(asid) {
                crate::mem::tlbi_va_range(a, addr, range);
            }
            return Err(e);
        }

        // Complete break-before-make with a targeted VA+ASID TLB invalidation
        // after installing replacement/additive PTEs into a resident VM.
        // Re-check ASID ownership after mapping so a concurrent `pin_vm_asid()`
        // cannot miss the invalidation.
        let eff_asid = self.slots.lookup_vm_asid(self.vm_id).or(asid);
        if let Some(ref mut b) = batch {
            b.record(eff_asid, addr, range);
        } else if let Some(a) = eff_asid {
            crate::mem::tlbi_va_range(a, addr, range);
        }

        let insert_idx = inner.mappings.partition_point(|m| m.va < addr);
        if let Err(e) = kvec_insert(
            &mut inner.mappings,
            insert_idx,
            VmMapping {
                va: addr,
                range,
                bo,
                sgt_pin,
                bo_offset,
                iommu_prot,
                single_page,
            },
        ) {
            let _ = inner.pgtable.unmap_range(addr, range);
            if let Some(a) = eff_asid {
                crate::mem::tlbi_va_range(a, addr, range);
            }
            return Err(e);
        }

        if is_dmabuf_bo(&inner.mappings[insert_idx].bo) {
            inner.dmabuf_stale = true;
        }
        Ok(())
    }

    /// Unbind any user mappings overlapping `[addr, addr + range)`.
    pub(crate) fn unbind_range(
        &self,
        addr: u64,
        range: u64,
        batch: Option<&mut VmTlbBatch>,
    ) -> Result {
        let end = self.validate_user_range(addr, range)?;
        let asid = self.slots.lookup_vm_asid(self.vm_id);
        let mut retired = RetiredRefs::new();
        let res = {
            let mut inner = self.inner.lock();
            if inner
                .kernel_regions
                .iter()
                .any(|r| addr < r.va + r.size && end > r.va)
                || inner
                    .aliased_render_ranges
                    .iter()
                    .any(|&(r_va, r_len)| addr < r_va + r_len && end > r_va)
            {
                return Err(EPERM);
            }
            inner.detach_overlapping_batched(asid, addr, end, batch, &mut retired)
        };
        drop(retired);
        res
    }

    /// Tear down all user mappings in this VM (called on `VM_DESTROY`).
    pub(crate) fn unmap_all(&self) {
        let asid = self.slots.lookup_vm_asid(self.vm_id);
        let mut retired = RetiredRefs::new();
        {
            let mut inner = self.inner.lock();
            let _ = inner.detach_overlapping(
                asid,
                self.uat_cfg.vm_start,
                self.uat_cfg.vm_end,
                &mut retired,
            );
            let _ = inner.drain_deferred(|| self.slots.lookup_vm_asid(self.vm_id), &mut retired);
        }
        drop(retired);
    }

    /// Unbind every live mapping referencing `bo` in this VM (used on
    /// `DRM_IOCTL_GEM_CLOSE` via [`crate::gem::BoData::close`]).
    ///
    /// Drops `PinnedSGTable` and `ARef<Bo>` off-lock after TLB invalidation so
    /// backing shmem pages unpin and free immediately once the GPU is idle.
    pub(crate) fn unbind_bo(&self, bo: &Bo) -> Result {
        let target_raw = bo.as_raw();
        let asid = self.slots.lookup_vm_asid(self.vm_id);
        let mut retired = RetiredRefs::new();
        let mut retired_pins: KVec<
            Arc<kernel::drm::gem::shmem::PinnedSGTable<crate::gem::BoData>>,
        > = KVec::new();
        let mut retired_bos: KVec<ARef<Bo>> = KVec::new();
        let mut old_dmabuf_snap: Option<Arc<KVec<(ARef<Bo>, bool)>>> = None;

        {
            let mut inner = self.inner.lock();
            if inner.in_flight_works == 0 {
                let _ =
                    inner.drain_deferred(|| self.slots.lookup_vm_asid(self.vm_id), &mut retired);
            }
            let is_dmabuf = is_dmabuf_bo(bo);
            let mut idx = 0usize;
            let mut mutated = false;
            let mut unmapped_count = 0usize;
            let mut single_range: Option<(u64, u64)> = None;

            while idx < inner.mappings.len() {
                if inner.mappings[idx].bo.as_raw() != target_raw {
                    idx += 1;
                    continue;
                }
                if inner.in_flight_works != 0 {
                    if inner.deferred_unmaps.reserve(1, GFP_KERNEL).is_err() {
                        // Leave mapping in place on OOM while work is in flight
                        // rather than unmapping/unpinning under active GPU DMA.
                        idx += 1;
                        continue;
                    }
                    let old = match inner.mappings.remove(idx) {
                        Ok(m) => m,
                        Err(_) => break,
                    };
                    mutated = true;
                    let retire_after_seq = inner.work_seq;
                    let _ = inner.deferred_unmaps.push_within_capacity(DeferredUnmap {
                        va: old.va,
                        range: old.range,
                        retire_after_seq,
                        _sgt_pin: old.sgt_pin,
                        _bo: old.bo,
                    });
                } else {
                    let old = match inner.mappings.remove(idx) {
                        Ok(m) => m,
                        Err(_) => break,
                    };
                    mutated = true;
                    let _ = inner.pgtable.unmap_range(old.va, old.range);
                    unmapped_count += 1;
                    single_range = if unmapped_count == 1 {
                        Some((old.va, old.range))
                    } else {
                        None
                    };
                    let _ = retired_pins.push(old.sgt_pin, GFP_KERNEL);
                    let _ = retired_bos.push(old.bo, GFP_KERNEL);
                }
            }

            if mutated {
                if unmapped_count > 0 {
                    let eff_asid = self.slots.lookup_vm_asid(self.vm_id).or(asid);
                    if let Some(a) = eff_asid {
                        if let Some((va, range)) = single_range {
                            crate::mem::tlbi_va_range(a, va, range);
                        } else {
                            crate::mem::tlbi_aside1os(a);
                        }
                    } else {
                        inner.flush_without_asid();
                    }
                }
                if is_dmabuf {
                    inner.dmabuf_stale = true;
                    if inner.in_flight_works == 0 && !inner.dmabuf_bos.is_empty() {
                        if let Ok(empty) = Arc::new(KVec::new(), GFP_KERNEL) {
                            old_dmabuf_snap =
                                Some(core::mem::replace(&mut inner.dmabuf_bos, empty));
                        }
                    }
                }
            }
        }

        // Drop all BO/pin references strictly after releasing `self.inner` and
        // issuing GPU UAT TLB invalidation.
        drop(old_dmabuf_snap);
        drop(retired_pins);
        drop(retired_bos);
        drop(retired);
        Ok(())
    }

    /// Walk this VM's UAT page table for `va` and return its mapped physical address.
    pub(crate) fn translate(&self, va: u64) -> Option<u64> {
        self.inner.lock().pgtable.translate(va)
    }

    /// Root L0 physical address of this VM's live page table.
    #[inline]
    pub(crate) const fn root_phys(&self) -> u64 {
        self.root_phys
    }

    /// Live count of mapped 16 KiB pages in this VM.
    pub(crate) fn mapped_pages(&self) -> u64 {
        self.inner.lock().pgtable.mapped_pages()
    }

    /// Reserve a page-aligned range inside this VM's `[kernel_start, kernel_end)` window
    /// from the low end (used for the operand pool directory so `directory_va == kernel_start`).
    pub(crate) fn alloc_kernel_va(&self, size: u64, align: u64) -> Result<u64> {
        self.inner
            .lock()
            .kernel_va
            .alloc(size, align, AllocOrder::LowFirst)
    }

    /// Reserve a page-aligned range from the high end of `[kernel_start, kernel_end)`
    /// (used for per-queue preemption save/robustness buffers so they never
    /// displace the operand pool at `kernel_start`).
    pub(crate) fn alloc_kernel_va_high(&self, size: u64, align: u64) -> Result<u64> {
        self.inner
            .lock()
            .kernel_va
            .alloc(size, align, AllocOrder::HighFirst)
    }

    /// Return a kernel-window VA range previously allocated from `kernel_va`.
    pub(crate) fn free_kernel_va(&self, va: u64, size: u64) {
        if size == 0 || va < self.kernel_start || va.saturating_add(size) > self.kernel_end {
            return;
        }
        let _ = self.inner.lock().kernel_va.free(va, size);
    }

    /// Unmap and release a kernel-window region previously created by
    /// [`Self::alloc_and_map_kernel_region`].
    pub(crate) fn unmap_and_free_kernel_region(&self, va: u64, size: usize) {
        if size == 0 || (va & uat::PAGE_OFFSET_MASK) != 0 || (size & (uat::PAGE_SIZE - 1)) != 0 {
            return;
        }
        let Some(end) = va.checked_add(size as u64) else {
            return;
        };
        if va < self.kernel_start || end > self.kernel_end {
            return;
        }
        let asid = self.slots.lookup_vm_asid(self.vm_id);
        let mut inner = self.inner.lock();
        if let Some(pos) = inner
            .kernel_regions
            .iter()
            .position(|r| r.va == va && r.size == size as u64)
        {
            let _ = inner.pgtable.unmap_range(va, size as u64);
            if let Some(a) = asid {
                crate::mem::tlbi_va_range(a, va, size as u64);
            }
            if let Ok(reg) = inner.kernel_regions.remove(pos) {
                self.account_pages_removed(reg.evictable, reg.pages.len());
            }
        }
    }

    /// Reserve a fixed offset inside this VM's `[kernel_start, kernel_end)` window
    /// (used on `G17P`/`G17G` so shared hardware operand banks see invariant VAs
    /// across all ASIDs regardless of whether render or compute runs first).
    pub(crate) fn alloc_kernel_va_fixed(&self, offset: u64, size: u64) -> Result<u64> {
        const DIR_ALIGN: u64 = 0x20_0000;
        let aligned_start = self
            .kernel_start
            .checked_add(DIR_ALIGN - 1)
            .ok_or(EINVAL)?
            & !(DIR_ALIGN - 1);
        let va = aligned_start.checked_add(offset).ok_or(EINVAL)?;
        self.inner.lock().kernel_va.alloc_fixed(va, size)?;
        Ok(va)
    }

    /// Allocate zeroed coherent RAM pages (`size` bytes, 16 KiB-aligned) from
    /// the normal kernel page allocator (never consuming CMA), optionally
    /// initialize them with `init_data`, and map them into this VM at
    /// kernel-reserved `va` (retained for the lifetime of the VM).
    pub(crate) fn alloc_and_map_kernel_region(
        &self,
        dev: &Device<Bound>,
        va: u64,
        size: usize,
        init_data: Option<&[u8]>,
    ) -> Result {
        self.alloc_and_map_kernel_region_inner(dev, va, size, init_data, false, false)
    }

    /// [`Self::alloc_and_map_kernel_region`] for a zero-filled region whose
    /// backing the shrinker may drop while the VM is idle if `evictable`.
    pub(crate) fn alloc_and_map_zeroed_kernel_region(
        &self,
        dev: &Device<Bound>,
        va: u64,
        size: usize,
        evictable: bool,
    ) -> Result {
        self.alloc_and_map_kernel_region_inner(dev, va, size, None, false, evictable)
    }

    /// Allocate, tile `pattern` across all `size` bytes (`size % pattern.len() == 0`),
    /// and map a VM-kernel region at `va`. Used for `BankedFList` operand directories
    /// so every hardware-cached ring cursor maps bijectively onto the VM's unique pages.
    pub(crate) fn alloc_and_map_kernel_region_tiled(
        &self,
        dev: &Device<Bound>,
        va: u64,
        size: usize,
        pattern: &[u8],
    ) -> Result {
        if pattern.is_empty() || (size % pattern.len()) != 0 {
            return Err(EINVAL);
        }
        self.alloc_and_map_kernel_region_inner(dev, va, size, Some(pattern), true, false)
    }

    fn alloc_and_map_kernel_region_inner(
        &self,
        _dev: &Device<Bound>,
        va: u64,
        size: usize,
        init_data: Option<&[u8]>,
        tile: bool,
        evictable: bool,
    ) -> Result {
        if PAGE_SIZE != uat::PAGE_SIZE {
            return Err(EINVAL);
        }
        if size == 0 || (va & uat::PAGE_OFFSET_MASK) != 0 || (size & (uat::PAGE_SIZE - 1)) != 0 {
            return Err(EINVAL);
        }
        let end = va.checked_add(size as u64).ok_or(EINVAL)?;
        if va < self.kernel_start || end > self.kernel_end {
            return Err(EINVAL);
        }
        self.map_new_region(va, size, init_data, tile, evictable)
    }

    /// Allocate `size` bytes of zeroed pages, optionally initialize them from
    /// `init_data`, and map them at the already validated `va` in the primary
    /// page table as a new [`KernelRegion`].
    fn map_new_region(
        &self,
        va: u64,
        size: usize,
        init_data: Option<&[u8]>,
        tile: bool,
        evictable: bool,
    ) -> Result {
        let num_pages = size / uat::PAGE_SIZE;
        let mut pages: KVVec<KernelPage> = KVVec::with_capacity(num_pages, GFP_KERNEL)?;
        let mut phys_addrs: KVVec<u64> = KVVec::with_capacity(num_pages, GFP_KERNEL)?;
        for idx in 0..num_pages {
            let mut page = KernelPage::alloc_zeroed()?;
            let off = idx * uat::PAGE_SIZE;
            if let Some(src) = init_data {
                if tile {
                    let mut p_off = 0usize;
                    while p_off < uat::PAGE_SIZE {
                        let src_off = (off + p_off) % src.len();
                        let chunk = (uat::PAGE_SIZE - p_off).min(src.len() - src_off);
                        page.write_at(p_off, &src[src_off..src_off + chunk])?;
                        p_off += chunk;
                    }
                } else if off < src.len() {
                    let copy_len = (src.len() - off).min(uat::PAGE_SIZE);
                    page.write_at(0, &src[off..off + copy_len])?;
                }
            }
            let phys = page.phys();
            if (phys & !uat::PTE_ADDR_MASK) != 0 {
                return Err(ERANGE);
            }
            pages.push(page, GFP_KERNEL)?;
            phys_addrs.push(phys, GFP_KERNEL)?;
        }
        self.map_region_pages(va, pages, &phys_addrs, evictable, true)
    }

    /// Map `pages`, whose physical addresses are `phys_addrs`, at the already
    /// validated `va` in the primary page table as a new [`KernelRegion`].
    ///
    /// Without `flush`, the caller has to flush the TLB.
    fn map_region_pages(
        &self,
        va: u64,
        pages: KVVec<KernelPage>,
        phys_addrs: &[u64],
        evictable: bool,
        flush: bool,
    ) -> Result {
        let num_pages = pages.len();
        let size = num_pages * uat::PAGE_SIZE;
        crate::mem::dmb_oshst();

        let iommu_prot = user_leaf_iommu_prot(true, true).ok_or(EINVAL)?;
        let asid = if flush {
            self.slots.lookup_vm_asid(self.vm_id)
        } else {
            None
        };
        let mut inner = self.inner.lock();
        inner.kernel_regions.reserve(1, GFP_KERNEL)?;
        map_page_list(&mut inner.pgtable, va, phys_addrs, iommu_prot)?;
        if let Some(a) = asid {
            crate::mem::tlbi_va_range(a, va, size as u64);
        }
        inner.kernel_regions.push(
            KernelRegion {
                va,
                size: size as u64,
                pages,
                evictable,
            },
            GFP_KERNEL,
        )?;
        self.note_extra_exclusion_if_needed(va, size as u64);
        self.account_pages_added(evictable, num_pages);
        Ok(())
    }

    /// Zero `[va, va + len)` inside a previously allocated VM-kernel page
    /// region (used to clear per-slot CDM preemption save areas and robustness
    /// records before slot reuse on `G16S`/`G16C`).
    pub(crate) fn zero_kernel_region(&self, va: u64, len: usize) -> Result {
        if len == 0 {
            return Ok(());
        }
        let end = va.checked_add(len as u64).ok_or(EINVAL)?;
        let mut inner = self.inner.lock();
        let regions = if inner.upper_pgtable.is_some()
            && inner
                .upper_regions
                .iter()
                .any(|r| va >= r.va && end <= r.va.saturating_add(r.size))
        {
            &mut inner.upper_regions
        } else {
            &mut inner.kernel_regions
        };
        for reg in regions.iter_mut() {
            let reg_end = reg.va.saturating_add(reg.size);
            if va >= reg.va && end <= reg_end {
                let mut cur_off = usize::try_from(va - reg.va).map_err(|_| EINVAL)?;
                let mut rem = len;
                while rem > 0 {
                    let page_idx = cur_off / uat::PAGE_SIZE;
                    let page_off = cur_off % uat::PAGE_SIZE;
                    let chunk = (uat::PAGE_SIZE - page_off).min(rem);
                    let page = reg.pages.get_mut(page_idx).ok_or(EFAULT)?;
                    page.zero_range(page_off, chunk)?;
                    cur_off += chunk;
                    rem -= chunk;
                }
                dsb_sy();
                return Ok(());
            }
        }
        Err(EFAULT)
    }

    /// Map an existing list of physical 16 KiB pages into this VM's primary
    /// page table (`pgtable`) at `va` (used for shared device-wide compute
    /// operands and kernel-owned reserved pages such as the CDM STOP drain page).
    pub(crate) fn map_existing_kernel_pages(
        &self,
        va: u64,
        phys_pages: &[u64],
        writable: bool,
    ) -> Result {
        if phys_pages.is_empty() || (va & uat::PAGE_OFFSET_MASK) != 0 {
            return Err(EINVAL);
        }
        let page_u64 = uat::PAGE_SIZE as u64;
        let total = (phys_pages.len() as u64)
            .checked_mul(page_u64)
            .ok_or(EINVAL)?;
        let iommu_prot = user_leaf_iommu_prot(true, writable).ok_or(EINVAL)?;
        let asid = self.slots.lookup_vm_asid(self.vm_id);
        let mut inner = self.inner.lock();
        inner.aliased_render_ranges.reserve(1, GFP_KERNEL)?;
        map_page_list(&mut inner.pgtable, va, phys_pages, iommu_prot)?;
        if let Some(a) = asid {
            crate::mem::tlbi_va_range(a, va, total);
        }
        inner.aliased_render_ranges.push((va, total), GFP_KERNEL)?;
        self.note_extra_exclusion_if_needed(va, total);
        Ok(())
    }

    /// Unmap previously aliased firmware pages from this VM's low page table (`pgtable`).
    pub(crate) fn unmap_existing_kernel_pages(&self, va: u64, size: usize) {
        let asid = self.slots.lookup_vm_asid(self.vm_id);
        let mut inner = self.inner.lock();
        let _ = inner.pgtable.unmap_range(va, size as u64);
        if let Some(pos) = inner
            .aliased_render_ranges
            .iter()
            .position(|&(a, l)| a == va && l == size as u64)
        {
            let _ = inner.aliased_render_ranges.remove(pos);
        }
        if let Some(a) = self.slots.lookup_vm_asid(self.vm_id).or(asid) {
            crate::mem::tlbi_va_range(a, va, size as u64);
        }
    }

    /// Unmap previously aliased firmware pages from this VM's compact render aperture
    /// (`upper_pgtable` + relative alias on `PerVmUpperTable`, or `pgtable` otherwise).
    pub(crate) fn unmap_existing_render_pages(&self, va: u64, size: usize) {
        let asid = self.slots.lookup_vm_asid(self.vm_id);
        let mut inner = self.inner.lock();
        if inner.upper_pgtable.is_some() {
            let rel_va = va.checked_sub(TVB_CONTEXT_BASE);
            if let Some(ref mut upper) = inner.upper_pgtable {
                let _ = upper.unmap_range(va, size as u64);
                if let Some(rva) = rel_va {
                    let _ = upper.unmap_range(rva, size as u64);
                }
            }
            if let Some(pos) = inner
                .upper_aliased_ranges
                .iter()
                .position(|&(a, l)| a == va && l == size as u64)
            {
                let _ = inner.upper_aliased_ranges.remove(pos);
            }
            if let Some(rva) = rel_va {
                if let Some(pos) = inner
                    .upper_aliased_ranges
                    .iter()
                    .position(|&(a, l)| a == rva && l == size as u64)
                {
                    let _ = inner.upper_aliased_ranges.remove(pos);
                }
            }
            if let Some(a) = self.slots.lookup_vm_asid(self.vm_id).or(asid) {
                crate::mem::tlbi_aside1os(a);
            }
            return;
        }
        let _ = inner.pgtable.unmap_range(va, size as u64);
        if let Some(pos) = inner
            .aliased_render_ranges
            .iter()
            .position(|&(a, l)| a == va && l == size as u64)
        {
            let _ = inner.aliased_render_ranges.remove(pos);
        }
        if let Some(a) = self.slots.lookup_vm_asid(self.vm_id).or(asid) {
            crate::mem::tlbi_va_range(a, va, size as u64);
        }
    }

    /// Lazily allocate and map this VM's per-VM compute robustness, CDM flush,
    /// and preemption save-area VA span for Scheduled compute submissions.
    pub(crate) fn ensure_compute_scratch(
        &self,
        dev: &Device<Bound>,
        prof: &crate::hw::ScheduledProfile,
    ) -> Result<(u64, u64, u64)> {
        if let Some(cs) = self.inner.lock().compute_scratch.as_ref() {
            return Ok((cs.save_area_va, cs.robustness_va, cs.cdm_flush_va));
        }
        let page = uat::PAGE_SIZE;
        let base_va = match prof.fixed_save_area_offset {
            Some(off) => self
                .alloc_kernel_va_fixed(off, prof.save_span)
                .or_else(|_| self.alloc_kernel_va_high(prof.save_span, page as u64))?,
            None => self.alloc_kernel_va_high(prof.save_span, page as u64)?,
        };
        let robustness_va = base_va;
        let cdm_flush_va = base_va + 0x4000;
        let save_area_va = base_va + 0x1_0000;
        let init_res: Result = (|| {
            self.alloc_and_map_kernel_region(dev, robustness_va, page, None)?;
            let mut cdm_flush_bytes = [0u8; 12];
            // Bare CDM Barrier (0x600f_ffff) + 8-byte CDM Stream Terminate (0x4000_0000, 0).
            cdm_flush_bytes[0..4].copy_from_slice(&0x600f_ffffu32.to_le_bytes());
            cdm_flush_bytes[4..8].copy_from_slice(&0x4000_0000u32.to_le_bytes());
            self.alloc_and_map_kernel_region(dev, cdm_flush_va, page, Some(&cdm_flush_bytes))?;
            if prof.robustness_extra_page {
                self.alloc_and_map_kernel_region(dev, robustness_va + 0x8000, page, None)?;
            }
            Ok(())
        })();
        if let Err(e) = init_res {
            self.unmap_and_free_kernel_region(robustness_va + 0x8000, page);
            self.unmap_and_free_kernel_region(cdm_flush_va, page);
            self.unmap_and_free_kernel_region(robustness_va, page);
            self.free_kernel_va(base_va, prof.save_span);
            return Err(e);
        }
        let mut inner = self.inner.lock();
        if let Some(cs) = inner.compute_scratch.as_ref() {
            let ret = (cs.save_area_va, cs.robustness_va, cs.cdm_flush_va);
            drop(inner);
            self.unmap_and_free_kernel_region(robustness_va + 0x8000, page);
            self.unmap_and_free_kernel_region(cdm_flush_va, page);
            self.unmap_and_free_kernel_region(robustness_va, page);
            self.free_kernel_va(base_va, prof.save_span);
            return Ok(ret);
        }
        inner.compute_scratch = Some(VmComputeScratch {
            save_area_va,
            robustness_va,
            cdm_flush_va,
            mapped_save_slots: 0,
            save_slot_in_use: 0,
        });
        Ok((save_area_va, robustness_va, cdm_flush_va))
    }

    /// Acquire an exclusive per-VM compute preemption save slot + robustness offset,
    /// lazily mapping its save-area pages on first use.
    pub(crate) fn acquire_compute_save_slot(
        &self,
        dev: &Device<Bound>,
        prof: &crate::hw::ScheduledProfile,
    ) -> Result<(u8, u64, u64)> {
        let limit = prof.save_slot_count.min(64);
        let (slot_idx, save_area_va, robustness_va, need_map_from) = {
            let mut inner = self.inner.lock();
            if inner.compute_scratch.is_none() {
                drop(inner);
                self.ensure_compute_scratch(dev, prof)?;
                inner = self.inner.lock();
            }
            let cs = inner.compute_scratch.as_mut().ok_or(EINVAL)?;
            let mut chosen = None;
            for i in 0..limit {
                if (cs.save_slot_in_use & (1u64 << i)) == 0 {
                    cs.save_slot_in_use |= 1u64 << i;
                    chosen = Some(i);
                    break;
                }
            }
            let idx = chosen.ok_or(EBUSY)?;
            let need_from = if idx >= cs.mapped_save_slots {
                Some(cs.mapped_save_slots)
            } else {
                None
            };
            (idx, cs.save_area_va, cs.robustness_va, need_from)
        };
        if let Some(start) = need_map_from {
            for idx in start..=slot_idx {
                let va = save_area_va + (idx as u64) * prof.save_stride;
                if let Err(e) = self.alloc_and_map_kernel_region(dev, va, prof.save_size, None) {
                    let mut inner = self.inner.lock();
                    if let Some(cs) = inner.compute_scratch.as_mut() {
                        cs.save_slot_in_use &= !(1u64 << slot_idx);
                    }
                    return Err(e);
                }
                let mut inner = self.inner.lock();
                if let Some(cs) = inner.compute_scratch.as_mut() {
                    if cs.mapped_save_slots <= idx {
                        cs.mapped_save_slots = idx + 1;
                    }
                }
            }
        }
        let slot_save_va = save_area_va + (slot_idx as u64) * prof.save_stride;
        let slot_rob_va = robustness_va + (slot_idx as u64) * 0x40;
        Ok((slot_idx as u8, slot_save_va, slot_rob_va))
    }

    /// Release a previously acquired per-VM compute preemption save slot.
    pub(crate) fn release_compute_save_slot(&self, slot_idx: u8) {
        if slot_idx < 64 {
            let mut inner = self.inner.lock();
            if let Some(cs) = inner.compute_scratch.as_mut() {
                cs.save_slot_in_use &= !(1u64 << slot_idx);
            }
        }
    }

    /// Clear any cached per-VM `render_pb_slot` when detaching TVB on ASID eviction.
    pub(crate) fn clear_render_pb_slot(&self) -> Option<u32> {
        self.inner.lock().render_pb_slot.take()
    }

    /// Map an existing list of physical 16 KiB pages into this VM's per-VM upper
    /// page table (`TTBAT[asid].ttb1`), if enabled by [`UpperRootPolicy`].
    pub(crate) fn map_existing_upper_pages(
        &self,
        va: u64,
        phys_pages: &[u64],
        writable: bool,
    ) -> Result {
        if phys_pages.is_empty() || (va & uat::PAGE_OFFSET_MASK) != 0 {
            return Err(EINVAL);
        }
        let page_u64 = uat::PAGE_SIZE as u64;
        let total = (phys_pages.len() as u64)
            .checked_mul(page_u64)
            .ok_or(EINVAL)?;
        let iommu_prot = user_leaf_iommu_prot(true, writable).ok_or(EINVAL)?;
        let asid = self.slots.lookup_vm_asid(self.vm_id);
        let mut inner = self.inner.lock();
        inner.upper_aliased_ranges.reserve(1, GFP_KERNEL)?;
        let Some(ref mut upper) = inner.upper_pgtable else {
            return Err(EINVAL);
        };
        let mut cur_va = va;
        for &phys in phys_pages {
            if let Err(e) = upper.map_range(cur_va, phys, page_u64, iommu_prot) {
                if cur_va > va {
                    let _ = upper.unmap_range(va, cur_va - va);
                }
                return Err(e);
            }
            cur_va += page_u64;
        }
        if let Some(a) = self.slots.lookup_vm_asid(self.vm_id).or(asid) {
            crate::mem::tlbi_aside1os(a);
        }
        inner.upper_aliased_ranges.push((va, total), GFP_KERNEL)?;
        Ok(())
    }

    /// Allocate zeroed coherent RAM pages and map them into this VM's per-VM
    /// upper page table (`TTBAT[asid].ttb1`), optionally also mirroring at
    /// `va - TVB_CONTEXT_BASE` when `also_map_relative` is true.
    /// Return this VM's pinned render PB slot, pairing 1:1 with `asid` below
    /// `max_slots` (`slot = asid - (reserved_boot_asids + 1)`) so firmware's
    /// `(asid, PBState[slot])` binding stays invariant across VM reuse on
    /// `pb_slot_per_render_pair` chips (`G17G`).
    pub(crate) fn render_pb_slot_or_alloc(
        &self,
        asid: u16,
        reserved_boot_asids: u16,
        max_slots: u32,
    ) -> Result<u32> {
        let mut inner = self.inner.lock();
        if let Some(slot) = inner.render_pb_slot {
            return Ok(slot);
        }
        let first_user_asid = u32::from(reserved_boot_asids).saturating_add(1);
        let preferred = u32::from(asid).checked_sub(first_user_asid);
        let mut pb = self.slots.pb_slots().lock();
        let slot = if let Some(p) = preferred {
            if p < max_slots && pb.alloc_exact(p).is_ok() {
                p
            } else {
                pb.alloc_below(max_slots)?
            }
        } else {
            pb.alloc_below(max_slots)?
        };
        inner.render_pb_slot = Some(slot);
        Ok(slot)
    }

    /// Map a tiled upper-root region repeating `pattern` across `size` bytes
    /// by mapping the same `pattern.len() / PAGE_SIZE` pages over and over.
    ///
    /// FIXME: an operand ring must not alias itself, see
    /// [`SharedComputeBacking::alloc_span_tiled`]. The upper-root render pool still
    /// does, because its ring belongs to the VM while the ring position is cached
    /// per ASID: after an ASID change the VM can resume at any position, which only
    /// works while every window of the ring holds the same entries. Giving the ring
    /// its own memory first requires keeping the ring and its position together.
    pub(crate) fn alloc_and_map_upper_region_tiled(
        &self,
        va: u64,
        size: usize,
        pattern: &[u8],
        writable: bool,
        also_map_relative: bool,
    ) -> Result {
        if PAGE_SIZE != uat::PAGE_SIZE
            || size == 0
            || (va & uat::PAGE_OFFSET_MASK) != 0
            || (size & (uat::PAGE_SIZE - 1)) != 0
            || pattern.is_empty()
            || (pattern.len() & (uat::PAGE_SIZE - 1)) != 0
            || (size % pattern.len()) != 0
        {
            return Err(EINVAL);
        }
        let pat_pages = pattern.len() / uat::PAGE_SIZE;
        let num_pages = size / uat::PAGE_SIZE;
        let mut pages: KVVec<KernelPage> = KVVec::with_capacity(pat_pages, GFP_KERNEL)?;
        let mut pat_phys: KVVec<u64> = KVVec::with_capacity(pat_pages, GFP_KERNEL)?;
        for idx in 0..pat_pages {
            let mut page = KernelPage::alloc_zeroed()?;
            let off = idx * uat::PAGE_SIZE;
            page.write_at(0, &pattern[off..off + uat::PAGE_SIZE])?;
            let phys = page.phys();
            if (phys & !uat::PTE_ADDR_MASK) != 0 {
                return Err(ERANGE);
            }
            pages.push(page, GFP_KERNEL)?;
            pat_phys.push(phys, GFP_KERNEL)?;
        }
        dsb_sy();

        let iommu_prot = user_leaf_iommu_prot(true, writable).ok_or(EINVAL)?;
        let asid = self.slots.lookup_vm_asid(self.vm_id);
        let mut inner = self.inner.lock();
        inner.upper_regions.reserve(1, GFP_KERNEL)?;
        if also_map_relative {
            inner.upper_aliased_ranges.reserve(1, GFP_KERNEL)?;
        }
        let Some(ref mut upper) = inner.upper_pgtable else {
            return Err(EINVAL);
        };
        let page_u64 = uat::PAGE_SIZE as u64;
        let mut cur_va = va;
        for idx in 0..num_pages {
            let phys = pat_phys[idx % pat_pages];
            if let Err(e) = upper.map_range(cur_va, phys, page_u64, iommu_prot) {
                if cur_va > va {
                    let _ = upper.unmap_range(va, cur_va - va);
                }
                return Err(e);
            }
            cur_va += page_u64;
        }
        if also_map_relative {
            if let Some(rel_va) = va.checked_sub(TVB_CONTEXT_BASE) {
                let mut cur_rel = rel_va;
                for idx in 0..num_pages {
                    let phys = pat_phys[idx % pat_pages];
                    if let Err(e) = upper.map_range(cur_rel, phys, page_u64, iommu_prot) {
                        if cur_rel > rel_va {
                            let _ = upper.unmap_range(rel_va, cur_rel - rel_va);
                        }
                        let _ = upper.unmap_range(va, size as u64);
                        return Err(e);
                    }
                    cur_rel += page_u64;
                }
                let _ = inner.upper_aliased_ranges.push((rel_va, size as u64), GFP_KERNEL);
            }
        }
        if let Some(a) = self.slots.lookup_vm_asid(self.vm_id).or(asid) {
            crate::mem::tlbi_aside1os(a);
        }
        let _ = inner.upper_regions.push(
            KernelRegion {
                va,
                size: size as u64,
                pages,
                evictable: false,
            },
            GFP_KERNEL,
        );
        Ok(())
    }

    pub(crate) fn alloc_and_map_upper_region(
        &self,
        va: u64,
        size: usize,
        init_data: Option<&[u8]>,
        writable: bool,
        also_map_relative: bool,
    ) -> Result {
        if PAGE_SIZE != uat::PAGE_SIZE
            || size == 0
            || (va & uat::PAGE_OFFSET_MASK) != 0
            || (size & (uat::PAGE_SIZE - 1)) != 0
        {
            return Err(EINVAL);
        }
        let num_pages = size / uat::PAGE_SIZE;
        let mut pages: KVVec<KernelPage> = KVVec::with_capacity(num_pages, GFP_KERNEL)?;
        let mut phys_addrs: KVVec<u64> = KVVec::with_capacity(num_pages, GFP_KERNEL)?;
        for idx in 0..num_pages {
            let mut page = KernelPage::alloc_zeroed()?;
            let off = idx * uat::PAGE_SIZE;
            if let Some(src) = init_data {
                if off < src.len() {
                    let copy_len = (src.len() - off).min(uat::PAGE_SIZE);
                    page.write_at(0, &src[off..off + copy_len])?;
                }
            }
            let phys = page.phys();
            if (phys & !uat::PTE_ADDR_MASK) != 0 {
                return Err(ERANGE);
            }
            pages.push(page, GFP_KERNEL)?;
            phys_addrs.push(phys, GFP_KERNEL)?;
        }
        dsb_sy();

        let iommu_prot = user_leaf_iommu_prot(true, writable).ok_or(EINVAL)?;
        let asid = self.slots.lookup_vm_asid(self.vm_id);
        let mut inner = self.inner.lock();
        inner.upper_regions.reserve(1, GFP_KERNEL)?;
        if also_map_relative {
            inner.upper_aliased_ranges.reserve(1, GFP_KERNEL)?;
        }
        let Some(ref mut upper) = inner.upper_pgtable else {
            return Err(EINVAL);
        };
        let page_u64 = uat::PAGE_SIZE as u64;
        let mut cur_va = va;
        for &phys in phys_addrs.iter() {
            if let Err(e) = upper.map_range(cur_va, phys, page_u64, iommu_prot) {
                if cur_va > va {
                    let _ = upper.unmap_range(va, cur_va - va);
                }
                return Err(e);
            }
            cur_va += page_u64;
        }
        if also_map_relative {
            if let Some(rel_va) = va.checked_sub(TVB_CONTEXT_BASE) {
                let mut cur_rel = rel_va;
                for &phys in phys_addrs.iter() {
                    if let Err(e) = upper.map_range(cur_rel, phys, page_u64, iommu_prot) {
                        if cur_rel > rel_va {
                            let _ = upper.unmap_range(rel_va, cur_rel - rel_va);
                        }
                        let _ = upper.unmap_range(va, size as u64);
                        return Err(e);
                    }
                    cur_rel += page_u64;
                }
                inner
                    .upper_aliased_ranges
                    .push((rel_va, size as u64), GFP_KERNEL)?;
            }
        }
        if let Some(a) = self.slots.lookup_vm_asid(self.vm_id).or(asid) {
            crate::mem::tlbi_aside1os(a);
        }
        inner.upper_regions.push(
            KernelRegion {
                va,
                size: size as u64,
                pages,
                evictable: false,
            },
            GFP_KERNEL,
        )?;
        self.kernel_pool_bytes
            .fetch_add(size as u64, Ordering::Relaxed);
        Ok(())
    }

    /// Reserve a page-aligned range inside the 4 GiB compact render aperture
    /// (`0x10_0000_0000..0x11_0000_0000`) for tilemap, TPC, or TVB growth blocks.
    ///
    /// Allocates first from the kernel's low compact sub-arena, then falls back
    /// to `kernel_va` (on `G16` VMs where `kernel_start..kernel_end` lies inside
    /// the 4 GiB compact aperture) or the unmapped top of the 4 GiB compact
    /// aperture (`0x10_c000_0000..0x11_0000_0000`, verified disjoint from user
    /// mappings, on `G17P` VMs whose `kernel_start` lies near 4 TiB).
    pub(crate) fn alloc_compact_va(&self, size: u64, align: u64) -> Result<u64> {
        self.alloc_compact_va_order(size, align, AllocOrder::LowFirst)
    }

    /// Reserve a page-aligned range for dynamic TVB growth blocks from the TOP
    /// (`AllocOrder::HighFirst`) of the compact render sub-arena so grown TVB
    /// block VAs cached per `pb_slot` never collide with `LowFirst` per-VM
    /// `RenderScratchCache` (`ring_va` / `tpc_va`) allocations during ASID reattach.
    pub(crate) fn alloc_compact_tvb_va(&self, size: u64, align: u64) -> Result<u64> {
        self.alloc_compact_va_order(size, align, AllocOrder::HighFirst)
    }

    fn alloc_compact_va_order(&self, size: u64, align: u64, order: AllocOrder) -> Result<u64> {
        let mut guard = self.inner.lock();
        let inner = &mut *guard;
        if let Ok(va) = inner.compact_va.alloc(size, align, order) {
            return Ok(va);
        }
        if self.kernel_start >= TVB_CONTEXT_BASE && self.kernel_end <= TVB_CONTEXT_LIMIT {
            return inner.kernel_va.alloc(size, align, AllocOrder::HighFirst);
        }
        if let Some(ref mut high) = inner.compact_high_va {
            let va = high.alloc(size, align, AllocOrder::HighFirst)?;
            let end = va.checked_add(size).ok_or(ENOSPC)?;
            let overlaps = inner.mappings.iter().any(|m| va < m.end() && end > m.va)
                || inner
                    .kernel_regions
                    .iter()
                    .any(|r| va < r.va + r.size && end > r.va)
                || inner
                    .aliased_render_ranges
                    .iter()
                    .any(|&(r_va, r_len)| va < r_va + r_len && end > r_va);
            if overlaps {
                let _ = high.free(va, size);
                return Err(ENOSPC);
            }
            if inner.compact_high_allocs.push((va, size), GFP_KERNEL).is_err() {
                let _ = high.free(va, size);
                return Err(ENOMEM);
            }
            self.extra_exclusions.record(va, end);
            return Ok(va);
        }
        Err(ENOSPC)
    }

    /// Reserve an exact page-aligned range `[va, va + size)` inside the compact
    /// render aperture (matching the regions searched by [`Self::alloc_compact_va`]).
    pub(crate) fn alloc_compact_va_fixed(&self, va: u64, size: u64) -> Result {
        let end = va.checked_add(size).ok_or(EINVAL)?;
        let mut guard = self.inner.lock();
        let inner = &mut *guard;
        if va >= COMPACT_DYNAMIC_BASE && end <= self.compact_reserved_end {
            return inner.compact_va.alloc_fixed(va, size);
        }
        if self.kernel_start >= TVB_CONTEXT_BASE
            && self.kernel_end <= TVB_CONTEXT_LIMIT
            && va >= self.kernel_start
            && end <= self.kernel_end
        {
            return inner.kernel_va.alloc_fixed(va, size);
        }
        if va >= COMPACT_HIGH_OVERFLOW_BASE && end <= TVB_CONTEXT_LIMIT {
            if let Some(ref mut high) = inner.compact_high_va {
                let overlaps = inner.mappings.iter().any(|m| va < m.end() && end > m.va)
                    || inner
                        .kernel_regions
                        .iter()
                        .any(|r| va < r.va + r.size && end > r.va)
                    || inner
                        .aliased_render_ranges
                        .iter()
                        .any(|&(r_va, r_len)| va < r_va + r_len && end > r_va);
                if overlaps {
                    return Err(ENOSPC);
                }
                high.alloc_fixed(va, size)?;
                if inner.compact_high_allocs.push((va, size), GFP_KERNEL).is_err() {
                    let _ = high.free(va, size);
                    return Err(ENOMEM);
                }
                self.extra_exclusions.record(va, end);
                return Ok(());
            }
        }
        Err(ENOSPC)
    }

    /// Return a compact render VA range allocated by [`Self::alloc_compact_va`].
    pub(crate) fn free_compact_va(&self, va: u64, size: u64) {
        let mut inner = self.inner.lock();
        if va >= COMPACT_DYNAMIC_BASE && va < self.compact_reserved_end {
            let _ = inner.compact_va.free(va, size);
        } else if va >= self.kernel_start && va < self.kernel_end {
            let _ = inner.kernel_va.free(va, size);
        } else if va >= COMPACT_HIGH_OVERFLOW_BASE && va < TVB_CONTEXT_LIMIT {
            if let Some(pos) = inner
                .compact_high_allocs
                .iter()
                .position(|&(c_va, c_len)| c_va == va && c_len == size)
            {
                let _ = inner.compact_high_allocs.remove(pos);
            }
            if let Some(ref mut high) = inner.compact_high_va {
                let _ = high.free(va, size);
            }
        }
    }

    #[inline]
    fn is_valid_render_va(&self, va: u64, end: u64) -> bool {
        let compact_start = if matches!(
            self.uat_cfg.upper_root,
            UpperRootPolicy::PerVmUpperTable { .. }
        ) {
            TVB_CONTEXT_BASE
        } else {
            COMPACT_RESERVED_START
        };
        (va >= self.kernel_start && end <= self.kernel_end)
            || (va >= compact_start && end <= self.compact_reserved_end)
            || (self.kernel_start >= TVB_CONTEXT_LIMIT
                && va >= COMPACT_HIGH_OVERFLOW_BASE
                && end <= TVB_CONTEXT_LIMIT)
    }

    /// Allocate zeroed coherent RAM pages (zero CMA) and map them into this VM
    /// inside either `[kernel_start, kernel_end)` or the bottom compact render
    /// aperture (`0x10_0000_0000..0x10_0800_0000`).
    pub(crate) fn alloc_and_map_render_region(
        &self,
        va: u64,
        size: usize,
        init_data: Option<&[u8]>,
    ) -> Result {
        self.alloc_and_map_render_region_inner(va, size, init_data, false)
    }

    /// [`Self::alloc_and_map_render_region`] for a zero-filled region whose
    /// backing the shrinker may drop while the VM is idle if `evictable`.
    /// Regions in a per-VM upper page table are never evicted.
    pub(crate) fn alloc_and_map_zeroed_render_region(
        &self,
        va: u64,
        size: usize,
        evictable: bool,
    ) -> Result {
        self.alloc_and_map_render_region_inner(va, size, None, evictable)
    }

    fn alloc_and_map_render_region_inner(
        &self,
        va: u64,
        size: usize,
        init_data: Option<&[u8]>,
        evictable: bool,
    ) -> Result {
        if PAGE_SIZE != uat::PAGE_SIZE {
            return Err(EINVAL);
        }
        if size == 0 || (va & uat::PAGE_OFFSET_MASK) != 0 || (size & (uat::PAGE_SIZE - 1)) != 0 {
            return Err(EINVAL);
        }
        let end = va.checked_add(size as u64).ok_or(EINVAL)?;
        if !self.is_valid_render_va(va, end) {
            return Err(EINVAL);
        }
        if matches!(
            self.uat_cfg.upper_root,
            UpperRootPolicy::PerVmUpperTable { .. }
        ) {
            return self.alloc_and_map_upper_region(va, size, init_data, true, true);
        }
        self.map_new_region(va, size, init_data, false, evictable)
    }

    /// Map already allocated zeroed `pages`, whose physical addresses are
    /// `phys_addrs`, as a render region in the primary page table.
    ///
    /// Does not flush the TLB, so that mapping several regions takes one flush. The
    /// caller has to do it before the GPU accesses any of them.
    pub(crate) fn map_render_pages_noflush(
        &self,
        va: u64,
        pages: KVVec<KernelPage>,
        phys_addrs: &[u64],
    ) -> Result {
        if PAGE_SIZE != uat::PAGE_SIZE
            || pages.is_empty()
            || pages.len() != phys_addrs.len()
            || (va & uat::PAGE_OFFSET_MASK) != 0
            || matches!(
                self.uat_cfg.upper_root,
                UpperRootPolicy::PerVmUpperTable { .. }
            )
        {
            return Err(EINVAL);
        }
        let end = va
            .checked_add((pages.len() * uat::PAGE_SIZE) as u64)
            .ok_or(EINVAL)?;
        if !self.is_valid_render_va(va, end) {
            return Err(EINVAL);
        }
        self.map_region_pages(va, pages, phys_addrs, false, false)
    }

    /// Unmap and release a previously allocated render region (e.g. LRU geometry eviction).
    pub(crate) fn unmap_and_free_render_region(&self, va: u64, size: usize) -> Result {
        let asid = self.slots.lookup_vm_asid(self.vm_id);
        let mut inner = self.inner.lock();
        if let Some(ref mut upper) = inner.upper_pgtable {
            let _ = upper.unmap_range(va, size as u64)?;
            if let Some(rel_va) = va.checked_sub(TVB_CONTEXT_BASE) {
                let _ = upper.unmap_range(rel_va, size as u64);
                if let Some(pos) = inner
                    .upper_aliased_ranges
                    .iter()
                    .position(|&(a, l)| a == rel_va && l == size as u64)
                {
                    let _ = inner.upper_aliased_ranges.remove(pos);
                }
            }
            if let Some(a) = self.slots.lookup_vm_asid(self.vm_id).or(asid) {
                crate::mem::tlbi_aside1os(a);
            } else {
                crate::mem::tlbi_vmalle1os();
            }
        if let Some(pos) = inner
            .upper_regions
            .iter()
            .position(|r| r.va == va && r.size == size as u64)
        {
            let _ = inner.upper_regions.remove(pos);
            self.kernel_pool_bytes
                .fetch_sub(size as u64, Ordering::Relaxed);
        }
        return Ok(());
        }
        let _ = inner.pgtable.unmap_range(va, size as u64)?;
        if let Some(a) = self.slots.lookup_vm_asid(self.vm_id).or(asid) {
            crate::mem::tlbi_va_range(a, va, size as u64);
        } else {
            crate::mem::tlbi_vmalle1os();
        }
        if let Some(pos) = inner
            .kernel_regions
            .iter()
            .position(|r| r.va == va && r.size == size as u64)
        {
            if let Ok(reg) = inner.kernel_regions.remove(pos) {
                self.account_pages_removed(reg.evictable, reg.pages.len());
            }
        }
        Ok(())
    }

    /// Grow an existing render scratch region `[va, va + old_size)` in-place
    /// to `[va, va + new_size)` by allocating and mapping only the incremental
    /// pages, keeping it a single contiguous `KernelRegion` so `zero_kernel_region`
    /// and eviction work across slot boundaries.
    pub(crate) fn extend_render_region(
        &self,
        va: u64,
        old_size: usize,
        new_size: usize,
    ) -> Result {
        if PAGE_SIZE != uat::PAGE_SIZE {
            return Err(EINVAL);
        }
        if new_size < old_size
            || (va & uat::PAGE_OFFSET_MASK) != 0
            || (old_size & (uat::PAGE_SIZE - 1)) != 0
            || (new_size & (uat::PAGE_SIZE - 1)) != 0
        {
            return Err(EINVAL);
        }
        if new_size == old_size {
            return Ok(());
        }
        let delta = new_size - old_size;
        let map_va = va.checked_add(old_size as u64).ok_or(EINVAL)?;
        let end = va.checked_add(new_size as u64).ok_or(EINVAL)?;
        if !self.is_valid_render_va(va, end) {
            return Err(EINVAL);
        }

        let num_pages = delta / uat::PAGE_SIZE;
        let mut pages: KVVec<KernelPage> = KVVec::with_capacity(num_pages, GFP_KERNEL)?;
        let mut phys_addrs: KVVec<u64> = KVVec::with_capacity(num_pages, GFP_KERNEL)?;
        for _ in 0..num_pages {
            let page = KernelPage::alloc_zeroed()?;
            let phys = page.phys();
            if (phys & !uat::PTE_ADDR_MASK) != 0 {
                return Err(ERANGE);
            }
            pages.push(page, GFP_KERNEL)?;
            phys_addrs.push(phys, GFP_KERNEL)?;
        }
        crate::mem::dmb_oshst();

        let iommu_prot = user_leaf_iommu_prot(true, true).ok_or(EINVAL)?;
        let asid = self.slots.lookup_vm_asid(self.vm_id);
        let page_u64 = uat::PAGE_SIZE as u64;
        let mut inner = self.inner.lock();

        if matches!(
            self.uat_cfg.upper_root,
            UpperRootPolicy::PerVmUpperTable { .. }
        ) {
            let reg_idx = inner
                .upper_regions
                .iter()
                .position(|r| r.va == va && r.size == old_size as u64)
                .ok_or(ENOENT)?;
            inner.upper_regions[reg_idx]
                .pages
                .reserve(num_pages, GFP_KERNEL)?;
            let Some(ref mut upper) = inner.upper_pgtable else {
                return Err(EINVAL);
            };
            let mut cur_va = map_va;
            for &phys in phys_addrs.iter() {
                if let Err(e) = upper.map_range(cur_va, phys, page_u64, iommu_prot) {
                    if cur_va > map_va {
                        let _ = upper.unmap_range(map_va, cur_va - map_va);
                    }
                    return Err(e);
                }
                cur_va += page_u64;
            }
            if let Some(rel_base) = va.checked_sub(TVB_CONTEXT_BASE) {
                let rel_map_va = rel_base + old_size as u64;
                let mut cur_rel = rel_map_va;
                for &phys in phys_addrs.iter() {
                    if let Err(e) = upper.map_range(cur_rel, phys, page_u64, iommu_prot) {
                        if cur_rel > rel_map_va {
                            let _ = upper.unmap_range(rel_map_va, cur_rel - rel_map_va);
                        }
                        let _ = upper.unmap_range(map_va, delta as u64);
                        return Err(e);
                    }
                    cur_rel += page_u64;
                }
                if let Some(entry) = inner
                    .upper_aliased_ranges
                    .iter_mut()
                    .find(|(a, l)| *a == rel_base && *l == old_size as u64)
                {
                    entry.1 = new_size as u64;
                }
            }
            if let Some(a) = self.slots.lookup_vm_asid(self.vm_id).or(asid) {
                crate::mem::tlbi_aside1os(a);
            }
            let reg = &mut inner.upper_regions[reg_idx];
            for page in pages {
                let _ = reg.pages.push(page, GFP_KERNEL);
            }
            reg.size = new_size as u64;
            self.kernel_pool_bytes
                .fetch_add(delta as u64, Ordering::Relaxed);
            return Ok(());
        }

        // An evicted region cannot be extended; jobs repopulate before they run.
        let reg_idx = inner
            .kernel_regions
            .iter()
            .position(|r| r.va == va && r.size == old_size as u64 && !r.pages.is_empty())
            .ok_or(ENOENT)?;
        inner.kernel_regions[reg_idx]
            .pages
            .reserve(num_pages, GFP_KERNEL)?;
        let mut cur_va = map_va;
        for &phys in phys_addrs.iter() {
            if let Err(e) = inner.pgtable.map_range(cur_va, phys, page_u64, iommu_prot) {
                if cur_va > map_va {
                    let _ = inner.pgtable.unmap_range(map_va, cur_va - map_va);
                }
                return Err(e);
            }
            cur_va += page_u64;
        }
        if let Some(a) = asid {
            crate::mem::tlbi_va_range(a, map_va, delta as u64);
        }
        let reg = &mut inner.kernel_regions[reg_idx];
        for page in pages {
            let _ = reg.pages.push(page, GFP_KERNEL);
        }
        reg.size = new_size as u64;
        let evictable = reg.evictable;
        self.note_extra_exclusion_if_needed(map_va, delta as u64);
        self.account_pages_added(evictable, num_pages);
        Ok(())
    }

    /// Alias existing firmware physical 16 KiB pages (`page_list`, `scene_list`,
    /// or `G17P`/`G17G` status pages) into this VM's compact render aperture.
    pub(crate) fn map_existing_render_pages(
        &self,
        va: u64,
        phys_pages: &[u64],
        writable: bool,
    ) -> Result {
        if phys_pages.is_empty() || (va & uat::PAGE_OFFSET_MASK) != 0 {
            return Err(EINVAL);
        }
        let page_u64 = uat::PAGE_SIZE as u64;
        let total = (phys_pages.len() as u64)
            .checked_mul(page_u64)
            .ok_or(EINVAL)?;
        let end = va.checked_add(total).ok_or(EINVAL)?;
        if !self.is_valid_render_va(va, end) {
            return Err(EINVAL);
        }
        if matches!(
            self.uat_cfg.upper_root,
            UpperRootPolicy::PerVmUpperTable { .. }
        ) {
            self.map_existing_upper_pages(va, phys_pages, writable)?;
            if let Some(rel_va) = va.checked_sub(TVB_CONTEXT_BASE) {
                self.map_existing_upper_pages(rel_va, phys_pages, writable)?;
            }
            return Ok(());
        }

        let iommu_prot = user_leaf_iommu_prot(true, writable).ok_or(EINVAL)?;
        let asid = self.slots.lookup_vm_asid(self.vm_id);
        let mut inner = self.inner.lock();
        inner.aliased_render_ranges.reserve(1, GFP_KERNEL)?;
        let mut cur_va = va;
        for &phys in phys_pages {
            if (phys & uat::PAGE_OFFSET_MASK) != 0 || (phys & !uat::PTE_ADDR_MASK) != 0 {
                if cur_va > va {
                    let _ = inner.pgtable.unmap_range(va, cur_va - va);
                }
                return Err(EINVAL);
            }
            if let Err(e) = inner.pgtable.map_range(cur_va, phys, page_u64, iommu_prot) {
                if cur_va > va {
                    let _ = inner.pgtable.unmap_range(va, cur_va - va);
                }
                return Err(e);
            }
            cur_va += page_u64;
        }
        if let Some(a) = asid {
            crate::mem::tlbi_va_range(a, va, total);
        }
        inner.aliased_render_ranges.push((va, total), GFP_KERNEL)?;
        self.note_extra_exclusion_if_needed(va, total);
        Ok(())
    }

    /// Alias firmware physical 16 KiB pages (such as a G16G microsequence
    /// register-alias window at `0x71_xxxx_xxxx`) read-only into this VM's low page table.
    pub(crate) fn map_fw_alias_pages(&self, va: u64, phys_pages: &[u64]) -> Result {
        if phys_pages.is_empty() || (va & uat::PAGE_OFFSET_MASK) != 0 {
            return Err(EINVAL);
        }
        let page_u64 = uat::PAGE_SIZE as u64;
        let total = (phys_pages.len() as u64)
            .checked_mul(page_u64)
            .ok_or(EINVAL)?;
        let end = va.checked_add(total).ok_or(EINVAL)?;
        // Enforce strictly Read-Only, Non-Executable (`APPLE_UAT_PTE_AP_RO | UXN`)
        // so user shaders can never write or execute aliased firmware work pages.
        let iommu_prot = kernel::iommu::pgtable::prot::READ
            | kernel::iommu::pgtable::prot::CACHE
            | bindings::IOMMU_NOEXEC;
        let asid = self.slots.lookup_vm_asid(self.vm_id);
        let mut inner = self.inner.lock();
        if inner.mappings.iter().any(|m| va < m.end() && end > m.va)
            || inner
                .aliased_render_ranges
                .iter()
                .any(|&(r_va, r_len)| va < r_va + r_len && end > r_va)
        {
            return Err(ENOSPC);
        }
        inner.aliased_render_ranges.reserve(1, GFP_KERNEL)?;
        let mut cur_va = va;
        for &phys in phys_pages {
            if (phys & uat::PAGE_OFFSET_MASK) != 0 || (phys & !uat::PTE_ADDR_MASK) != 0 {
                if cur_va > va {
                    let _ = inner.pgtable.unmap_range(va, cur_va - va);
                    if let Some(a) = asid {
                        crate::mem::tlbi_va_range(a, va, cur_va - va);
                    }
                }
                return Err(EINVAL);
            }
            if let Err(e) = inner.pgtable.map_range(cur_va, phys, page_u64, iommu_prot) {
                if cur_va > va {
                    let _ = inner.pgtable.unmap_range(va, cur_va - va);
                    if let Some(a) = asid {
                        crate::mem::tlbi_va_range(a, va, cur_va - va);
                    }
                }
                return Err(e);
            }
            cur_va += page_u64;
        }
        if let Some(a) = asid {
            crate::mem::tlbi_va_range(a, va, total);
        }
        inner.aliased_render_ranges.push((va, total), GFP_KERNEL)?;
        self.note_extra_exclusion_if_needed(va, total);
        Ok(())
    }

    /// Remove an alias range previously installed by [`Self::map_fw_alias_pages`].
    pub(crate) fn unmap_fw_alias_pages(&self, va: u64, size: u64) {
        let asid = self.slots.lookup_vm_asid(self.vm_id);
        let mut inner = self.inner.lock();
        if let Some(pos) = inner
            .aliased_render_ranges
            .iter()
            .position(|&(r_va, r_len)| r_va == va && r_len == size)
        {
            let _ = inner.aliased_render_ranges.swap_remove(pos);
            let _ = inner.pgtable.unmap_range(va, size);
            if let Some(a) = asid {
                crate::mem::tlbi_va_range(a, va, size);
            }
        }
    }

    /// Write bytes into an already-mapped kernel region inside this VM's low
    /// address space and clean/invalidate the modified cache lines.
    pub(crate) fn write_kernel_bytes(&self, va: u64, src: &[u8]) -> Result {
        if src.is_empty() {
            return Ok(());
        }
        let end = va.checked_add(src.len() as u64).ok_or(EINVAL)?;
        let mut inner = self.inner.lock();
        let region = inner
            .kernel_regions
            .iter_mut()
            .find(|r| va >= r.va && end <= r.va + r.size)
            .ok_or(EFAULT)?;
        let mut copied = 0usize;
        while copied < src.len() {
            let cur = va + copied as u64;
            let rel = (cur - region.va) as usize;
            let page_idx = rel / uat::PAGE_SIZE;
            let page_off = rel % uat::PAGE_SIZE;
            let chunk = (uat::PAGE_SIZE - page_off).min(src.len() - copied);
            region.pages[page_idx].write_at(page_off, &src[copied..copied + chunk])?;
            copied += chunk;
        }
        dsb_sy();
        Ok(())
    }

    /// Clone a shared reference to this VM's lazily initialized 3D render pools,
    /// allowing multiple concurrent renders on the same VM.
    pub(crate) fn render_pools(&self) -> Option<Arc<Mutex<VmRenderPools>>> {
        self.inner.lock().render_pools.clone()
    }

    /// Store this VM's lazily initialized 3D render pools if not yet present,
    /// returning the canonical shared handle.
    pub(crate) fn set_render_pools(
        &self,
        pools: Arc<Mutex<VmRenderPools>>,
    ) -> Arc<Mutex<VmRenderPools>> {
        let mut inner = self.inner.lock();
        if let Some(ref existing) = inner.render_pools {
            return existing.clone();
        }
        inner.render_pools = Some(pools.clone());
        pools
    }

    /// Return this VM's lazily initialized compute operand pool, if present.
    pub(crate) fn operand_pool(&self) -> Option<VmOperandPool> {
        self.inner.lock().operand_pool
    }

    /// Store or update this VM's compute operand pool state.
    pub(crate) fn set_operand_pool(&self, pool: VmOperandPool) {
        self.inner.lock().operand_pool = Some(pool);
    }

    /// Forget this VM's compute operand pool, which it lost with its ASID.
    pub(crate) fn clear_operand_pool(&self) {
        self.inner.lock().operand_pool = None;
    }

    /// Increment `in_flight_works` and register a monotonic work epoch so
    /// concurrent `VM_UNBIND` / `GEM_CLOSE` operations defer PTE tear-down and
    /// BO/sg-table unpinning via [`DeferredUnmap`] until this work retires.
    ///
    /// Returns the epoch along with what else the job needs from the VM, to take
    /// the lock only once. The list of `dma_buf` BOs is rebuilt from the mappings
    /// only after one of those BOs was bound or unbound, or a mapped BO was exported.
    pub(crate) fn begin_work(&self) -> Result<(u64, VmWorkState)> {
        // Declared before the lock guard, to drop the old list off-lock.
        let mut retired = RetiredRefs::new();
        let mut inner = self.inner.lock();
        if self.export_watch.take() {
            inner.dmabuf_stale = true;
        }
        if inner.dmabuf_stale {
            inner.rebuild_dmabuf_bos(&mut retired)?;
        }
        let next_works = inner.in_flight_works.checked_add(1).ok_or(EOVERFLOW)?;
        let seq = inner.work_seq.wrapping_add(1).max(1);
        inner.active_work_seqs.push(seq, GFP_KERNEL)?;
        inner.work_seq = seq;
        inner.in_flight_works = next_works;
        let state = VmWorkState {
            dmabuf_bos: inner.dmabuf_bos.clone(),
            has_operand_pool: inner.operand_pool.is_some(),
            has_render_pools: inner.render_pools.is_some(),
            has_unified_operand: inner.unified_operand_key.is_some(),
            has_spare_operand_pages: inner.spare_operand_pages.is_some(),
            missing_tvb_blocks: (inner.spare_tvb.missing(), inner.spare_tvb.block_size),
        };
        Ok((seq, state))
    }

    /// Decrement `in_flight_works` after GPU retirement and drain any deferred
    /// unmaps whose epoch precedes every remaining in-flight work on this VM.
    ///
    /// Returns `true` if this was the last work in flight, and the references that
    /// the unmapped ranges held. The GPU can no longer reach what they refer to.
    pub(crate) fn end_work(&self, seq: u64) -> (bool, RetiredRefs) {
        let mut retired = RetiredRefs::new();
        let mut inner = self.inner.lock();
        if inner.in_flight_works == 0 {
            return (true, retired);
        }
        inner.in_flight_works -= 1;
        if let Some(pos) = inner.active_work_seqs.iter().position(|&s| s == seq) {
            let _ = inner.active_work_seqs.remove(pos);
        }
        // An entry that fails to unmap stays queued for the next drain.
        let _ = inner.drain_deferred(|| self.slots.lookup_vm_asid(self.vm_id), &mut retired);
        let idle = inner.in_flight_works == 0;
        (idle, retired)
    }

    /// Returns `true` if this VM must stay mapped for a while after its last work.
    fn defers_teardown(&self) -> bool {
        let deferred = self
            .slots
            .firmware()
            .lock()
            .chip()
            .scheduled_profile()
            .is_some_and(|prof| prof.asid_retire == AsidRetire::Deferred);
        let inner = self.inner.lock();
        deferred && (inner.render_pools.is_some() || inner.operand_pool.is_some())
    }

    /// Returns `true` if any GPU work is currently in flight on this VM.
    pub(crate) fn has_in_flight_work(&self) -> bool {
        self.inner.lock().in_flight_works != 0
    }
}

#[pinned_drop]
impl PinnedDrop for Vm<'_> {
    fn drop(self: Pin<&mut Self>) {
        // Keep runtime PM active across firmware quiesce, TTBAT clear, and
        // ASC cache flush regardless of which concurrent ioctl drops the
        // final `Arc<Vm>`.
        let _pm = self.power.runtime_get().ok();
        self.export_watch.close();
        // Acquire `firmware.lock()` BEFORE detaching `render_pools` from
        // `self.inner` so a concurrent `pin_vm_asid()` cannot evict this VM's
        // ASID in the window where `render_pools` is `None` while `pb_slot` is
        // still held by our local variable.
        {
            let mut fw = self.slots.firmware().lock();
            let (render_pools, operand_pool, render_pb_slot) = {
                let mut inner = self.inner.lock();
                (
                    inner.render_pools.take(),
                    inner.operand_pool.take(),
                    inner.render_pb_slot.take(),
                )
            };
            if (render_pools.is_some() || operand_pool.is_some())
                && !self.gpu_state_retired.load(Ordering::Relaxed)
            {
                fw.quiesce_before_asid_clear();
            }
            if let Ok(Some(rel_asid)) = self.slots.release_vm_asid(self.vm_id) {
                if fw.clear_user_context(rel_asid).is_ok() {
                    self.inner.lock().context_cleared = true;
                    self.slots.release_unified_operand(rel_asid, &mut fw);
                }
            }
            if let Some(pools) = render_pools {
                pools.lock().release(&self.slots, &mut fw, Some(&*self.sgx));
            }
            if let Some(slot) = render_pb_slot {
                let _ = self.slots.pb_slots().lock().free(slot);
            }
            if let Some(pool) = operand_pool {
                if pool.owns_support_pages {
                    if pool.support_va != 0 {
                        fw.unmap_and_free_fw(pool.support_va, uat::PAGE_SIZE);
                        let _ = self.slots.free_fw_va(pool.support_va, uat::PAGE_SIZE as u64);
                    }
                    if pool.aux_va != 0 {
                        fw.unmap_and_free_fw(pool.aux_va, uat::PAGE_SIZE);
                        let _ = self.slots.free_fw_va(pool.aux_va, uat::PAGE_SIZE as u64);
                    }
                }
                if pool.owns_operand_bank {
                    let _ = self.slots.operand_banks().lock().free(pool.operand_bank);
                }
            }
        }

        {
            let mut inner = self.inner.lock();
            while let Some((va, len)) = inner.aliased_render_ranges.pop() {
                let _ = inner.pgtable.unmap_range(va, len);
            }
            while let Some((va, len)) = inner.upper_aliased_ranges.pop() {
                if let Some(ref mut upper) = inner.upper_pgtable {
                    let _ = upper.unmap_range(va, len);
                }
            }
            inner.compact_high_allocs.clear();
            inner.upper_regions.clear();
        }
        self.unmap_all();
    }
}

/// Map the 16 KiB pages `phys_pages` at consecutive addresses from `va`, with one
/// page-table walk for each physically contiguous run. Maps nothing on error.
fn map_page_list(
    pgtable: &mut UatPageTable<'_>,
    va: u64,
    phys_pages: &[u64],
    iommu_prot: u32,
) -> Result {
    let page = uat::PAGE_SIZE as u64;
    let mut cur_va = va;
    let mut rest = phys_pages;
    while let Some(&first) = rest.first() {
        let run = 1 + rest
            .windows(2)
            .take_while(|w| w[0].checked_add(page) == Some(w[1]))
            .count();
        let len = run as u64 * page;
        if let Err(e) = pgtable.map_range(cur_va, first, len, iommu_prot) {
            if cur_va > va {
                let _ = pgtable.unmap_range(va, cur_va - va);
            }
            return Err(e);
        }
        cur_va += len;
        rest = &rest[run..];
    }
    Ok(())
}

/// Locate the physical address of the single 16 KiB page at `bo_offset` inside `sgt`.
fn find_sgt_page_phys(sgt: &kernel::scatterlist::SGTable, bo_offset: u64) -> Result<u64> {
    let page = uat::PAGE_SIZE as u64;
    let mut cursor = 0u64;
    for entry in sgt.iter() {
        let seg_len = entry.dma_len() as u64;
        let seg_addr = entry.dma_address() as u64;
        if (seg_addr & uat::PAGE_OFFSET_MASK) != 0 || (seg_len & uat::PAGE_OFFSET_MASK) != 0 {
            return Err(EIO);
        }
        if bo_offset >= cursor && bo_offset + page <= cursor + seg_len {
            return Ok(seg_addr + (bo_offset - cursor));
        }
        cursor = cursor.checked_add(seg_len).ok_or(EIO)?;
    }
    Err(EINVAL)
}

/// Map `range` bytes starting at `bo_offset` inside `sgt` into `pgtable` at `va`.
fn map_sgt_range(
    pgtable: &mut UatPageTable<'_>,
    sgt: &kernel::scatterlist::SGTable,
    bo_offset: u64,
    mut va: u64,
    mut remaining: u64,
    iommu_prot: u32,
) -> Result {
    let mut cursor = 0u64;
    let mut skip = bo_offset;

    for entry in sgt.iter() {
        if remaining == 0 {
            break;
        }
        let seg_len = entry.dma_len() as u64;
        let seg_addr = entry.dma_address() as u64;
        if (seg_addr & uat::PAGE_OFFSET_MASK) != 0 || (seg_len & uat::PAGE_OFFSET_MASK) != 0 {
            return Err(EIO);
        }

        if skip >= seg_len {
            skip -= seg_len;
            cursor = cursor.checked_add(seg_len).ok_or(EIO)?;
            continue;
        }

        let avail = seg_len - skip;
        let take = avail.min(remaining);
        let phys = seg_addr.checked_add(skip).ok_or(EIO)?;
        pgtable.map_range(va, phys, take, iommu_prot)?;

        va += take;
        remaining -= take;
        skip = 0;
        cursor = cursor.checked_add(seg_len).ok_or(EIO)?;
    }

    if remaining != 0 {
        return Err(EINVAL);
    }
    Ok(())
}
