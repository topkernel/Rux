//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! System V Shared Memory
//!
//! Implements shmget, shmctl, shmat, shmdt following the Linux kernel design.

#![forbid(unsafe_code)]
use crate::arch::uaccess::{access_ok, clear_user, copy_to_user, put_user};
use crate::arch::mm::map_user_page;
use crate::arch::mm::memory_layout::{VirtAddr as MmVirtAddr, PhysAddr as MmPhysAddr};
use crate::mm::page::{PAGE_SIZE, PAGE_MASK, VirtAddr};
use crate::mm::page_alloc::{free_pages, get_zeroed_page};
use crate::mm::zone::GfpFlags;
use crate::mm::vma::{Vma, VmaFlags, VmaType};
use crate::sync::spinlock::Spinlock;
use crate::syscall::errno;
use core::sync::atomic::{AtomicI32, AtomicI64, AtomicIsize, AtomicU32, AtomicU64, Ordering};

use super::util::*;

// Compile-time verification: IpcPermUapi mode field offset must be 20 bytes
const _: () = assert!(core::mem::offset_of!(IpcPermUapi, mode) == 20);

/// SHM_DEST: a segment that is removed and waits for its last attachment
/// to go away (ipc/shm.c). Reported in shm_perm.mode.
const SHM_DEST: u16 = 0o1000;

// ============================================================================
// UAPI Structures
// ============================================================================

/// struct shmid64_ds — returned by IPC_STAT, IPC_SET
/// Must match asm-generic/shmbuf.h for RV64. Total: 112 bytes.
/// All-POD u64/i64/u32 fields (uapi wire shape) — Copy for the typed
/// uaccess capsule.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ShmidDsUapi {
    pub shm_perm: IpcPermUapi,
    pub shm_segsz: u64,
    pub shm_atime: i64,
    pub shm_dtime: i64,
    pub shm_ctime: i64,
    pub shm_cpid: u32,
    pub shm_lpid: u32,
    pub shm_nattch: u64,
    pub __unused4: u64,
    pub __unused5: u64,
}

// ============================================================================
// Kernel Structures
// ============================================================================

/// Physical pages backing a shared memory segment.
struct ShmPages {
    /// Physical page addresses (page-aligned).
    pages: alloc::vec::Vec<usize>,
}

impl ShmPages {
    fn new(size: usize) -> Option<Self> {
        let page_count = (size + PAGE_SIZE - 1) / PAGE_SIZE;
        let mut pages = alloc::vec::Vec::with_capacity(page_count);
        for _ in 0..page_count {
            let phys = get_zeroed_page(GfpFlags::GFP_USER);
            if phys == 0 {
                for p in &pages {
                    free_pages(*p, 0);
                }
                return None;
            }
            pages.push(phys);
        }
        Some(Self { pages })
    }

    fn page_count(&self) -> usize {
        self.pages.len()
    }

    fn get_page(&self, idx: usize) -> Option<usize> {
        self.pages.get(idx).copied()
    }
}

impl Drop for ShmPages {
    fn drop(&mut self) {
        // Drop the owner's per-page reference. Attachments hold their own
        // reference per mapping (taken in sys_shmdt's attach loop), so a
        // page still mapped by any process survives until its last unmap's
        // put_page frees it (review 2R.6 — raw free_pages here used to
        // hand buddy pages that were still mapped).
        for p in &self.pages {
            let page = crate::mm::pfn_to_page_mut(
                crate::mm::phys_to_pfn(*p),
            );
            let freed_by_us = if page.is_null() {
                true
            } else {
                // descriptor exists for this in-RAM page (audited
                // raw-ref edge performs the access).
                crate::ipc::edges::raw_ref(page).put_page() == 0
            };
            if freed_by_us {
                free_pages(*p, 0);
            }
        }
    }
}

/// Shared memory segment (the IPC object).
pub struct ShmSegment {
    pub perm: KernIpcPerm,
    /// Segment size in bytes (requested by user).
    segsz: u64,
    /// Physical pages backing this segment.
    pages: Spinlock<Option<ShmPages>>,
    /// PID of creator.
    cpid: AtomicU32,
    /// PID of last shmat.
    lpid: AtomicU32,
    /// Time of last shmat.
    shm_atime: AtomicI64,
    /// Time of last shmdt.
    shm_dtime: AtomicI64,
    /// Time of last shmctl that changed the segment.
    shm_ctime: AtomicI64,
    /// Number of current attaches.
    nattch: AtomicIsize,
    /// Whether the segment has been marked for deletion.
    marked_destroy: AtomicI32,
}

impl IpcObject for ShmSegment {
    fn get_perm(&self) -> &KernIpcPerm {
        &self.perm
    }
    fn get_perm_mut(&mut self) -> &mut KernIpcPerm {
        &mut self.perm
    }
}

impl ShmSegment {
    fn new(key: i32, size: u64, mode: u16) -> Option<Self> {
        let size = if size == 0 { PAGE_SIZE as u64 } else { size };
        let pages = ShmPages::new(size as usize)?;
        Some(Self {
            perm: KernIpcPerm::new(key, mode),
            segsz: size,
            pages: Spinlock::new(Some(pages)),
            cpid: AtomicU32::new(get_current_pid()),
            lpid: AtomicU32::new(0),
            shm_atime: AtomicI64::new(0),
            shm_dtime: AtomicI64::new(0),
            shm_ctime: AtomicI64::new(ipc_current_time()),
            nattch: AtomicIsize::new(0),
            marked_destroy: AtomicI32::new(0),
        })
    }
}

// ============================================================================
// Global shared memory registry
// ============================================================================

static SHM_IDS: IpcIds<ShmSegment> = IpcIds::new();

// ============================================================================
// Writable /proc/sys/kernel limits (shmget/shmctl consult these live)
// ============================================================================

/// SHMMAX — max segment size in bytes. Writable via
/// /proc/sys/kernel/shmmax (LTP shmget02 lowers it to 8192 and expects
/// shmget sizes above it to fail EINVAL); shmctl(IPC_INFO) reports the
/// same value (shmctl03 asserts equality with the sysctl file).
pub static SHM_CTLMAX: AtomicU64 = AtomicU64::new(1 << 30);
/// SHMMNI — max segments system-wide. The reference default is 4096;
/// /proc/sys/kernel/shmmni reports this value (shmget03 creates exactly
/// this many segments and expects ENOSPC after). Pinned explicitly now
/// that IPC_IDS_MAX is 32768 — deriving it from the table size would
/// report 32768 and make shmget03 fill the whole table.
pub static SHM_CTLNI: AtomicU64 = AtomicU64::new(4096);
/// SHMALL — max total shm pages system-wide (shmget returns ENOSPC past
/// it). 1 GiB worth of pages: generous for the LTP workloads while still
/// bounding runaway allocation.
pub static SHM_CTLALL: AtomicU64 = AtomicU64::new(1 << 18);

