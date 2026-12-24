// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Performance counters, readable from `perf_stats` in the DRM device's debugfs
//! directory.
//!
//! Counters only ever increase, and cost one relaxed atomic addition each. To get
//! rates, read the file twice.

// Without debugfs nothing reads what is counted here.
#![cfg_attr(not(CONFIG_DEBUG_FS), allow(dead_code))]

use core::sync::atomic::{
    AtomicU64,
    Ordering, //
};

use kernel::{
    prelude::*,
    sync::Arc, //
};

/// Hardware queue type that a command runs on.
#[derive(Copy, Clone, Eq, PartialEq)]
pub(crate) enum WorkKind {
    /// Includes the L2 flush added after renders on some chips.
    Compute,
    Render,
}

impl WorkKind {
    const COUNT: usize = 2;
}

/// Defines [`DeferReason`] along with the names used in debugfs.
macro_rules! defer_reasons {
    ($($(#[$doc:meta])* $variant:ident => $name:literal,)*) => {
        /// Why a command that was ready could not be kicked yet.
        #[derive(Copy, Clone, Eq, PartialEq)]
        pub(crate) enum DeferReason {
            $($(#[$doc])* $variant,)*
        }

        impl DeferReason {
            const NAMES: &'static [&'static str] = &[$($name,)*];
        }
    };
}

defer_reasons! {
    /// No free lane, or as much work in flight on it as is allowed.
    LaneFull => "lane_full",
    /// The previous kick has not passed the SKSM gate yet.
    SksmGate => "sksm_gate",
    /// The firmware's work ring has no free entry.
    TxFull => "tx_ring_full",
    /// All compute preemption save slots of the VM are in use.
    SaveSlot => "save_slot",
    /// All scratch, TVB scene, or Pool-A slots of the VM are in use.
    RenderSlot => "render_slot",
    /// Work of another address space must not overlap the command.
    AsidBarrier => "asid_barrier",
    /// A ray tracing command is running or waiting to run alone.
    RtDrain => "rt_drain",
    /// The host has not yet written a timestamp that the command may read.
    HostTimestamp => "host_timestamp",
    /// The VM's render pools are waiting for an evicted owner, or for `InitBM`.
    PoolDrain => "pool_drain",
    /// All hardware ASIDs are in use by running jobs.
    AsidsPinned => "asids_pinned",
}

/// Counters shared by everything involved in getting work to the GPU.
pub(crate) struct PerfStats {
    kicked: [AtomicU64; WorkKind::COUNT],
    completed: [AtomicU64; WorkKind::COUNT],
    deferred: [AtomicU64; WorkKind::COUNT],
    defer_reasons: [AtomicU64; DeferReason::NAMES.len()],
    poll_wakeups: AtomicU64,
    poll_passes: AtomicU64,
    tvb_grows: AtomicU64,
    tvb_blocks: AtomicU64,
    tvb_spare_blocks: AtomicU64,
}

#[inline]
fn add(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Ordering::Relaxed);
}

impl PerfStats {
    pub(crate) fn new() -> Result<Arc<Self>> {
        Ok(Arc::new(
            Self {
                kicked: [const { AtomicU64::new(0) }; WorkKind::COUNT],
                completed: [const { AtomicU64::new(0) }; WorkKind::COUNT],
                deferred: [const { AtomicU64::new(0) }; WorkKind::COUNT],
                defer_reasons: [const { AtomicU64::new(0) }; DeferReason::NAMES.len()],
                poll_wakeups: AtomicU64::new(0),
                poll_passes: AtomicU64::new(0),
                tvb_grows: AtomicU64::new(0),
                tvb_blocks: AtomicU64::new(0),
                tvb_spare_blocks: AtomicU64::new(0),
            },
            GFP_KERNEL,
        )?)
    }

    /// A command was handed to firmware.
    #[inline]
    pub(crate) fn kicked(&self, kind: WorkKind) {
        add(&self.kicked[kind as usize], 1);
    }

    /// A command has retired and its slot is free again.
    #[inline]
    pub(crate) fn completed(&self, kind: WorkKind) {
        add(&self.completed[kind as usize], 1);
    }

    /// An attempt to kick a command was put off. Its reason is counted by
    /// [`Self::defer_reason`], wherever that is known.
    #[inline]
    pub(crate) fn deferred(&self, kind: WorkKind) {
        add(&self.deferred[kind as usize], 1);
    }

    #[inline]
    pub(crate) fn defer_reason(&self, reason: DeferReason) {
        add(&self.defer_reasons[reason as usize], 1);
    }

    /// The completion worker started running.
    #[inline]
    pub(crate) fn poll_wakeup(&self) {
        add(&self.poll_wakeups, 1);
    }

    /// The completion worker checked all active jobs once.
    #[inline]
    pub(crate) fn poll_pass(&self) {
        add(&self.poll_passes, 1);
    }

    /// A TVB pool grew mid-render by `blocks`, of which `spare` were allocated ahead.
    #[inline]
    pub(crate) fn tvb_grown(&self, blocks: u32, spare: u32) {
        add(&self.tvb_grows, 1);
        add(&self.tvb_blocks, u64::from(blocks));
        add(&self.tvb_spare_blocks, u64::from(spare));
    }
}

#[cfg(CONFIG_DEBUG_FS)]
pub(crate) use self::debugfs::register;

#[cfg(CONFIG_DEBUG_FS)]
mod debugfs {
    use super::*;

    use kernel::{
        bindings,
        ffi::{
            c_int,
            c_void, //
        },
        module::this_module,
        seq_file::SeqFile,
        seq_print, //
    };

    use crate::driver::GravityRegistrationData;

    const FOPS: &bindings::file_operations = &bindings::file_operations {
        owner: this_module::<crate::LocalModule>().as_ptr(),
        open: Some(open),
        read: Some(bindings::seq_read),
        llseek: Some(bindings::seq_lseek),
        release: Some(bindings::single_release),
        ..pin_init::zeroed()
    };

    /// Create the `perf_stats` file. Without debugfs, this does nothing.
    ///
    /// # Safety
    ///
    /// The DRM device that `reg` belongs to must be registered. `reg` must not move,
    /// and must stay valid until that device has been unregistered, which removes the
    /// file and waits for its readers.
    pub(crate) unsafe fn register(reg: &GravityRegistrationData<'_>) {
        // DRM names the directory after the parent device.
        let name = reg.pdev.as_ref().name();
        // SAFETY: Both names are valid C strings. Lookups return either NULL or a
        // reference to a dentry, which is released below.
        unsafe {
            let dri = bindings::debugfs_lookup(c"dri".as_char_ptr(), core::ptr::null_mut());
            if dri.is_null() {
                return;
            }
            let dir = bindings::debugfs_lookup(name.as_char_ptr(), dri);
            bindings::dput(dri);
            if dir.is_null() {
                return;
            }
            // Not kept, since DRM removes the directory along with the file.
            bindings::debugfs_create_file_full(
                c"perf_stats".as_char_ptr(),
                0o444,
                dir,
                core::ptr::from_ref(reg).cast_mut().cast(),
                core::ptr::null(),
                FOPS,
            );
            bindings::dput(dir);
        }
    }

    unsafe extern "C" fn open(inode: *mut bindings::inode, file: *mut bindings::file) -> c_int {
        // SAFETY: `inode` and `file` are valid for this call. `i_private` is the pointer
        // passed to `debugfs_create_file_full()` in `register()`.
        unsafe { bindings::single_open(file, Some(show), (*inode).i_private) }
    }

    unsafe extern "C" fn show(seq: *mut bindings::seq_file, _: *mut c_void) -> c_int {
        // SAFETY: `seq` is valid and only used by this thread. Its private data was set by
        // `open()` to the data passed to `register()`, which outlives this call, as
        // removing the file waits for it.
        let (m, reg) = unsafe {
            (
                SeqFile::from_raw(seq),
                &*(*seq).private.cast::<GravityRegistrationData<'_>>(),
            )
        };
        show_work(m, reg.exec.stats());
        show_power(m, reg);
        0
    }

    fn get(counter: &AtomicU64) -> u64 {
        counter.load(Ordering::Relaxed)
    }

    fn show_work(m: &SeqFile, s: &PerfStats) {
        seq_print!(m, "time_ns: {}\n", crate::mem::gpu_timestamp_ns());
        for (name, kind) in [("compute", WorkKind::Compute), ("render", WorkKind::Render)] {
            let i = kind as usize;
            seq_print!(m, "{}_kicked: {}\n", name, get(&s.kicked[i]));
            seq_print!(m, "{}_completed: {}\n", name, get(&s.completed[i]));
            seq_print!(m, "{}_deferred: {}\n", name, get(&s.deferred[i]));
        }
        for (name, count) in DeferReason::NAMES.iter().zip(s.defer_reasons.iter()) {
            seq_print!(m, "defer_{}: {}\n", name, get(count));
        }
        seq_print!(m, "poll_wakeups: {}\n", get(&s.poll_wakeups));
        seq_print!(m, "poll_passes: {}\n", get(&s.poll_passes));
        seq_print!(m, "tvb_grows: {}\n", get(&s.tvb_grows));
        seq_print!(m, "tvb_blocks_added: {}\n", get(&s.tvb_blocks));
        seq_print!(m, "tvb_blocks_from_spare: {}\n", get(&s.tvb_spare_blocks));
    }

    fn show_power(m: &SeqFile, reg: &GravityRegistrationData<'_>) {
        let p = reg.power.snapshot();
        seq_print!(m, "submissions_pending: {}\n", p.pending);
        seq_print!(m, "submissions_quarantined: {}\n", p.quarantined);
        seq_print!(m, "submissions_total: {}\n", p.total);
        seq_print!(m, "pending_held: {}\n", u32::from(p.pending_held));
        seq_print!(m, "boosted: {}\n", u32::from(p.boosted));
        seq_print!(m, "floor_raised: {}\n", u32::from(p.floor_raised));
        seq_print!(m, "pstate_max: {}\n", p.max_pstate);
        seq_print!(m, "pstate_requested: {}\n", p.target_pstate);

        // Only on chips where the host takes part in DVFS.
        let raw = |name: &str, val: Option<u32>| {
            if let Some(val) = val {
                seq_print!(m, "{}: {}\n", name, val);
            }
        };
        raw("hwdata_base_pstate_x100", p.hwdata_base);
        raw("hwdata_target_pstate_x100", p.hwdata_target);
        raw("hwdata_active_pstate_x100", p.hwdata_active);
        raw("telemetry_pstate", p.telemetry_pstate);
        raw("telemetry_aux", p.telemetry_aux);
        if let Some(opp) = p
            .telemetry_pstate
            .and_then(|ps| reg.dt.core_opps.get(ps as usize))
        {
            seq_print!(m, "telemetry_pstate_opp_mhz: {}\n", opp.freq_hz / 1_000_000);
        }
    }
}
