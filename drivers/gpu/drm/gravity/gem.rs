// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! GEM buffer objects built directly on [`kernel::drm::gem::shmem`].

use core::sync::atomic::{
    AtomicBool,
    Ordering, //
};

use kernel::{
    drm::{
        self,
        gem::{
            self,
            shmem,
            BaseObject,
            IntoGEMObject, //
        }, //
    },
    prelude::*,
    sync::{
        aref::ARef,
        new_mutex,
        Arc,
        Mutex, //
    },
    uapi, //
};

use crate::{
    driver::{
        GravityDrmDevice,
        GravityDrmDriver, //
    },
    hw::regs::uat, //
};

/// Allowed `DRM_ASAHI_GEM_CREATE` flag bits.
pub(crate) const ALLOWED_GEM_FLAGS: u32 = uapi::drm_asahi_gem_flags_DRM_ASAHI_GEM_WRITEBACK
    | uapi::drm_asahi_gem_flags_DRM_ASAHI_GEM_VM_PRIVATE;

/// Tells one VM that a BO it may have mapped was exported as a PRIME `dma_buf`.
pub(crate) struct ExportWatch {
    /// Set by an export, cleared by [`Self::take`].
    exported: AtomicBool,
    /// Set once the VM is gone, so that BOs can forget this watch.
    closed: AtomicBool,
}

impl ExportWatch {
    pub(crate) fn new() -> Result<Arc<Self>> {
        Ok(Arc::new(
            Self {
                exported: AtomicBool::new(false),
                closed: AtomicBool::new(false),
            },
            GFP_KERNEL,
        )?)
    }

    /// Returns `true` if a watched BO was exported since the last call.
    #[inline]
    pub(crate) fn take(&self) -> bool {
        self.exported.load(Ordering::Acquire) && self.exported.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }
}

/// Driver-private metadata attached to each Gravity GEM buffer object.
#[pin_data]
pub(crate) struct BoData {
    flags: u32,
    private_vm_id: Option<u32>,
    /// Set by the first PRIME export and never cleared: the `dma_buf` lives on as
    /// long as the BO has a handle.
    exported: AtomicBool,
    /// VMs to notify of the first export.
    #[pin]
    watches: Mutex<KVec<Arc<ExportWatch>>>,
}

impl BoData {
    /// Raw creation flags from `DRM_IOCTL_ASAHI_GEM_CREATE`.
    #[inline]
    #[expect(dead_code)]
    pub(crate) fn flags(&self) -> u32 {
        self.flags
    }

    /// Owning VM ID when created with `DRM_ASAHI_GEM_VM_PRIVATE`.
    #[inline]
    pub(crate) fn private_vm_id(&self) -> Option<u32> {
        self.private_vm_id
    }

    /// Have the first PRIME export of this BO notify `watch`.
    ///
    /// Call this before mapping the BO, and check [`is_dmabuf_bo`] after adding the
    /// mapping, both to not miss an export in between.
    pub(crate) fn watch_export(&self, watch: &Arc<ExportWatch>) -> Result {
        if self.private_vm_id.is_some() || self.exported.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut watches = self.watches.lock();
        if watches.iter().any(|w| Arc::ptr_eq(w, watch)) {
            return Ok(());
        }
        if watches.len() == watches.capacity() {
            watches.retain(|w| !w.closed.load(Ordering::Relaxed));
        }
        watches.push(watch.clone(), GFP_KERNEL)?;
        Ok(())
    }

    /// Record a PRIME export and notify the VMs watching for it.
    fn mark_exported(&self) {
        // Pairs with `watch_export()`: a VM that adds its watch only after the list
        // was taken here sees `exported` once it has added its mapping.
        self.exported.store(true, Ordering::Release);
        let watches = core::mem::take(&mut *self.watches.lock());
        for watch in watches.iter() {
            watch.exported.store(true, Ordering::Release);
        }
    }
}

/// Creation arguments for [`BoData`].
pub(crate) struct BoCreateArgs {
    pub(crate) flags: u32,
    pub(crate) private_vm_id: Option<u32>,
}

#[vtable]
impl gem::DriverObject for BoData {
    type Driver = GravityDrmDriver;
    type Args = BoCreateArgs;

    fn new(_dev: &GravityDrmDevice, _size: usize, args: BoCreateArgs) -> impl PinInit<Self, Error> {
        try_pin_init!(Self {
            flags: args.flags,
            private_vm_id: args.private_vm_id,
            exported: AtomicBool::new(false),
            watches <- new_mutex!(KVec::new()),
        })
    }

    fn create_imported(_dev: &GravityDrmDevice, _size: usize) -> impl PinInit<Self, Error> {
        try_pin_init!(Self {
            flags: 0,
            private_vm_id: None,
            exported: AtomicBool::new(false),
            watches <- new_mutex!(KVec::new()),
        })
    }

    fn close(obj: &Bo, file: &drm::File<crate::file::GravityFile>) {
        let inner = file.inner();
        if let Some(guard) = inner.drm_dev().registration_guard() {
            guard.registration_data_with(|data| {
                let _ = data.mmu.unbind_bo_for_file(inner.file_id(), obj);
            });
        };
    }

    fn export(obj: &Bo, flags: u32) -> Result<gem::DmaBuf<Bo>> {
        if obj.private_vm_id().is_some() {
            return Err(EPERM);
        }
        let dmabuf = obj.prime_export(flags)?;
        obj.mark_exported();
        Ok(dmabuf)
    }
}

/// Gravity GEM buffer object backed by DRM shmem helpers.
pub(crate) type Bo = shmem::Object<BoData>;

/// Allocate a new 16 KiB-aligned shmem GEM buffer object.
pub(crate) fn create_bo(
    dev: &GravityDrmDevice,
    size: u64,
    flags: u32,
    private_vm_id: Option<u32>,
) -> Result<ARef<Bo>> {
    if size == 0 || (flags & !ALLOWED_GEM_FLAGS) != 0 {
        return Err(EINVAL);
    }
    let page = uat::PAGE_SIZE as u64;
    let aligned = size.checked_add(page - 1).ok_or(EINVAL)? & !uat::PAGE_OFFSET_MASK;
    let aligned_usize = usize::try_from(aligned).map_err(|_| EINVAL)?;
    // ARM64 coherent UAT maps user BOs as SHARED WB; drm_gem_shmem does not flush
    // freshly-zeroed WB shmem pages for WC mmaps on ARM64, causing stale cache snoops.
    let map_wc = false;

    shmem::Object::new(
        dev,
        aligned_usize,
        shmem::ObjectConfig {
            map_wc,
            parent_resv_obj: None,
        },
        BoCreateArgs {
            flags,
            private_vm_id,
        },
    )
}

/// Returns `true` if `bo` is backed by or was exported as a PRIME `dma_buf`
/// (the only BOs whose `dma_resv` can be observed by `apple-drm` scanout or
/// another DRM process). Once `true`, this never changes back.
#[inline]
pub(crate) fn is_dmabuf_bo(bo: &Bo) -> bool {
    if bo.private_vm_id().is_some() {
        return false;
    }
    // SAFETY: `bo.as_raw()` is a live `drm_gem_object`, and `import_attach` does not
    // change after creation.
    bo.exported.load(Ordering::Acquire) || unsafe { !(*bo.as_raw()).import_attach.is_null() }
}