/// Linux SHMMIN: the smallest segment size shmget accepts.
pub const SHMMIN: u64 = 1;

pub fn shm_ctlmax() -> u64 {
    SHM_CTLMAX.load(Ordering::Relaxed)
}
pub fn shm_ctlni() -> u64 {
    SHM_CTLNI.load(Ordering::Relaxed)
}
pub fn shm_ctlall() -> u64 {
    SHM_CTLALL.load(Ordering::Relaxed)
}

/// Total pages currently held by live segments (SHM_INFO/SHMALL accounting).
fn shm_total_pages() -> u64 {
    let mut total: u64 = 0;
    let slots = SHM_IDS.slots.lock();
    for entry in slots.iter() {
        if let Some(ref e) = entry {
            if !e.deleted {
                total += (e.inner.segsz + 4095) / 4096;
            }
        }
    }
    total
}

/// Live (non-deleted, slot-occupying) segment count — the SHMMNI budget,
/// counted in the CALLER'S IPC namespace (reference: ns->ids in_use).
fn shm_live_ids() -> u64 {
    let ns = super::util::caller_ipc_ns_inum();
    let slots = SHM_IDS.slots.lock();
    slots
        .iter()
        .filter(|e| matches!(e, Some(x) if !x.deleted && x.inner.get_perm().ns_inum == ns))
        .count() as u64
}

/// The unmap half of the remap_file_pages() emulation on a System V shared
/// memory mapping (the reference's do_remap_file_pages unmaps the range
/// and maps the file back in).
///
/// The unmap drops one attachment and destroys a segment marked for
/// removal when that was its last one, so the map back has no id to open.
/// Returns true when the caller must unmap the range and fail with EIDRM:
/// the id is gone, or the mapping was the last attachment of a marked
/// segment (destroyed here). Returns false when the map back succeeds and
/// the mapping stays as it is.
///
/// Until 2026-12-17 this answered by the slot's `deleted` flag alone. An
/// IPC_RMID on a segment that is still attached only marks it, so the
/// flag was never set while a mapping existed, the call returned 0 for as
/// long as the mapping lived, and LTP shmctl05 (which repeats the call
/// until it stops returning 0) was killed by its watchdog at 30 s.
pub fn remap_file_pages(shmid: i32) -> bool {
    // find_including_deleted: the segment may be RMID-marked.
    let idx = match SHM_IDS.find_including_deleted(shmid) {
        Some(i) => i,
        None => return true,
    };
    let mut should_free = false;
    {
        let mut slots = SHM_IDS.slots.lock();
        let Some(ref mut entry) = slots[idx] else {
            return true;
        };
        if entry.deleted {
            return true;
        }
        let inner = &mut entry.inner;
        let now = ipc_current_time();
        // The close of the mapping: one attachment less.
        inner.shm_dtime.store(now, Ordering::Relaxed);
        inner.lpid.store(crate::process::current_pid(), Ordering::Relaxed);
        if inner.marked_destroy.load(Ordering::Relaxed) != 0
            && inner.nattch.load(Ordering::Relaxed) == 1
        {
            inner.nattch.fetch_sub(1, Ordering::Relaxed);
            // Mark deleted while still holding the lock, so that no new
            // attachment can start against the segment being freed.
            entry.deleted = true;
            SHM_IDS.count.fetch_sub(1, Ordering::Relaxed);
            should_free = true;
        } else {
            // The map back opens the segment again.
            inner.shm_atime.store(now, Ordering::Relaxed);
        }
    }
    // Slot lock released: the slot can be freed now.
    if should_free {
        SHM_IDS.free_slot(shmid);
    }
    should_free
}

fn get_current_pid() -> u32 {
    crate::sched::current().map(|t| t.pid() as u32).unwrap_or(0)
}

/// Whether `shmid` names a segment that lookups by id reach: one that is
/// not removed, or whose removal waits for its last attachment.
pub(crate) fn segment_findable(shmid: i32) -> bool {
    SHM_IDS.find(shmid).is_some()
}

/// For the tests: the key, the mode and the number of attachments of the
/// segment `shmid`, or None when no slot holds that id.
pub(crate) fn segment_state(shmid: i32) -> Option<(i32, u16, isize)> {
    let idx = SHM_IDS.find_including_deleted(shmid)?;
    let slots = SHM_IDS.slots.lock();
    slots[idx].as_ref().map(|e| {
        (e.inner.perm.key, e.inner.perm.mode, e.inner.nattch.load(Ordering::Relaxed))
    })
}

// (Kernel-chosen shmat placement now goes through AddressSpace::
// find_free_area — the mmap syscall's gap scan. The old private downward
// scan from mm->mmap_base placed attachments in the VMA-less brk heap
// region, overwriting the caller's live heap; see sys_shmat.)

// ============================================================================
// Syscall Implementations
// ============================================================================

/// sys_shmget — Allocate or find a shared memory segment (NR 194)
pub fn sys_shmget(args: [u64; 6]) -> i64 {
    let key = args[0] as i32;
    let size = args[1] as u64;
    let shmflg = args[2] as i32;

    // Existing-segment path (reference ipcget_public + shm_more_checks):
    // IPC_EXCL → EEXIST first, then the "size larger than the segment"
    // EINVAL. A found key ignores SHMMIN/ctlmax/capacity — semget's twin
    // fix: the old unconditional checks made shmget(key, 0, 0) on an
    // existing segment fail EINVAL and let a full table preempt the lookup
    // with ENOSPC.
    let mut found_existing = false;
    if key != 0 {
        if let Some(existing_idx) = SHM_IDS.find_by_key(key) {
            if shmflg & IPC_EXCL != 0 {
                return -(errno::EEXIST as i64);
            }
            let slots = SHM_IDS.slots.lock();
            if let Some(ref entry) = slots[existing_idx] {
                if size > entry.inner.segsz {
                    return -(errno::EINVAL as i64);
                }
            }
            found_existing = true;
        } else if shmflg & IPC_CREAT == 0 {
            // Bare lookup on a nonexistent key: ENOENT (alloc would also
            // answer it, but only after the limit checks below run).
            return -(errno::ENOENT as i64);
        }
    }

    // Remaining checks apply only when a NEW segment is created
    // (IPC_PRIVATE, or key not found with IPC_CREAT).
    if !found_existing {
        // New-segment limits (reference newseg()): SHMMIN <= size <=
        // shm_ctlmax. The sysctl values are live (LTP shmget02 lowers
        // shmmax to 8192 and expects sizes above it to fail EINVAL).
        if size < SHMMIN || size > shm_ctlmax() {
            return -(errno::EINVAL as i64);
        }

        // SHM_HUGETLB (0o4000) has no backing here — a kernel without hugetlb
        // configured rejects the flag (LTP shmget02's final cases expect
        // EINVAL when CONFIG_HUGETLBFS is off).
        if shmflg & 0o4000 != 0 {
            return -(errno::EINVAL as i64);
        }

        // Capacity: SHMMNI ids / SHMALL pages system-wide (ENOSPC past either;
        // shmget03 fills to SHMMNI and expects ENOSPC on the next shmget).
        // The id limit counts LIVE slots (Some && !deleted), not the cached
        // count atomic: IPC_RMID'd-but-still-attached entries hold a slot
        // (the reference kernel counts them against SHMMNI too), while the
        // atomic can drift from teardown paths — a false ENOSPC at 255/256
        // broke shmget03's setup loop after any earlier shm test ran in the
        // same boot.
        if shm_live_ids() >= shm_ctlni() {
            return -(errno::ENOSPC as i64);
        }
        let new_pages = (size + 4095) / 4096;
        if shm_total_pages() + new_pages > shm_ctlall() {
            return -(errno::ENOSPC as i64);
        }
    }

    // The segment keeps the REQUESTED size (IPC_STAT's shm_segsz must
    // equal what shmget was called with — LTP shmat01 creates a 4-byte
    // segment; page rounding happens inside the page allocator and at
    // shmat/mmap time).

    let segment = match ShmSegment::new(key, size, (shmflg & 0o777) as u16) {
        Some(s) => s,
        None => return -(errno::ENOMEM as i64),
    };

    match SHM_IDS.alloc(segment, key, shmflg) {
        Ok((id, _)) => id as i64,
        Err(e) => e as i64,
    }
}

/// sys_shmctl — Shared memory control operations (NR 195)
pub fn sys_shmctl(args: [u64; 6]) -> i64 {
    let shmid = args[0] as i32;
    let cmd = args[1] as i32;
    let buf = args[2];

    // Index-addressed / id-ignoring commands: IPC_INFO(3), SHM_STAT(13),
    // SHM_INFO(14) and SHM_STAT_ANY(15) treat the first argument as a raw
    // slot index or ignore it — they must bypass the id lookup (the old
    // unconditional gate made shmctl(0, IPC_INFO) fail EINVAL before
    // dispatch, LTP shmctl03).
    match cmd {
        IPC_INFO | 13 | 14 | 15 => {}
        _ => {
            let _ = match SHM_IDS.find(shmid) {
                Some(i) => i,
                None => return -(errno::EINVAL as i64),
            };
        }
    }

    match cmd {
        IPC_RMID => {
            // Owner check (review IPC P2): uid OR cuid path, or CAP_SYS_ADMIN.
            let idx = match SHM_IDS.find(shmid) {
                Some(i) => i,
                None => return -(errno::EINVAL as i64),
            };
            {
                let slots = SHM_IDS.slots.lock();
                if let Some(ref entry) = slots[idx] {
                    let cred = crate::sched::current().map(|t| t.cred());
                    let allowed = match cred {
                        Some(ref c) => {
                            c.euid == entry.inner.perm.uid
                                || c.euid == entry.inner.perm.cuid
                                || crate::security::capable(crate::security::CAP_SYS_ADMIN)
                        }
                        None => false,
                    };
                    if !allowed {
                        return -(errno::EPERM as i64);
                    }
                }
            }
            let mut slots = SHM_IDS.slots.lock();
            if let Some(ref mut entry) = slots[idx] {
                if entry.inner.nattch.load(Ordering::Relaxed) > 0 {
                    // The reference's do_shm_rmid: a segment that is still
                    // attached is only marked. Its key becomes private, so
                    // shmget(key) no longer finds it, but its id stays
                    // valid: IPC_STAT and new attachments keep working
                    // until the last attachment goes away, which destroys
                    // it. GTK attaches, removes the id at once (so the
                    // segment dies with the client) and then hands the id
                    // to the X server, which attaches to it. Until
                    // 2026-12-09 the id was hidden here at once: the X
                    // server's status query on it failed with EINVAL and
                    // it answered every GTK 4 application BadAccess at its
                    // first shared memory image.
                    entry.inner.marked_destroy.store(1, Ordering::Relaxed);
                    entry.inner.get_perm_mut().key = IPC_PRIVATE;
                    entry.inner.perm.mode |= SHM_DEST;
                    return 0;
                }
                // Free decision taken under the same lock sys_shmdt's attach
                // path uses for its deleted check + nattch reservation:
                // without this, a concurrent shmat in the gap between our
                // check and free_slot() could attach to a segment we are
                // about to free (review IPC-C4 residual).
            }
            drop(slots);
            let _ = SHM_IDS.remove(shmid);
            SHM_IDS.free_slot(shmid);
            0
        }
        IPC_STAT => {
            // R32 (NEW-4 twin): Linux requires S_IRUGO for IPC_STAT — was
            // missing (metadata leak to any caller).
            let idx2 = match SHM_IDS.find_with_perms(shmid, 0o4) {
                Ok(i) => i,
                Err(e) => return e as i64,
            };
            let buf_ptr = buf as *mut ShmidDsUapi;
            if buf_ptr.is_null() || !access_ok(buf_ptr as usize, core::mem::size_of::<ShmidDsUapi>()) {
                return -(errno::EFAULT as i64);
            }
            let mut ds = ShmidDsUapi {
                shm_perm: IpcPermUapi::default(),
                shm_segsz: 0,
                shm_atime: 0,
                shm_dtime: 0,
                shm_ctime: 0,
                shm_cpid: 0,
                shm_lpid: 0,
                shm_nattch: 0,
                __unused4: 0,
                __unused5: 0,
            };
            {
                let slots = SHM_IDS.slots.lock();
                if let Some(ref entry) = slots[idx2] {
                    ds.shm_perm = entry.inner.perm.to_uapi();
                    ds.shm_segsz = entry.inner.segsz;
                    ds.shm_atime = entry.inner.shm_atime.load(Ordering::Relaxed);
                    ds.shm_dtime = entry.inner.shm_dtime.load(Ordering::Relaxed);
                    ds.shm_ctime = entry.inner.shm_ctime.load(Ordering::Relaxed);
                    ds.shm_cpid = entry.inner.cpid.load(Ordering::Relaxed);
                    ds.shm_lpid = entry.inner.lpid.load(Ordering::Relaxed);
                    ds.shm_nattch = entry.inner.nattch.load(Ordering::Relaxed) as u64;
                }
            }
            // Typed copy through the safe uaccess capsule (the user
            // side was access_ok-validated above; the kernel side is
            // proven by &ds).
            let _ = crate::arch::uaccess_safe::copy_out_t(buf_ptr as usize, &ds);
            0
        }
        IPC_SET => {
            let buf_ptr = buf as *const u8;
            if buf_ptr.is_null() || !access_ok(buf_ptr as usize, core::mem::size_of::<ShmidDsUapi>()) {
                return -(errno::EFAULT as i64);
            }
            let idx2 = match SHM_IDS.find(shmid) {
                Some(i) => i,
                None => return -(errno::EINVAL as i64),
            };
            // Owner check (review IPC P2): euid == uid || cuid, or
            // CAP_SYS_ADMIN. No mode-bit check for IPC_SET — a non-owner
            // gets EPERM, never EACCES (LTP shmctl02 by nobody).
            {
                let slots = SHM_IDS.slots.lock();
                if let Some(ref entry) = slots[idx2] {
                    let cred = crate::sched::current().map(|t| t.cred());
                    let allowed = match cred {
                        Some(ref c) => {
                            c.euid == entry.inner.perm.uid
                                || c.euid == entry.inner.perm.cuid
                                || crate::security::capable(crate::security::CAP_SYS_ADMIN)
                        }
                        None => false,
                    };
                    if !allowed {
                        return -(errno::EPERM as i64);
                    }
                }
            }
            // Struct copy through the exception-table path (review IPC M).
            let mut ds = ShmidDsUapi {
                shm_perm: IpcPermUapi::default(),
                shm_segsz: 0,
                shm_atime: 0,
                shm_dtime: 0,
                shm_ctime: 0,
                shm_cpid: 0,
                shm_lpid: 0,
                shm_nattch: 0,
                __unused4: 0,
                __unused5: 0,
            };
            if crate::arch::uaccess_safe::copy_in_t(&mut ds, buf_ptr as usize) != 0 {
                return -(errno::EFAULT as i64);
            }
            let mut slots = SHM_IDS.slots.lock();
            if let Some(ref mut entry) = slots[idx2] {
                entry.inner.perm.update_from_set(
                    ds.shm_perm.uid,
                    ds.shm_perm.gid,
                    ds.shm_perm.mode,
                );
                entry.inner.shm_ctime.store(ipc_current_time(), Ordering::Relaxed);
            }
            0
        }
        IPC_INFO => {
            let buf_ptr = buf as *mut u8;
            if buf_ptr.is_null() || !access_ok(buf_ptr as usize, 48) {
                return -(errno::EFAULT as i64);
            }
            // SAFETY: buf_ptr was null-checked and access_ok-validated for 48 bytes above;
            // clear_user/put_user are the exception-table copy paths (SUM=0 safe).
            let _ = crate::arch::uaccess_safe::clear_user(buf_ptr as usize, 48);
            // Live limits — the same values /proc/sys/kernel/{shmmax,
            // shmmni,shmall} reports (shmctl03 asserts the equality).
            let _ = crate::arch::uaccess_safe::write_user(buf_ptr as usize, shm_ctlmax() as u64);
            let _ = crate::arch::uaccess_safe::write_user(buf_ptr as usize + 8, 1u64);
            let _ = crate::arch::uaccess_safe::write_user(buf_ptr as usize + 16, shm_ctlni() as u64);
            let _ = crate::arch::uaccess_safe::write_user(buf_ptr as usize + 24, 4096u64);
    let _ = crate::arch::uaccess_safe::write_user(buf_ptr as usize + 32, shm_ctlall() as u64);
    // Return: highest used slot index (reference shmctl_ipc_info returns
    // ipc_get_maxidx, clamped to >= 0 when the table is empty). The old
    // count() return could undershoot maxidx after an RMID left holes,
    // cutting a caller's index scan short of live segments.
    shm_max_idx().max(0) as i64
        }
        11 => {
            // SHM_LOCK — requires CAP_IPC_LOCK (per Linux). Sets the
            // SHM_LOCKED bit (02000) in shm_perm.mode — IPC_STAT must
            // report it (LTP shmctl07 checks the bit right after locking).
            if !crate::security::capable(crate::security::CAP_IPC_LOCK) {
                return -(errno::EPERM as i64);
            }
            let idx = match SHM_IDS.find(shmid) {
                Some(i) => i,
                None => return -(errno::EINVAL as i64),
            };
            let mut slots = SHM_IDS.slots.lock();
            if let Some(ref mut entry) = slots[idx] {
                if entry.deleted {
                    return -(errno::EIDRM as i64);
                }
                entry.inner.perm.mode |= 0o2000;
            }
            0
        }
        12 => {
            // SHM_UNLOCK — requires CAP_IPC_LOCK (per Linux). Clears the
            // SHM_LOCKED bit.
            if !crate::security::capable(crate::security::CAP_IPC_LOCK) {
                return -(errno::EPERM as i64);
            }
            let idx = match SHM_IDS.find(shmid) {
                Some(i) => i,
                None => return -(errno::EINVAL as i64),
            };
            let mut slots = SHM_IDS.slots.lock();
            if let Some(ref mut entry) = slots[idx] {
                if entry.deleted {
                    return -(errno::EIDRM as i64);
                }
                entry.inner.perm.mode &= !0o2000;
            }
            0
        }
        13 => {
            // SHM_STAT — like IPC_STAT but uses raw kernel index, returns shmid
            let raw_idx = shmid as usize;
            let buf_ptr = buf as *mut ShmidDsUapi;
            if buf_ptr.is_null() || !access_ok(buf_ptr as usize, core::mem::size_of::<ShmidDsUapi>()) {
                return -(errno::EFAULT as i64);
            }
            if raw_idx >= 256 {
                return -(errno::EINVAL as i64);
            }
            let mut ds = ShmidDsUapi {
                shm_perm: IpcPermUapi::default(),
                shm_segsz: 0,
                shm_atime: 0,
                shm_dtime: 0,
                shm_ctime: 0,
                shm_cpid: 0,
                shm_lpid: 0,
                shm_nattch: 0,
                __unused4: 0,
                __unused5: 0,
            };
            let result_id: i32;
            {
                let slots = SHM_IDS.slots.lock();
                if let Some(ref entry) = slots[raw_idx] {
                    if entry.deleted {
                        return -(errno::EINVAL as i64);
                    }
                    // R32 (NEW-4 twin): SHM_STAT also requires S_IRUGO in
                    // Linux (it is IPC_STAT addressed by raw index).
                    if !ipc_check_permissions(entry.inner.get_perm(), 0o4) {
                        return -(errno::EACCES as i64);
                    }
                    ds.shm_perm = entry.inner.perm.to_uapi();
                    ds.shm_segsz = entry.inner.segsz;
                    ds.shm_atime = entry.inner.shm_atime.load(Ordering::Relaxed);
                    ds.shm_dtime = entry.inner.shm_dtime.load(Ordering::Relaxed);
                    ds.shm_ctime = entry.inner.shm_ctime.load(Ordering::Relaxed);
                    ds.shm_cpid = entry.inner.cpid.load(Ordering::Relaxed);
                    ds.shm_lpid = entry.inner.lpid.load(Ordering::Relaxed);
                    ds.shm_nattch = entry.inner.nattch.load(Ordering::Relaxed) as u64;
                    result_id = super::util::ipc_build_id(raw_idx, entry.inner.perm.seq);
                } else {
                    return -(errno::EINVAL as i64);
                }
            }
            // Typed copy through the safe uaccess capsule (the user
            // side was access_ok-validated above; the kernel side is
            // proven by &ds).
            let _ = crate::arch::uaccess_safe::copy_out_t(buf_ptr as usize, &ds);
            result_id as i64
        }
        14 => {
            // SHM_INFO — returns struct shm_info (current usage)
            // struct shm_info: 8 fields × 8 bytes = 64 bytes on RV64
            let buf_ptr = buf as *mut u8;
            if buf_ptr.is_null() || !access_ok(buf_ptr as usize, 64) {
                return -(errno::EFAULT as i64);
            }
            // SAFETY: buf_ptr was null-checked and access_ok-validated for 64 bytes above;
            // clear_user/put_user are the exception-table copy paths (SUM=0 safe).
            let _ = crate::arch::uaccess_safe::clear_user(buf_ptr as usize, 64);
            // used_ids (offset 0)
            let _ = crate::arch::uaccess_safe::write_user(buf_ptr as usize, SHM_IDS.count() as u64);
            // shm_tot (offset 8) — total shared memory pages
            let mut total_pages: u64 = 0;
            {
                let slots = SHM_IDS.slots.lock();
                for entry in slots.iter() {
                    if let Some(ref e) = entry {
                        if !e.deleted {
                            let pages = (e.inner.segsz + 4095) / 4096;
                            total_pages += pages;
                        }
                    }
                }
            }
            let _ = crate::arch::uaccess_safe::write_user(buf_ptr as usize + 8, total_pages);
            // shm_rss (offset 16), shm_swp (offset 24) — no swap support, 0
            // swap_attempts (offset 32), swap_successes (offset 40) — 0
            // shm_tot is already written; remaining fields stay 0
            // Return: highest used slot index (Linux ipc_get_maxidx),
            // -1 when empty — LTP shmctl01 scans 0..=max_idx with SHM_STAT.
            shm_max_idx() as i64
        }
        15 => {
            // SHM_STAT_ANY (uapi 15) — SHM_STAT addressed by raw index
            // WITHOUT the S_IRUGO check and WITHOUT a capability check
            // (reference shmctl_stat: STAT_ANY only audits; it mirrors
            // /proc/sysvipc visibility for checkpoint/restore).
            let raw_idx = shmid as usize;
            let buf_ptr = buf as *mut ShmidDsUapi;
            if buf_ptr.is_null() || !access_ok(buf_ptr as usize, core::mem::size_of::<ShmidDsUapi>()) {
                return -(errno::EFAULT as i64);
            }
            if raw_idx >= 256 {
                return -(errno::EINVAL as i64);
            }
            let mut ds = ShmidDsUapi {
                shm_perm: IpcPermUapi::default(),
                shm_segsz: 0,
                shm_atime: 0,
                shm_dtime: 0,
                shm_ctime: 0,
                shm_cpid: 0,
                shm_lpid: 0,
                shm_nattch: 0,
                __unused4: 0,
                __unused5: 0,
            };
            let result_id: i32;
            {
                let slots = SHM_IDS.slots.lock();
                if let Some(ref entry) = slots[raw_idx] {
                    if entry.deleted {
                        return -(errno::EINVAL as i64);
                    }
                    ds.shm_perm = entry.inner.perm.to_uapi();
                    ds.shm_segsz = entry.inner.segsz;
                    ds.shm_atime = entry.inner.shm_atime.load(Ordering::Relaxed);
                    ds.shm_dtime = entry.inner.shm_dtime.load(Ordering::Relaxed);
                    ds.shm_ctime = entry.inner.shm_ctime.load(Ordering::Relaxed);
                    ds.shm_cpid = entry.inner.cpid.load(Ordering::Relaxed);
                    ds.shm_lpid = entry.inner.lpid.load(Ordering::Relaxed);
                    ds.shm_nattch = entry.inner.nattch.load(Ordering::Relaxed) as u64;
                    result_id = super::util::ipc_build_id(raw_idx, entry.inner.perm.seq);
                } else {
                    return -(errno::EINVAL as i64);
                }
            }
            // SAFETY: buf_ptr was null-checked and access_ok-validated for
            // Typed copy through the safe uaccess capsule.
            let _ = crate::arch::uaccess_safe::copy_out_t(buf_ptr as usize, &ds);
            result_id as i64
        }
        _ => -(errno::EINVAL as i64),
    }
}

/// /proc/sysvipc/shm contents — one line per segment (Linux ipc/util.c
/// formatting). LTP's GET_USED_SEGMENTS() (shmget03) counts lines.
pub fn proc_show() -> alloc::vec::Vec<u8> {
    use alloc::fmt::Write;
    let mut out = alloc::string::String::new();
    let _ = writeln!(
        out,
        "       key      shmid perms       size  cpid  lpid nattch   uid   gid  cuid  cgid      atime      dtime      ctime       rss       swap"
    );
    let ns = super::util::caller_ipc_ns_inum();
    let slots = SHM_IDS.slots.lock();
    for (i, slot) in slots.iter().enumerate() {
        if let Some(ref entry) = slot {
            if entry.deleted || entry.inner.get_perm().ns_inum != ns {
                continue;
            }
            let seg = &entry.inner;
            let id = ipc_build_id(i, seg.perm.seq);
            let _ = writeln!(
                out,
                "{:10} {:10} {:6o} {:10} {:6} {:6} {:6} {:6} {:6} {:6} {:6} {:11} {:11} {:11} {:9} {:9}",
                seg.perm.key,
                id,
                seg.perm.mode & 0o7777,
                seg.segsz,
                seg.cpid.load(Ordering::Relaxed),
                seg.lpid.load(Ordering::Relaxed),
                seg.nattch.load(Ordering::Relaxed),
                seg.perm.uid,
                seg.perm.gid,
                seg.perm.cuid,
                seg.perm.cgid,
                seg.shm_atime.load(Ordering::Relaxed),
                seg.shm_dtime.load(Ordering::Relaxed),
                seg.shm_ctime.load(Ordering::Relaxed),
                0,
                0,
            );
        }
    }
    out.into_bytes()
}

/// Highest allocated shm slot index, or -1 when empty (ipc_get_maxidx).
fn shm_max_idx() -> i32 {
    let slots = SHM_IDS.slots.lock();
    for i in (0..IPC_IDS_MAX).rev() {
        if slots[i].is_some() {
            return i as i32;
        }
    }
    -1
}

/// sys_shmat — Attach shared memory segment (NR 196)
pub fn sys_shmat(args: [u64; 6]) -> i64 {
    let shmid = args[0] as i32;
    let shmaddr = args[1] as usize;
    let shmflg = args[2] as i32;

    let shm_readonly = (shmflg & 0o10000) != 0; // SHM_RDONLY
    let shm_exec = (shmflg & 0o100000) != 0; // SHM_EXEC

    // Reference do_shmat access modes: SHM_RDONLY → S_IRUGO, otherwise
    // S_IRUGO|S_IWUGO, plus S_IXUGO when SHM_EXEC is set. The old check
    // ignored SHM_EXEC entirely, letting exec-requested attaches succeed
    // without the X permission bit.
    let desired = if shm_readonly {
        0o4
    } else if shm_exec {
        0o7
    } else {
        0o6
    };
    // Reference do_shmat uses shm_obtain_object_check: an id that is not
    // in the table is EINVAL. A segment whose removal is still pending
    // (it has attachments) is in the table and is attached to; until
    // 2026-12-09 the attach answered EIDRM here, which no LTP case asks
    // for and which kept the X server from attaching to a GTK client's
    // segment.
    // Lookup, permission check, deleted check and the size read run under
    // ONE slots lock: a second lock would open the slot-reuse window (an
    // RMID + fresh shmget could swap the entry between the two critical
    // sections, and the seq is not revalidated downstream).
    let segsz;
    let idx = super::util::ipc_id_to_index(shmid);
    {
        let ns = super::util::caller_ipc_ns_inum();
        let expected_seq = super::util::ipc_id_seq(shmid);
        if idx >= super::util::IPC_IDS_MAX {
            return -(errno::EINVAL as i64);
        }
        let slots = SHM_IDS.slots.lock();
        if let Some(ref entry) = slots[idx] {
            let perm = entry.inner.get_perm();
            if perm.seq != expected_seq || perm.ns_inum != ns {
                // Freed and the slot reused by another segment (or a
                // foreign-namespace id): stale id, reference EINVAL.
                return -(errno::EINVAL as i64);
            }
            if !super::util::ipc_check_permissions(perm, desired) {
                return -(errno::EACCES as i64);
            }
            if entry.deleted {
                // Gone between the last detach and the slot's release.
                return -(errno::EINVAL as i64);
            }
            segsz = entry.inner.segsz;
        } else {
            return -(errno::EINVAL as i64);
        }
    }

    let size_aligned = ((segsz as usize) + PAGE_SIZE - 1) & !PAGE_MASK;

    // Determine attach address
    // SHMTRAC (corruption hunt): shmat overwrote live ELF data pages in
    // gnome-shell (PTE-OVERWRITE-LIVE ctx=1) — log every attach's inputs
    // and chosen address to pin the bad placement source.
    let current = match crate::sched::current() {
        Some(t) => t,
        None => return -(errno::ESRCH as i64),
    };
    let addr_space = match current.address_space() {
        Some(as_) => as_,
        None => return -(errno::ENOMEM as i64),
    };
    static SHMTRAC_N: core::sync::atomic::AtomicUsize =
        core::sync::atomic::AtomicUsize::new(0);
    if SHMTRAC_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 60 {
        crate::pr_info!(
            "SHMTRAC: pid={} shmid={} shmaddr={:#x} shmflg={:#o} size={:#x}",
            crate::process::current_pid(),
            shmid,
            shmaddr,
            shmflg,
            size_aligned
        );
    }
    // The address the caller named for the attachment, 0 when the kernel
    // places it. The kernel's choice and the record's insertion are one
    // write hold further down (`add_vma_placed`), the way the reference's
    // do_shmat runs get_unmapped_area and mmap_region under mmap_write_lock.
    // Until 2026-12-13 the gap was picked here under a read hold and the
    // record inserted under a later write hold: two threads of one process
    // attaching at once were handed the same gap and the second attach
    // failed with ENOMEM (LTP shm_test, thirty threads attaching and
    // detaching at once).
    let attach_addr = if shmaddr != 0 {
        let resolved = if shmaddr & PAGE_MASK != 0 {
            if (shmflg & 0o20000) != 0 { // SHM_RND
                shmaddr & !PAGE_MASK
            } else {
                return -(errno::EINVAL as i64);
            }
        } else {
            shmaddr
        };
        // SHM_RND rounded the request down to the NULL page: the NULL case
        // (the kernel places the attachment) instead of mapping page 0
        // (reference ipc/shm.c; mapping the null page was LTP issue #319,
        // shmat03), unless SHM_REMAP was asked for: the reference refuses
        // that combination.
        if resolved == 0 && shmflg & super::SHM_REMAP != 0 {
            return -(errno::EINVAL as i64);
        }
        resolved
    } else {
        // Reference do_shmat: SHM_REMAP is meaningless without a caller
        // address — EINVAL, never a kernel-picked placement.
        if shmflg & super::SHM_REMAP != 0 {
            return -(errno::EINVAL as i64);
        }
        // Linux do_shmat: the kernel-chosen address comes from
        // get_unmapped_area — the SAME placement the mmap syscall uses
        // (a gap scan inside the mmap region). The old private downward
        // scan from mm->mmap_base walked the LOW half, where the only
        // "VMA-free" hole is the brk heap: brk maps pages WITHOUT adding
        // a VMA, so the heap is invisible to every VMA-based placement
        // scan and shmat landed ON the caller's live heap ( gdk's
        // 0x4000 MIT-SHM segments mapped over gnome-shell's brk heap at
        // 0x501000+ — the [pango] FcInit abort; PTE-OVERWRITE-LIVE
        // ctx=1, data_DESTROYED).
        0
    };

    let root_ppn = addr_space.root_ppn();

    // Overlap handling (review IPC M: SHM_REMAP 未实现+重叠先破坏后报错 —
    // the old code checked nothing and overwrote live mappings BEFORE any
    // error could surface). With SHM_REMAP the overlapping portions are
    // unmapped first (Linux do_shmat behaviour); without it, any overlap
    // is EINVAL. Checked BEFORE a single PTE is written. An attachment the
    // kernel places cannot overlap anything.
    let shm_remap = (shmflg & super::SHM_REMAP) != 0;
    if attach_addr != 0 {
        loop {
            let overlap: Option<(usize, usize)> = {
                let vma_mgr = addr_space.vma_read();
                let mut found = None;
                for vma in vma_mgr.iter() {
                    let vs = vma.start().as_usize();
                    let ve = vma.end().as_usize();
                    if vs < attach_addr + size_aligned && ve > attach_addr {
                        found = Some((vs, ve));
                        break;
                    }
                }
                found
            };
            match overlap {
                None => break,
                Some((vs, ve)) => {
                    if !shm_remap {
                        return -(errno::EINVAL as i64);
                    }
                    let s = vs.max(attach_addr);
                    let e = ve.min(attach_addr + size_aligned);
                    if e <= s {
                        break;
                    }
                    if addr_space.munmap(VirtAddr::new(s), e - s).is_err() {
                        return -(errno::ENOMEM as i64);
                    }
                    // VMA list changed — rescan from the top.
                }
            }
        }
    }

    // Reserve the attachment and snapshot the page list under ONE lock
    // hold, then map OUTSIDE the lock: the old rollback paths re-locked
    // SHM_IDS.slots while still holding it — an instant self-deadlock on
    // any allocation failure (review IPC P2: shmat 回滚路径潜伏自死锁).
    let phys_pages: alloc::vec::Vec<usize>;
    {
        let slots = SHM_IDS.slots.lock();
        let entry = match slots[idx] {
            Some(ref e) if !e.deleted => e,
            Some(_) => return -(errno::EIDRM as i64),
            None => return -(errno::EINVAL as i64),
        };
        // Reserve the attachment BEFORE mapping any page, in the same lock
        // section IPC_RMID uses for its nattch==0 free decision (review
        // IPC-C4 UAF). Failure paths below decrement symmetrically — under
        // a FRESH lock hold.
        entry.inner.nattch.fetch_add(1, Ordering::Relaxed);
        let pages_lock = entry.inner.pages.lock();
        match *pages_lock {
            Some(ref shm_pages) => {
                let mut v = alloc::vec::Vec::with_capacity(shm_pages.page_count());
                for i in 0..shm_pages.page_count() {
                    match shm_pages.get_page(i) {
                        Some(p) => v.push(p),
                        None => v.push(0), // hole marker handled below
                    }
                }
                phys_pages = v;
            }
            None => {
                drop(pages_lock);
                drop(slots);
                // pages already torn down: undo the reservation under a
                // fresh lock (the old code deadlocked right here).
                {
                    let slots = SHM_IDS.slots.lock();
                    if let Some(ref entry) = slots[idx] {
                        entry.inner.nattch.fetch_sub(1, Ordering::Relaxed);
                    }
                }
                return -(errno::EIDRM as i64);
            }
        }
    }

    // Build PTE flags
    let mut pte_flags = crate::arch::mm::PageTableEntry::V
        | crate::arch::mm::PageTableEntry::A
        | crate::arch::mm::PageTableEntry::D
        | crate::arch::mm::PageTableEntry::U
        | crate::arch::mm::PageTableEntry::R;
    if !shm_readonly {
        pte_flags |= crate::arch::mm::PageTableEntry::W;
    }

    // ATOMIC RESERVE (b91 corruption fix): the old shape mapped every
    // segment page first and added the VMA LAST — a same-mm mmap landing
    // in the (read-lock-picked, long unmapped) window made add_vma fail,
    // and the rollback munmapped the COLLIDING mapping after this loop's
    // map_user_page had already overwritten its demand PTEs. Reserving
    // the VMA before any PTE work makes the range exclusively ours; the
    // map loop below can then only ever install into our own VMA, and
    // the hole rollback munmaps exactly our own range.
    let mut vma_flags = VmaFlags::from_bits(VmaFlags::READ | VmaFlags::SHARED);
    if !shm_readonly {
        vma_flags = VmaFlags::from_bits(VmaFlags::READ | VmaFlags::WRITE | VmaFlags::SHARED);
    }

    let mut vma = Vma::new(
        VirtAddr::new(attach_addr),
        VirtAddr::new(attach_addr + size_aligned),
        vma_flags,
    );
    vma.set_type(VmaType::SharedMemory);
    vma.set_origin(crate::mm::vma::VmaOrigin::from_bits(
        crate::mm::vma::VmaOrigin::SHM,
    ));
    vma.set_file_fd(shmid);
    vma.set_file_size(segsz);

    let release_reservation = || {
        let slots = SHM_IDS.slots.lock();
        if let Some(ref entry) = slots[idx] {
            entry.inner.nattch.fetch_sub(1, Ordering::Relaxed);
        }
    };
    let attach_addr = if attach_addr == 0 {
        // The kernel places the attachment: the gap and the insertion in
        // one write hold (MmStruct::add_vma_placed).
        match addr_space.add_vma_placed(&mut vma) {
            Ok(start) => start.as_usize(),
            Err(_) => {
                release_reservation();
                return -(errno::ENOMEM as i64);
            }
        }
    } else {
        if addr_space.add_vma(vma).is_err() {
            // A concurrent mapper won the named range (a fixed-address
            // request raced): undo the reservation and fail — never unmap
            // the winner's range.
            release_reservation();
            return -(errno::ENOMEM as i64);
        }
        attach_addr
    };

    // Map each page — OUTSIDE the SHM_IDS lock.
    for (i, &phys) in phys_pages.iter().enumerate() {
        if phys == 0 {
            // Segment hole (snapshot raced a concurrent teardown of a
            // sparse segment): treat as fatal and roll back.
            let rollback_size = i * PAGE_SIZE;
            if rollback_size > 0 {
                let _ = addr_space.munmap(VirtAddr::new(attach_addr), rollback_size);
            }
            {
                let slots = SHM_IDS.slots.lock();
                if let Some(ref entry) = slots[idx] {
                    entry.inner.nattch.fetch_sub(1, Ordering::Relaxed);
                }
            }
            return -(errno::ENOMEM as i64);
        }
        // INV-SHM-ATTACH-1 — attach_addr + i*PAGE_SIZE is page-aligned
        // and within the newly allocated VMA range; phys is a valid page
        // from get_zeroed_page; root_ppn is the current process's page
        // table root (audited edge performs lock+map+refcount).
        crate::ipc::edges::shm_map_page_take_ref(
            root_ppn,
            (attach_addr + i * PAGE_SIZE) as u64,
            phys as u64,
            pte_flags,
        );
    }

    // Flush TLB after modifying page table entries for the mapping.
    crate::arch::mm::flush_tlb_all();

    attach_addr as i64
}

/// The records `sys_shmdt(shmaddr)` removes, in address order, with the id
/// of their segment (the reference's ksys_shmdt). `None` when no attachment
/// was made at `shmaddr`.
///
/// A whole attachment starts at its attach address with offset 0; mprotect
/// and munmap split it into fragments whose offsets are their distances
/// from that address. The first shared memory record whose offset equals
/// its distance from `shmaddr` is therefore a fragment of the attachment
/// made at `shmaddr`: it names the segment and its size. The records that
/// follow are fragments of the same attachment as long as they lie within
/// that size of `shmaddr` and carry the same distance as their offset.
/// Another attachment of the same segment is not a fragment: its offset is
/// 0 and its distance from `shmaddr` is not.
pub(crate) fn shmdt_pieces(
    vmas: &crate::mm::vma::VmaManager,
    shmaddr: usize,
) -> Option<(i32, alloc::vec::Vec<(usize, usize)>)> {
    let mut shmid = 0;
    let mut size = 0;
    let mut pieces: alloc::vec::Vec<(usize, usize)> = alloc::vec::Vec::new();
    // The records that start at shmaddr or later.
    for vma in vmas.iter_after(VirtAddr::new(shmaddr.saturating_sub(PAGE_SIZE))) {
        let start = vma.start().as_usize();
        let end = vma.end().as_usize();
        if !pieces.is_empty() && end - shmaddr > size {
            break;
        }
        if vma.vma_type() != VmaType::SharedMemory
            || vma.file_fd() < 0
            || start < shmaddr
            || start - shmaddr != vma.offset()
        {
            continue;
        }
        if pieces.is_empty() {
            shmid = vma.file_fd();
            size = ((vma.file_size() as usize) + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        } else if vma.file_fd() != shmid {
            continue;
        }
        pieces.push((start, end));
    }
    if pieces.is_empty() {
        None
    } else {
        Some((shmid, pieces))
    }
}

/// sys_shmdt — Detach shared memory segment (NR 197)
pub fn sys_shmdt(args: [u64; 6]) -> i64 {
    let shmaddr = args[0] as usize;

    if shmaddr == 0 {
        return -(errno::EINVAL as i64);
    }

    let current = match crate::sched::current() {
        Some(t) => t,
        None => return -(errno::ESRCH as i64),
    };
    let addr_space = match current.address_space() {
        Some(as_) => as_,
        None => return -(errno::EINVAL as i64),
    };

    // The reference's ksys_shmdt: the records of the attachment made at
    // shmaddr (whole, or the fragments an mprotect or a munmap left of
    // it) and the segment they belong to. Until 2026-12-13 this took the
    // record that contained shmaddr and removed all of it: with two
    // attachments of one segment merged into one record (the merge rule
    // of Vma::can_merge), the first detach of the pair removed the other
    // thread's attachment too (LTP shm_test).
    let pieces: alloc::vec::Vec<(usize, usize)>;
    let shm_id;
    {
        let vma_mgr = addr_space.vma_read();
        match shmdt_pieces(&vma_mgr, shmaddr) {
            Some((id, found)) => {
                shm_id = id;
                pieces = found;
            }
            None => return -(errno::EINVAL as i64),
        }
    }

    // Decrement nattch and check for deferred destruction BEFORE munmap,
    // so the count is accurate when munmap removes the VMA.  This closes
    // the window where nattch was temporarily too high (F12-25) and the
    // TOCTOU race between VMA unlock and IPC lock (F12-24).
    let mut should_free = false;
    // RMID'd segments are marked deleted immediately; the last detach must
    // still find them to decrement nattch and perform the deferred free.
    let idx = match SHM_IDS.find_including_deleted(shm_id) {
        Some(i) => i,
        None => {
            // Segment already gone, just unmap
            for (start, end) in &pieces {
                let _ = addr_space.munmap(VirtAddr::new(*start), end - start);
            }
            return 0;
        }
    };
    {
        let mut slots = SHM_IDS.slots.lock();
        if let Some(ref mut entry) = slots[idx] {
            let old_nattch = entry.inner.nattch.fetch_sub(1, Ordering::Relaxed);
            entry.inner.lpid.store(crate::process::current_pid(), Ordering::Relaxed);
            entry.inner.shm_dtime.store(ipc_current_time(), Ordering::Relaxed);

            // Free segment if marked for destruction and no more attaches.
            // Mark deleted while still holding lock — prevents new attaches.
            if old_nattch == 1 && entry.inner.marked_destroy.load(Ordering::Relaxed) != 0 {
                entry.deleted = true;
                SHM_IDS.count.fetch_sub(1, Ordering::Relaxed);
                should_free = true;
            }
        }
    }

    // munmap handles both VMA removal and page table unmapping
    for (start, end) in &pieces {
        let _ = addr_space.munmap(VirtAddr::new(*start), end - start);
    }

    // Free slot after munmap (slot lock already released)
    if should_free {
        SHM_IDS.free_slot(shm_id);
    }

    // Flush TLB after unmapping page table entries.
    crate::arch::mm::flush_tlb_all();

    0
}

/// Detach a shared memory segment (called from exit_mmap).
/// Decrements nattch and frees the segment if marked_destroy && nattch == 0.
///
/// The nattch check and deletion marking are done under the same lock hold
/// to prevent a race where another thread attaches between dropping the lock
/// and calling remove/free_slot.
pub fn shm_detach_vma(shmid: i32) {
    // find_including_deleted: the segment may already be RMID-marked; the
    // last detach must still find it to run the deferred free.
    let idx = match SHM_IDS.find_including_deleted(shmid) {
        Some(i) => i,
        None => return,
    };
    let mut should_free = false;
    {
        let mut slots = SHM_IDS.slots.lock();
        if let Some(ref mut entry) = slots[idx] {
            let old_nattch = entry.inner.nattch.fetch_sub(1, Ordering::Relaxed);
            if old_nattch == 1 && entry.inner.marked_destroy.load(Ordering::Relaxed) != 0 {
                // Mark deleted while still holding lock — prevents new attaches.
                entry.deleted = true;
                SHM_IDS.count.fetch_sub(1, Ordering::Relaxed);
                should_free = true;
            }
        }
    }
    // Slot lock released. Safe to free the slot now — no new attaches possible.
    if should_free {
        SHM_IDS.free_slot(shmid);
    }
}

/// Attach a shared memory segment (called from fork).
/// Increments nattch for the inherited attachment.
pub fn shm_attach_vma(shmid: i32) {
    // find_including_deleted: a fork of a process holding an attachment to
    // an RMID-marked segment must still bump nattch (the child's later
    // detach will decrement it).
    let idx = match SHM_IDS.find_including_deleted(shmid) {
        Some(i) => i,
        None => return,
    };
    let slots = SHM_IDS.slots.lock();
    if let Some(ref entry) = slots[idx] {
        entry.inner.nattch.fetch_add(1, Ordering::Relaxed);
    }
}
