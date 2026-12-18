//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Memory Descriptor
//!
//! This module implements the mm_struct abstraction for describing process address spaces.
//!
//! Key fields:
//! - pgd: Page table base address
//! - mmap: VMA manager
//! - start_code/end_code: Code segment range
//! - start_data/end_data: Data segment range
//! - start_brk/brk: Heap region
//! - start_stack: Stack start address
//! - arg_start/arg_end: Command line arguments
//! - env_start/env_end: Environment variables
//! - total_vm: Total virtual memory page count
//! - locked_vm: Locked memory page count
//!
//! # Architecture Design
//!
//! `MmStruct` is a platform-independent data structure containing all mm_struct fields.
//! Architecture-specific operations (such as page table mapping) are implemented through:
//!
//! 1. Platform-independent methods defined in `impl MmStruct` (e.g., field accessors)
//! 2. Architecture-specific methods added in `arch/*/mm.rs` via extension traits or impl blocks
//!
//! This design follows a layered architecture:
//! - mm_struct is the generic memory descriptor
//! - Architecture-specific pte/pmd/pud/p4d/pgd operations are implemented in arch directory

extern crate alloc;

use core::sync::atomic::{AtomicI32, AtomicU64, AtomicUsize, AtomicU16, Ordering};
use crate::sync::rwlock::RwSpinlock;
use crate::sync::rwsem::Rwsem;
use crate::sync::spinlock::{Spinlock, SpinlockGuard, SpinlockIrqGuard};

use crate::mm::vma::{VmaManager, Vma, VmaFlags, VmaType};
use crate::mm::page::VirtAddr;
use crate::mm::pagemap::{MapError, Perm, PageTableType};

/// Capacity of the saved auxv, in u64 words (Linux AT_VECTOR_SIZE = 22
/// (type, value) pairs = 44 words).
pub const AT_VECTOR_SIZE: usize = 44;

// ============================================================================
// Leaf-PTE exclusion (INV-LOCK-7 — see docs/architecture/lock-ordering.md)
// ============================================================================

/// The global PTE epoch — the type of each arch's `PTE_MODIFY_LOCK`
/// static (arch/*/mm/mm_ops.rs).
///
/// * Exclusive holders (`lock` / `lock_irqsave`) get the OLD single-lock
///   semantics: they exclude against every leaf-PTE writer on the system.
///   On riscv64 (global mode) ALL PTE sections go through here; on x86_64
///   the remaining direct users are the ipc install paths (binder /
///   sysv_shm — IPC line's files), `map_user_region` and kernel-root /
///   unpublished-tree maps, none of which can reach the owning mm.
/// * Shared holders are per-mm PTE sections (x86_64 split mode, `PteLock`)
///   — they exclude against exclusive holders and against each other only
///   through the per-mm spinlock, so PTE writers on DIFFERENT mms run
///   concurrently.
pub struct GlobalPteLock {
    pub(crate) raw: RwSpinlock<()>,
}

impl GlobalPteLock {
    pub const fn new() -> Self {
        Self { raw: RwSpinlock::new(()) }
    }

    /// Whole-domain exclusive PTE section (the old global lock).
    #[inline]
    pub fn lock(&self) -> crate::sync::rwlock::RwSpinlockWriteGuard<'_, ()> {
        self.raw.write()
    }

    /// Whole-domain exclusive PTE section, IRQs saved.
    #[inline]
    pub fn lock_irqsave(&self) -> crate::sync::rwlock::RwSpinlockIrqWriteGuard<'_, ()> {
        self.raw.write_irqsave()
    }

    /// Whole-domain exclusive PTE section, NON-BLOCKING.  Returns None
    /// when the section is held elsewhere.  For interrupt/softirq-context
    /// releasers (stack-align: the exited-stack vmap release runs from the
    /// timer softirq's task work, where spinning on a lock held by this
    /// cpu's own interrupted syscall — fork's kernel-root map section —
    /// is a silent self-deadlock; those callers must defer instead).
    #[inline]
    pub fn try_lock(&self) -> Option<crate::sync::rwlock::RwSpinlockWriteGuard<'_, ()>> {
        self.raw.try_write()
    }
}

/// Per-mm leaf-PTE exclusion lock (x86_64 split mode; see `GlobalPteLock`).
///
/// On non-x86_64 builds (`pte_lock_for` global mode) `lock*()` degrade to
/// the global exclusive section — the per-mm spin field is unused there.
pub struct PteLock {
    spin: Spinlock<()>,
}

impl PteLock {
    pub const fn new() -> Self {
        Self { spin: Spinlock::new(()) }
    }

    /// Per-mm PTE section: global epoch SHARED + this mm's spin.
    /// Writers of this mm serialize on the spin; writers of other mms
    /// run concurrently (shared epoch); global-mode writers still
    /// exclude (they need the epoch exclusive).
    ///
    /// Split mode on ALL architectures since the 2026-10-31 perf review:
    /// riscv64 (the primary target) previously degraded to the global
    /// exclusive section, serializing every PTE writer of every mm
    /// system-wide — demand faults, COW faults, brk, unmap and the fork
    /// walk all queued on one spinlock. The arch hooks that still need
    /// whole-domain exclusion (map_user_region, foreign IPC installs)
    /// keep calling GlobalPteLock::lock* directly.
    #[inline]
    pub fn lock(&self) -> PteGuard<'_> {
        let read = crate::arch::mm::mm_ops::PTE_MODIFY_LOCK.raw.read();
        let spin = self.spin.lock();
        PteGuard { _spin: spin, _epoch: read }
    }

    /// `lock()` with IRQs saved for the whole section.
    #[inline]
    #[track_caller]
    pub fn lock_irqsave(&self) -> PteIrqGuard<'_> { // track_caller: syscost site attribution
        let read = crate::arch::mm::mm_ops::PTE_MODIFY_LOCK.raw.read_irqsave();
        let spin = self.spin.lock_irqsave();
        PteIrqGuard { _spin: spin, _epoch: read }
    }
}

/// Guard of a `PteLock::lock()` section. Fields drop innermost-first
/// (declaration order): the mm spin releases before the epoch.
/// Split mode on all architectures (see PteLock::lock).
pub struct PteGuard<'a> {
    _spin: SpinlockGuard<'a, ()>,
    _epoch: crate::sync::rwlock::RwSpinlockReadGuard<'a, ()>,
}

/// Guard of a `PteLock::lock_irqsave()` section.
pub struct PteIrqGuard<'a> {
    _spin: SpinlockIrqGuard<'a, ()>,
    _epoch: crate::sync::rwlock::RwSpinlockIrqReadGuard<'a, ()>,
}

/// PTE-section handle for page-table trees that have NO owning MmStruct:
/// exec's not-yet-published error-path guard tree, the part of a child's
/// tree a fork copy left behind, and the synthetic test trees. Those trees
/// have no concurrent mm-side writers by construction; the handle still
/// gives the teardown chunks a real section (and on non-x86_64, the full
/// global exclusion).
pub static FRESH_TREE_PTE_LOCK: PteLock = PteLock::new();

/// Release the part of a child's tree a fork copy left behind when it
/// stopped (`copy_page_table_cow` hands the root back through its
/// `partial` argument). The walk is the one a child's exit runs: it
/// drops the references, the page-cache pins and the swap slot
/// references the copy had taken, and returns the page-table pages.
/// Nothing owns the tree yet. The teardown takes PTE sections and may
/// schedule, so the caller holds none: on riscv64 and aarch64 the fork
/// walk runs under the parent's PTE section, and this runs after it.
pub fn release_partial_fork_tree(root_ppn: u64) {
    crate::arch::mm::free_user_page_tables(&FRESH_TREE_PTE_LOCK, root_ppn, &[]);
}

/// Memory Descriptor
///
/// Structure describing a process's complete address space.
pub struct MmStruct {
    // ==================== Page Table Management ====================
    /// Page table root PPN (Page Global Directory)
    pub pgd: u64,

    /// Address Space ID for TLB management
    /// 0 means not allocated or kernel ASID
    asid: AtomicU16,

    /// Leaf-PTE exclusion lock for THIS address space (INV-LOCK-7; the
    /// vestigial RwSpinlock `pgd_lock` that never had a caller, replaced
    /// by the per-mm PTE lock). Acquired only through `pte_lock()` /
    /// the arch hook `arch::mm::mm_ops::pte_lock_for(&mm)`.
    pte_lock: PteLock,

    /// Whole-syscall surgery lock for THIS address space (hp89 hunt, the
    /// mremap-move race): mm syscalls that run as MULTI-STEP sequences
    /// with dropped internal guards (mremap's mmap-new -> copy -> munmap-
    /// old move; munmap's multi-piece cursor walk; brk's shrink; madvise's
    /// zap; mmap's MAP_FIXED teardown+install) take this for the WHOLE
    /// call, so sibling CLONE_VM threads can never interleave their own
    /// surgery into the gaps. This is the reference kernel's mmap_lock
    /// (write) role, scoped to the syscall layer; the internal vma/pte
    /// guards stay as they are (the copy loop's pte section already
    /// excludes same-mm leaf writers — the residual hole was the gap
    /// BEFORE the copy, where a sibling munmap/mremap cleared the move
    /// SOURCE and copy_old_to_new_pages then silently installed NOTHING
    /// at the destination, fault-filling ZERO pages: the mallocng
    /// zeroed-metadata signature).
    mm_surgery: Rwsem<()>,

    /// VMA manager. SLEEPABLE rwsem (the mmap_lock shape, linux-6.6
    /// kernel/locking/rwsem.c — see sync/rwsem.rs): mm paths hold
    /// this across slow work (pagefault COW under a read guard while
    /// page allocation crawls; VmaManager::add under the write
    /// guard), and the former pure spinner monopolized CPUs whenever
    /// a slow reader met a pending writer (the 52nd's §6b evidence).
    /// Waiters now SLEEP; held sections are preemptible. Position in
    /// the lock graph is unchanged (INV-LOCK-7: vma lock above the
    /// PTE section, above page_desc).
    vma_manager: Rwsem<VmaManager>,

    /// Pinned file references for file-backed VMAs, keyed by VMA start
    /// address. Linux's VMA holds vm_file (a refcounted struct file) that
    /// keeps the file alive after the mapping fd is closed; Rux VMAs only
    /// store the fd NUMBER, and demand faults resolved it through the
    /// process fd table — after the dynamic linker maps a DSO and closes
    /// its fd, every later demand fill silently produced ZERO pages (the
    /// get_file_fd lookup failed) and ld.so died parsing zero ELF data.
    /// This pin table is the vm_file equivalent.
    vma_files: RwSpinlock<alloc::collections::BTreeMap<usize, alloc::sync::Arc<crate::fs::file::File>>>,

    /// Address space type
    space_type: PageTableType,

    // ==================== Segment Ranges ====================
    /// Code segment start address
    start_code: AtomicUsize,

    /// Code segment end address
    end_code: AtomicUsize,

    /// Data segment start address
    start_data: AtomicUsize,

    /// Data segment end address
    end_data: AtomicUsize,

    // ==================== Heap Management ====================
    /// Heap start address (minimum brk value)
    start_brk: AtomicUsize,

    /// Current heap pointer (current brk value) — the SINGLE authority
    /// for the break (GNOME trim face, 2026-11-07/c127e4bc1): one break
    /// per address space, shared by every thread, like the reference's
    /// mm->brk. Task::brk is only a synced copy for fork/exec readers.
    brk: AtomicUsize,

    // ==================== Stack Management ====================
    /// Stack start address (stack top)
    start_stack: AtomicUsize,

    /// Stack limit (minimum stack address, stack can grow down to this)
    /// This is the maximum size limit for stack expansion
    stack_limit: AtomicUsize,

    // ==================== Arguments and Environment Variables ====================
    /// Command line arguments start address
    arg_start: AtomicUsize,

    /// Command line arguments end address
    arg_end: AtomicUsize,

    /// Environment variables start address
    env_start: AtomicUsize,

    /// Environment variables end address
    env_end: AtomicUsize,

    /// Saved auxiliary vector (core dump NT_AUXV source).
    ///
    /// Linux keeps the exec-time auxv in mm->saved_auxv so a later core
    /// dump can emit NT_AUXV without walking the (possibly clobbered)
    /// user stack. AT_VECTOR_SIZE-sized word array: (type, value) pairs,
    /// terminated by the AT_NULL pair written by copy_strings; entries
    /// past the terminator stay zero.
    saved_auxv: RwSpinlock<[u64; AT_VECTOR_SIZE]>,

    // ==================== Virtual Memory Statistics ====================
    /// Total virtual memory page count
    total_vm: AtomicU64,

    /// Locked memory page count
    locked_vm: AtomicU64,

    /// Pinned memory page count
    pinned_vm: AtomicU64,

    /// Data segment page count
    data_vm: AtomicU64,

    /// Executable segment page count
    exec_vm: AtomicU64,

    /// Stack page count
    stack_vm: AtomicU64,

    /// Resident set size in pages (review 4.14: OOM badness input).
    /// Incremented when a page is installed into this address space by a
    /// fault, decremented per zapped PTE in unmap_pages. COW-fork shared
    /// pages are counted only in the mm that faults them in after the
    /// break (approximation — no per-PTE accounting).
    rss: AtomicU64,

    // ==================== mmap Region Management ====================
    /// mmap region base address
    mmap_base: AtomicUsize,


    /// Highest virtual memory end address
    highest_vm_end: AtomicUsize,

    // ==================== Reference Counting ====================
    /// User count: number of threads sharing this mm
    mm_users: AtomicI32,

    /// Reference count: lifetime reference of mm_struct
    mm_count: AtomicI32,

    // ==================== Other Fields ====================
    /// Flags
    flags: AtomicU64,

    /// Owning task (optional)
    owner_pid: AtomicI32,

    /// Inode key of the exec'd image this mm holds a text denial on
    /// (the mm->exe_file stand-in: reference deny_write_access at exec,
    /// allow at the last mm's death). None until this mm's first exec
    /// commit; fork's copy_mm duplicates it with one more hold. Written
    /// once by the owning task at exec commit (or by fork before the
    /// child is published), read at Drop (single, last-Arc) — the lock
    /// only provides interior mutability through the Arc, never
    /// contends.
    exe_text_key: Spinlock<Option<(u64, u64)>>,

    /// CPUs that may hold cached user translations of this mm (Linux
    /// mm_cpumask shape, OH boot lane 2026-11-12) — the exact predicate
    /// a TLB shootdown needs.
    ///
    /// Set in context_switch/exec BEFORE the incoming CR3 write. On
    /// x86_64 with PCID OFF (every plain CR3 write fully flushes the
    /// TLB), the bit is CLEARED on switching away (lazy mask): the mask
    /// tracks "CPUs currently running this mm", so a single-threaded
    /// process's shootdown sends ZERO IPIs. With PCID on (NOFLUSH
    /// tagged writes keep entries alive across switches) the mask is
    /// grow-only — over-IPIs, never under-IPIs.
    ///
    /// Correctness: a CPU's stale entries can only be created by an
    /// incoming CR3 write, which is preceded by its bit-set and — MOV
    /// to CR3 being serializing — the bit-set is globally performed
    /// before any cached entry exists; a sender that has already
    /// cleared the PTEs and then reads the mask with Acquire sees every
    /// CPU that can hold old entries (single-variable coherence). The
    /// clear runs with IRQs off before the outgoing flush-on-write, so
    /// no translation window straddles the clear.
    cpu_mask: AtomicU64,
}

/// The file a new mapping maps. It is installed with the mapping's
/// record in the step that makes the record visible, as the reference
/// sets `vm_file` and `vm_pgoff` before it links a VMA.
///
/// A record patched after its insertion is, until then, a file mapping
/// without a file. Every file arm of the page fault handler keys on the
/// descriptor number, so a fault of another thread of the process in
/// that window found none of them and mapped a writable zero page in
/// place of the file's page; the next store of either thread landed
/// there and never reached the file (LTP mmap1, 2026-12-18).
#[derive(Clone)]
pub struct VmaFile {
    /// The descriptor the mapping was made through; -1 for none.
    pub fd: i32,
    /// The file's size when the mapping was made.
    pub size: u64,
    /// The file offset of the mapping's first byte.
    pub offset: usize,
    /// The file, kept for the life of the mapping.
    pub file: Option<alloc::sync::Arc<crate::fs::file::File>>,
}

impl VmaFile {
    /// No file: an anonymous or device mapping.
    pub const NONE: VmaFile = VmaFile {
        fd: -1,
        size: 0,
        offset: 0,
        file: None,
    };

    /// True when the mapping names a file.
    pub fn is_some(&self) -> bool {
        self.fd >= 0
    }

    /// Put the file's attributes on a record that is not visible yet.
    pub(crate) fn set_on(&self, vma: &mut Vma) {
        if self.fd < 0 {
            return;
        }
        vma.set_file_fd(self.fd);
        vma.set_file_size(self.size);
        vma.set_offset(self.offset);
        vma.set_file_id(self.file_id());
    }

    /// The identity of the open file for `Vma::can_merge`: the address
    /// of the kept file, 0 when none is kept.
    pub(crate) fn file_id(&self) -> usize {
        self.file
            .as_ref()
            .map_or(0, |f| alloc::sync::Arc::as_ptr(f) as usize)
    }
}

/// MmStruct flags
pub struct MmFlags;
impl MmFlags {
    /// Core dump in progress
    pub const MMF_DUMP_CORE: u64 = 0x00000001;
    /// Skip shared mappings
    pub const MMF_DUMP_SKIP_SHARED: u64 = 0x00000002;
    /// Skip private mappings
    pub const MMF_DUMP_SKIP_PRIVATE: u64 = 0x00000004;
    /// Dumped
    pub const MMF_DUMPED: u64 = 0x00000008;
    /// OOM notification disabled
    pub const MMF_OOM_DISABLE: u64 = 0x00000010;
    /// OOM score adjustment
    pub const MMF_OOM_SCORE_ADJ: u64 = 0x00000020;
}

impl MmStruct {
    /// Create a new memory descriptor
    ///
    /// # Arguments
    /// - `pgd`: Page table root PPN
    /// - `space_type`: Address space type
    ///
    /// Contract: the caller must ensure `pgd` points to a valid page
    /// table (the constructor only records it — no dereference happens
    /// here; the old unsafe marker was vestigial).
    pub fn new(pgd: u64, space_type: PageTableType) -> Self {
        use super::vma::RiscVAddressSpaceLayout;
        use super::vma::AddressSpaceLayout;

        // Teardown-race guard (mm/deferred_free.rs): register this
        // struct's size class so its heap frees are time-deferred — an
        // unaccounted &MmStruct borrower preempted mid-syscall must not
        // resume on heap-reused memory. The size that matters is the ARC
        // ALLOCATION's: alloc::sync::Arc<MmStruct> frees a block holding
        // ArcInner { strong, weak, MmStruct } — 16 bytes of refcount
        // header before the struct (rounding to the 8-byte header align).
        // Registering bare size_of::<MmStruct>() matched nothing and the
        // freed slot was reused as string data within microseconds
        // (exitwalk: PT-WALK-STALE roots spelled ASCII). First writer
        // wins; both sizes are compile-time constants, so idempotent.
        crate::mm::deferred_free::register_deferred_size(
            (2 * core::mem::size_of::<usize>()) + core::mem::size_of::<MmStruct>(),
        );

        // Leg-17 leak census: creation-side twin of memwatch::MM_DROPS —
        // both gated on User spaces so live_mm = MM_NEWS - MM_DROPS.
        if space_type == PageTableType::User {
            crate::debug::memwatch::MM_NEWS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }

        let vma_manager = VmaManager::new();
        let brk_default = if space_type == PageTableType::User {
            super::vma::RiscVAddressSpaceLayout::heap_start()
        } else {
            0
        };

        let mmap_base = if space_type == PageTableType::User {
            // mmap region starts after heap region
            super::vma::RiscVAddressSpaceLayout::heap_end()
        } else {
            0
        };

        Self {
            pgd,
            asid: AtomicU16::new(0),  // Will be allocated on first use
            pte_lock: PteLock::new(),
            mm_surgery: Rwsem::new("mm-surgery", ()),
            vma_manager: Rwsem::new("vma-lock", vma_manager),
            vma_files: RwSpinlock::new(alloc::collections::BTreeMap::new()),
            space_type,
            // Segment ranges
            start_code: AtomicUsize::new(0),
            end_code: AtomicUsize::new(0),
            start_data: AtomicUsize::new(0),
            end_data: AtomicUsize::new(0),
            // Heap management
            start_brk: AtomicUsize::new(brk_default),
            brk: AtomicUsize::new(brk_default),
            // Stack management
            start_stack: AtomicUsize::new(0),
            stack_limit: AtomicUsize::new(0),
            // Arguments and environment variables
            arg_start: AtomicUsize::new(0),
            arg_end: AtomicUsize::new(0),
            env_start: AtomicUsize::new(0),
            env_end: AtomicUsize::new(0),
            saved_auxv: RwSpinlock::new([0; AT_VECTOR_SIZE]),
            // Virtual memory statistics
            total_vm: AtomicU64::new(0),
            locked_vm: AtomicU64::new(0),
            pinned_vm: AtomicU64::new(0),
            data_vm: AtomicU64::new(0),
            exec_vm: AtomicU64::new(0),
            stack_vm: AtomicU64::new(0),
            rss: AtomicU64::new(0),
            // mmap region
            mmap_base: AtomicUsize::new(mmap_base),
            highest_vm_end: AtomicUsize::new(0),
            // Reference counting
            mm_users: AtomicI32::new(1),
            mm_count: AtomicI32::new(1),
            // Other
            flags: AtomicU64::new(0),
            owner_pid: AtomicI32::new(-1),
            exe_text_key: Spinlock::new(None),
            cpu_mask: AtomicU64::new(0),
        }
    }

    /// Create a shared page table memory descriptor (for fork)
    pub fn new_shared(pgd: u64, space_type: PageTableType, brk: VirtAddr) -> Self {
        let mut mm = Self::new(pgd, space_type);
        mm.start_brk.store(brk.as_usize(), Ordering::Release);
        mm.brk.store(brk.as_usize(), Ordering::Release);
        mm
    }

    /// Create a memory descriptor with specified type
    ///
    /// This is an alias for `new()`, providing an interface compatible with the old `AddressSpace::new_with_type`
    pub fn new_with_type(pgd: u64, space_type: PageTableType) -> Self {
        Self::new(pgd, space_type)
    }

    /// Create kernel address space (convenience method)
    pub fn new_kernel(pgd: u64) -> Self {
        Self::new(pgd, PageTableType::Kernel)
    }

    /// Create user address space (convenience method)
    pub fn new_user(pgd: u64) -> Self {
        Self::new(pgd, PageTableType::User)
    }

    /// Exec commit (do_execve success on THIS mm): record the executed
    /// image's text hold. The caller has already taken the hold
    /// (fs::locks::inode_text_hold_acquire_key); while it is live a
    /// write-mode open/creat of the image fails ETXTBSY (reference
    /// deny_write_access held via mm->exe_file; LTP creat07). Re-exec
    /// overwrites: the previous mm (with its hold) is dropped separately.
    pub fn set_exe_text_key(&self, key: (u64, u64)) {
        *self.exe_text_key.lock() = Some(key);
    }

    /// copy_mm (fork without CLONE_VM): the child's mm duplicates the
    /// exe text reference — reference dup_mm's get_file(mm->exe_file) —
    /// so the write denial lives until the last fork descendant exits.
    pub fn inherit_exe_text(&self, parent: &MmStruct) {
        if let Some(key) = *parent.exe_text_key.lock() {
            crate::fs::locks::inode_text_hold_acquire_key(key);
            *self.exe_text_key.lock() = Some(key);
        }
    }

    // ==================== Basic Accessors ====================

    /// Get page table root PPN
    #[inline]
    pub fn pgd(&self) -> u64 {
        self.pgd
    }

    /// Get page table root PPN (compatible alias)
    #[inline]
    pub fn root_ppn(&self) -> u64 {
        self.pgd
    }

    /// Get ASID (Address Space ID)
    #[inline]
    pub fn asid(&self) -> u16 {
        self.asid.load(Ordering::Acquire)
    }

    /// Set ASID
    #[inline]
    pub fn set_asid(&self, asid: u16) {
        self.asid.store(asid, Ordering::Release);
    }

    /// Record that THIS cpu is about to load (or has loaded) this mm's
    /// root — the TLB-shootdown mask (see `cpu_mask`). Must be called
    /// BEFORE the CR3 write so a concurrent shootdown that has already
    /// cleared PTEs cannot miss this CPU (see field doc).
    #[inline]
    pub fn note_tlb_cpu(&self, cpu: usize) {
        if cpu >= 64 {
            return;
        }
        self.cpu_mask.fetch_or(1u64 << cpu, Ordering::Release);
    }

    /// Drop THIS cpu from the shootdown mask on switching AWAY from the
    /// mm (the mask's lazy half, x86_64 PCID-off discipline). Valid ONLY
    /// when the switch-away's CR3 write flushes the whole TLB (PCID off:
    /// every plain CR3 write is a full flush) — with PCID on the caller
    /// must NOT clear (cached entries survive the switch under the mm's
    /// PCID tag; the grow-only mask stays conservative there).
    ///
    /// Ordering (why a concurrently-faulting CPU cannot be missed):
    /// - clear-side: the clear runs in context_switch with IRQs off,
    ///   BEFORE the outgoing CR3 write; no user translation can occur
    ///   between them, and the write itself flushes every entry.
    /// - set-side: `note_tlb_cpu` precedes the incoming CR3 write, and
    ///   MOV-to-CR3 is a serializing instruction (SDM Vol 3 §8.3), so
    ///   the bit-set is globally performed before any entry the load
    ///   caches exists; a flush whose PTE-clear precedes its Acquire
    ///   mask read therefore sees every CPU that cached old entries.
    #[inline]
    pub fn clear_tlb_cpu(&self, cpu: usize) {
        if cpu >= 64 {
            return;
        }
        self.cpu_mask.fetch_and(!(1u64 << cpu), Ordering::Release);
    }

    /// Snapshot of the ever-loaded CPU mask for shootdown filtering.
    /// Callers that have just cleared PTEs read this with Acquire: every
    /// CPU whose CR3 write preceded the clear is guaranteed present.
    #[inline]
    pub fn tlb_cpu_mask(&self) -> u64 {
        self.cpu_mask.load(Ordering::Acquire)
    }

    /// Allocate ASID for this address space
    /// Returns the allocated ASID
    ///
    /// Atomic (review 4.2): the old check-then-set let two CPUs racing on
    /// the same mm both observe `asid == 0`, both draw from the arch pool
    /// and the loser's store leaked its ASID permanently (pool exhaustion).
    /// Now a compare_exchange decides the single winner; the loser returns
    /// the already-installed value and frees its speculative allocation.
    pub fn alloc_asid(&self) -> Option<u16> {
        // Only user address spaces need ASIDs
        if self.space_type != PageTableType::User {
            return Some(0);  // Kernel uses ASID 0
        }

        // Fast path: already allocated
        let current = self.asid.load(Ordering::Acquire);
        if current != 0 {
            return Some(current);
        }

        // Draw a candidate, then CAS 0 -> candidate. Only the winner keeps it.
        let asid = crate::arch::mm::alloc_asid()?;
        match self.asid.compare_exchange(0, asid, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => Some(asid),
            Err(winner) => {
                // Lost the race: another thread installed an ASID first.
                crate::arch::mm::free_asid(asid);
                Some(winner)
            }
        }
    }

    /// Free ASID for this address space
    pub fn free_asid(&self) {
        let asid = self.asid.swap(0, Ordering::AcqRel);
        if asid != 0 && self.space_type == PageTableType::User {
            crate::arch::mm::free_asid(asid);
        }
    }

    // ==================== Per-mm PTE Lock ====================

    /// The mm's leaf-PTE exclusion lock (INV-LOCK-7).
    ///
    /// A PTE section = global epoch SHARED + this spinlock (x86_64 split
    /// mode): two writers of the SAME mm serialize here, writers of
    /// DIFFERENT mms run concurrently, and the remaining global-mode
    /// users (ipc installs, kernel-root/unpublished-tree maps, every
    /// riscv64 site) hold the epoch EXCLUSIVE so they still exclude
    /// against everyone. See docs/architecture/lock-ordering.md.
    #[inline]
    pub fn pte_lock(&self) -> &PteLock {
        &self.pte_lock
    }

    /// Whole-syscall mm-surgery section (see the field doc): acquired by
    /// the mm syscall layer around multi-step surgery so sibling
    /// CLONE_VM threads cannot interleave into the gaps.
    ///
    /// oh-crash 91st: this is a SLEEPABLE Rwsem write section, not a
    /// Spinlock. The Spinlock shape was illegal by this crate's own
    /// rules (spinlock.rs: "a Spinlock section must stay short by
    /// construction" / "every lock that may be held across blocking is
    /// a SleepMutex, never a Spinlock"): every mm syscall holds
    /// mm_surgery across vma_manager read/write acquisition, and the
    /// vma rwsem PARKS on contention — so the surgery holder slept
    /// while 7 sibling CPUs spun on mm_surgery non-preemptibly, waking
    /// nobody. hp91a (pristine userdata, first boot): all-CPU spin at
    /// 51.5s on the surgery lock + the vma wait_lock, six PREEMPT-HEAL
    /// events un-stranding parked threads carrying count=0x10001 (the
    /// parked-with-the-surgery-preempt-disable shape), launcher never
    /// spawns. As the reference mmap_lock(write) role, the correct
    /// primitive is a rwsem: waiters park (no CPU burn, no wake-IPI
    /// starvation), and the grant machinery is the same one
    /// vma_manager already uses inside a Box'd MmStruct.
    pub fn mm_surgery_guard(
        &self,
    ) -> crate::sync::rwsem::RwsemWriteGuard<'_, ()> {
        self.mm_surgery.write()
    }

    /// Get address space type
    #[inline]
    pub fn space_type(&self) -> PageTableType {
        self.space_type
    }

    // ==================== Segment Range Accessors ====================

    /// Get code segment start address
    #[inline]
    pub fn start_code(&self) -> usize {
        self.start_code.load(Ordering::Acquire)
    }

    /// Set code segment start address
    #[inline]
    pub fn set_start_code(&self, addr: usize) {
        self.start_code.store(addr, Ordering::Release);
    }

    /// Get code segment end address
    #[inline]
    pub fn end_code(&self) -> usize {
        self.end_code.load(Ordering::Acquire)
    }

    /// Set code segment end address
    #[inline]
    pub fn set_end_code(&self, addr: usize) {
        self.end_code.store(addr, Ordering::Release);
    }

    /// Get data segment start address
    #[inline]
    pub fn start_data(&self) -> usize {
        self.start_data.load(Ordering::Acquire)
    }

    /// Set data segment start address
    #[inline]
    pub fn set_start_data(&self, addr: usize) {
        self.start_data.store(addr, Ordering::Release);
    }

    /// Get data segment end address
    #[inline]
    pub fn end_data(&self) -> usize {
        self.end_data.load(Ordering::Acquire)
    }

    /// Set data segment end address
    #[inline]
    pub fn set_end_data(&self, addr: usize) {
        self.end_data.store(addr, Ordering::Release);
    }

    // ==================== Heap Management ====================

    /// Get heap start address
    #[inline]
    pub fn start_brk(&self) -> usize {
        self.start_brk.load(Ordering::Acquire)
    }

    /// Set heap start address
    #[inline]
    pub fn set_start_brk(&self, addr: usize) {
        self.start_brk.store(addr, Ordering::Release);
    }

    /// Get current brk value
    ///
    /// EXACT bytes, never page-masked: the reference kernel keeps
    /// mm->brk at the byte address the last brk() request named (pages
    /// are rounded at fault time), and brk(2) must read back exactly
    /// what it stored — LTP brk01 sets the break to pagesize*2-1 past
    /// the current one and fails the test on any masked read-back
    /// (VirtAddr::new masks low bits; the tuple constructor does not).
    #[inline]
    pub fn brk(&self) -> VirtAddr {
        VirtAddr(self.brk.load(Ordering::Acquire))
    }

    /// Set brk value
    #[inline]
    pub fn set_brk_val(&self, addr: usize) {
        self.brk.store(addr, Ordering::Release);
    }

    // ==================== Stack Management ====================

    /// Get stack start address
    #[inline]
    pub fn start_stack(&self) -> usize {
        self.start_stack.load(Ordering::Acquire)
    }

    /// Set stack start address
    #[inline]
    pub fn set_start_stack(&self, addr: usize) {
        self.start_stack.store(addr, Ordering::Release);
    }

    /// Get stack limit (minimum stack address)
    #[inline]
    pub fn stack_limit(&self) -> usize {
        self.stack_limit.load(Ordering::Acquire)
    }

    /// Set stack limit (minimum stack address)
    #[inline]
    pub fn set_stack_limit(&self, addr: usize) {
        self.stack_limit.store(addr, Ordering::Release);
    }

    // ==================== Arguments and Environment Variables ====================

    /// Get command line arguments start address
    #[inline]
    pub fn arg_start(&self) -> usize {
        self.arg_start.load(Ordering::Acquire)
    }

    /// Set command line arguments start address
    #[inline]
    pub fn set_arg_start(&self, addr: usize) {
        self.arg_start.store(addr, Ordering::Release);
    }

    /// Get command line arguments end address
    #[inline]
    pub fn arg_end(&self) -> usize {
        self.arg_end.load(Ordering::Acquire)
    }

    /// Set command line arguments end address
    #[inline]
    pub fn set_arg_end(&self, addr: usize) {
        self.arg_end.store(addr, Ordering::Release);
    }

    /// Get environment variables start address
    #[inline]
    pub fn env_start(&self) -> usize {
        self.env_start.load(Ordering::Acquire)
    }

    /// Set environment variables start address
    #[inline]
    pub fn set_env_start(&self, addr: usize) {
        self.env_start.store(addr, Ordering::Release);
    }

    /// Get environment variables end address
    #[inline]
    pub fn env_end(&self) -> usize {
        self.env_end.load(Ordering::Acquire)
    }

    /// Set environment variables end address
    #[inline]
    pub fn set_env_end(&self, addr: usize) {
        self.env_end.store(addr, Ordering::Release);
    }

    // ==================== Virtual Memory Statistics ====================

    /// Get total virtual memory page count
    #[inline]
    pub fn total_vm(&self) -> u64 {
        self.total_vm.load(Ordering::Acquire)
    }

    /// Add to total virtual memory page count
    #[inline]
    pub fn add_total_vm(&self, pages: u64) {
        self.total_vm.fetch_add(pages, Ordering::AcqRel);
    }

    /// Subtract from total virtual memory page count
    ///
    /// Saturating at 0 (like sub_rss): the counter is an accounting
    /// mirror of the live mapping, and an accounting gap must never wrap
    /// it around — a wrapped counter would make every later mapping look
    /// far past RLIMIT_AS.
    #[inline]
    pub fn sub_total_vm(&self, pages: u64) {
        let _ = self
            .total_vm
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| v.checked_sub(pages));
    }

    /// Release the virtual-size charge of the pages that leave the mapping.
    ///
    /// The reference kernel keeps `mm->total_vm` equal to the LIVE mapping
    /// size: every page that is unmapped leaves the count (kernel/mm/mmap.c:
    /// vm_stat_account(mm, vma->vm_flags, -nrpages) for each removed VMA).
    /// The VMA surgery removes whole VMAs and re-adds the preserved head
    /// and tail pieces, so only the part of each VMA that is actually
    /// unmapped is released — the preserved pieces stay charged.
    ///
    /// Without this the counter only ever grows: RLIMIT_AS (checked
    /// against mm->total_vm) would refuse mappings that fit, and the
    /// reported VmSize/vsize would describe every mapping the process ever
    /// made.
    pub fn release_unmapped_pages(
        &self,
        vma_start: usize,
        vma_end: usize,
        range_start: usize,
        range_end: usize,
    ) {
        let cut_start = vma_start.max(range_start);
        let cut_end = vma_end.min(range_end);
        if cut_end > cut_start {
            let pages = ((cut_end - cut_start) / crate::mm::page::PAGE_SIZE) as u64;
            self.sub_total_vm(pages);
        }
    }

    /// Get locked memory page count
    #[inline]
    pub fn locked_vm(&self) -> u64 {
        self.locked_vm.load(Ordering::Acquire)
    }

    /// Get pinned memory page count
    #[inline]
    pub fn pinned_vm(&self) -> u64 {
        self.pinned_vm.load(Ordering::Acquire)
    }

    /// Get data segment page count
    #[inline]
    pub fn data_vm(&self) -> u64 {
        self.data_vm.load(Ordering::Acquire)
    }

    /// Get executable segment page count
    #[inline]
    pub fn exec_vm(&self) -> u64 {
        self.exec_vm.load(Ordering::Acquire)
    }

    /// Get stack page count
    #[inline]
    pub fn stack_vm(&self) -> u64 {
        self.stack_vm.load(Ordering::Acquire)
    }

    // ==================== RSS (resident set) ====================

    /// Get resident set size in pages.
    #[inline]
    pub fn rss(&self) -> u64 {
        self.rss.load(Ordering::Acquire)
    }

    /// Add pages to the resident set (page installed by a fault).
    #[inline]
    pub fn add_rss(&self, pages: u64) {
        self.rss.fetch_add(pages, Ordering::AcqRel);
    }

    /// Subtract pages from the resident set (PTE zapped by unmap/exit).
    /// Saturating at 0 to keep the counter meaningful on accounting gaps.
    #[inline]
    pub fn sub_rss(&self, pages: u64) {
        let _ = self
            .rss
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                v.checked_sub(pages)
            });
    }

    // ==================== mmap Region ====================

    /// Get mmap base address
    #[inline]
    pub fn mmap_base(&self) -> usize {
        self.mmap_base.load(Ordering::Acquire)
    }

    /// Set mmap base address
    #[inline]
    pub fn set_mmap_base(&self, addr: usize) {
        self.mmap_base.store(addr, Ordering::Release);
    }

    /// Get highest virtual memory end address
    #[inline]
    pub fn highest_vm_end(&self) -> usize {
        self.highest_vm_end.load(Ordering::Acquire)
    }

    /// Update highest virtual memory end address
    ///
    /// Atomic max (review 4.2): the load/store pair lost updates when two
    /// threads mapped past the old ceiling concurrently.
    #[inline]
    pub fn update_highest_vm_end(&self, addr: usize) {
        let mut current = self.highest_vm_end.load(Ordering::Acquire);
        while addr > current {
            match self.highest_vm_end.compare_exchange_weak(
                current,
                addr,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
    }

    // ==================== Reference Counting ====================

    /// Increment user count (mm_users)
    /// Returns the value after increment
    #[inline]
    pub fn mm_users_inc(&self) -> i32 {
        self.mm_users.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Decrement user count (mm_users)
    /// Returns the value after decrement.
    ///
    /// Underflow-safe (review 4.2): the old fetch_sub decremented first and
    /// only warned, letting mm_users go negative and mask later double-free
    /// bugs. Like Linux's atomic_dec_and_test consumers, a decrement at
    /// <= 0 is refused outright.
    #[inline]
    pub fn mm_users_dec(&self) -> i32 {
        loop {
            let old = self.mm_users.load(Ordering::Acquire);
            if old <= 0 {
                crate::pr_warn!("mm_users underflow: mm_users_dec called at {}", old);
                return old;
            }
            match self.mm_users.compare_exchange_weak(
                old,
                old - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return old - 1,
                Err(_) => continue,
            }
        }
    }

    /// Decrement user count and return true if it reached zero.
    #[inline]
    pub fn mm_users_dec_and_test(&self) -> bool {
        self.mm_users_dec() == 0
    }

    /// Get user count
    #[inline]
    pub fn mm_users(&self) -> i32 {
        self.mm_users.load(Ordering::Acquire)
    }

    /// Increment reference count (mm_count)
    #[inline]
    pub fn mm_count_inc(&self) -> i32 {
        self.mm_count.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Decrement reference count (mm_count)
    ///
    /// Underflow-safe, mirroring mm_users_dec above.
    #[inline]
    pub fn mm_count_dec(&self) -> i32 {
        loop {
            let old = self.mm_count.load(Ordering::Acquire);
            if old <= 0 {
                crate::pr_warn!("mm_count underflow: mm_count_dec called at {}", old);
                return old;
            }
            match self.mm_count.compare_exchange_weak(
                old,
                old - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return old - 1,
                Err(_) => continue,
            }
        }
    }

    /// Decrement reference count and return true if it reached zero.
    #[inline]
    pub fn mm_count_dec_and_test(&self) -> bool {
        self.mm_count_dec() == 0
    }

    /// Get reference count
    #[inline]
    pub fn mm_count(&self) -> i32 {
        self.mm_count.load(Ordering::Acquire)
    }

    // ==================== Flags ====================

    /// Get flags
    #[inline]
    pub fn flags(&self) -> u64 {
        self.flags.load(Ordering::Acquire)
    }

    /// Set flags
    #[inline]
    pub fn set_flags(&self, flags: u64) {
        self.flags.store(flags, Ordering::Release);
    }

    /// Check if specified flag is set
    #[inline]
    pub fn has_flag(&self, flag: u64) -> bool {
        self.flags.load(Ordering::Acquire) & flag != 0
    }

    // ==================== Owner ====================

    /// Get owner PID
    #[inline]
    pub fn owner_pid(&self) -> i32 {
        self.owner_pid.load(Ordering::Acquire)
    }

    /// Set owner PID
    #[inline]
    pub fn set_owner_pid(&self, pid: i32) {
        self.owner_pid.store(pid, Ordering::Release);
    }

    // ==================== VMA Operations ====================

    /// Does the VMA covering `addr` allow writes?
    ///
    /// The COW write paths ask this before breaking a COW leaf.
    /// mprotect() drops W from a leaf but keeps its COW bit (so a later
    /// PROT_WRITE can restore it), so the leaf alone cannot tell "shared
    /// after fork" from "write-protected by the VMA" — the reference arch
    /// fault handlers check the VMA (access_error) before do_wp_page.
    /// Measured: a forked COW page under an mprotect(PROT_READ) VMA took
    /// the COW branch and the child's write WENT THROUGH.
    pub fn vma_allows_write(&self, addr: usize) -> bool {
        self.vma_read()
            .find(crate::mm::page::VirtAddr::new(addr))
            .is_some_and(|v| v.flags().is_writable())
    }

    /// Acquire VMA read lock. SLEEPABLE (rwsem, the mmap_read_lock
    /// shape): on contention the caller parks instead of spinning
    /// preempt-disabled; a held section is preemptible. Task/syscall
    /// context only.
    #[inline]
    pub fn vma_read(&self) -> crate::sync::rwsem::RwsemReadGuard<'_, VmaManager> {
        self.vma_manager.read()
    }

    /// Try-acquire VMA read lock (None when contended; never sleeps).
    /// Diagnostic callers in softirq context (the fuxstuck census)
    /// skip their decode on contention instead of blocking against a
    /// writer. Refuses while any waiter is queued or handoff is
    /// pending (down_read_trylock semantics).
    #[inline]
    pub fn vma_try_read(&self) -> Option<crate::sync::rwsem::RwsemReadGuard<'_, VmaManager>> {
        self.vma_manager.try_read()
    }

    /// 78th (ohw115): census-only snapshot of the VMA rwsem's raw
    /// owner word + count. When a thread is observed stuck mid-brk
    /// (sys=45 for minutes — ohw115 tid 344), the owner word names
    /// the founder: a WRITER pid (owner low bits) or READER-owned
    /// (bit set; count's reader units). Relaxed loads, no locking.
    #[inline]
    pub fn vma_rwsem_diag(&self) -> (usize, i64) {
        self.vma_manager.diag()
    }

    /// Acquire VMA write lock
    #[inline]
    /// Pin a file reference for a file-backed VMA (Linux vm_file hold).
    pub fn pin_vma_file(&self, vma_start: usize, file: alloc::sync::Arc<crate::fs::file::File>) {
        self.vma_files.write().insert(vma_start, file);
    }

    /// Drop the pinned file reference for a VMA being removed.
    pub fn unpin_vma_file(&self, vma_start: usize) {
        self.vma_files.write().remove(&vma_start);
    }

    /// Fetch the pinned file for a VMA (demand-fault fill source). The pin
    /// keeps the file alive even after the mapping fd was closed.
    pub fn get_vma_file(&self, vma_start: usize) -> Option<alloc::sync::Arc<crate::fs::file::File>> {
        self.vma_files.read().get(&vma_start).cloned()
    }

    /// Non-blocking `get_vma_file` for diagnostic callers that run under
    /// locks they must not spin against (pid-hash buckets, softirq): a
    /// busy map defers the decode instead of blocking the caller.
    pub fn try_get_vma_file(
        &self,
        vma_start: usize,
    ) -> Option<alloc::sync::Arc<crate::fs::file::File>> {
        let m = self.vma_files.try_read()?;
        m.get(&vma_start).cloned()
    }

    /// Pin the file of a mapping for the record that now covers `addr`,
    /// after the record's insertion and under the write hold that
    /// inserted it. The pin is keyed by that record's start: an insertion
    /// that merged into its predecessor made the record an earlier one,
    /// and a merge needs the same open file, so a pin there is this
    /// file's already (a pin keyed by any other address would never be
    /// found or dropped).
    pub(crate) fn pin_installed_file(
        &self,
        vma_mgr: &VmaManager,
        addr: usize,
        file: &VmaFile,
    ) {
        let Some(f) = file.file.as_ref() else {
            return;
        };
        if let Some(v) = vma_mgr.find(VirtAddr::new(addr)) {
            let start = v.start().as_usize();
            if self.get_vma_file(start).is_none() {
                self.pin_vma_file(start, f.clone());
            }
        }
    }

    /// Acquire VMA write lock. SLEEPABLE (rwsem, the mmap_write_lock
    /// shape): a contended writer first tries bounded optimistic
    /// spinning (only while the owner is on-CPU) and then parks
    /// uninterruptibly — it never spins the CPU away. Task/syscall
    /// context only.
    pub fn vma_write(&self) -> crate::sync::rwsem::RwsemWriteGuard<'_, VmaManager> {
        self.vma_manager.write()
    }

    /// Find VMA
    pub fn find_vma(&self, addr: VirtAddr) -> Option<Vma> {
        let vma_mgr = self.vma_read();
        vma_mgr.find(addr).cloned()
    }

    /// Add VMA and update statistics
    pub fn add_vma(&self, vma: Vma) -> Result<(), MapError> {
        let pages = vma.page_count() as u64;

        let mut vma_mgr = self.vma_write();
        vma_mgr.add(vma).map_err(|_| MapError::Invalid)?;

        // Update statistics
        self.add_total_vm(pages);

        // Update highest end address
        self.update_highest_vm_end(vma.end().as_usize());

        Ok(())
    }

    /// Add a mapping whose record was built without an address (start 0):
    /// the kernel places it in the first free gap of the mapping area.
    /// The choice and the insertion are ONE write hold, the way `mmap`
    /// places a mapping without a hint and the reference's `do_mmap`
    /// does (`get_unmapped_area` and `mmap_region` under
    /// `mmap_write_lock`). A shared memory attach that names no address
    /// goes through here: with the gap chosen under a read hold and the
    /// record inserted under a later write hold, two threads of one
    /// process were handed the same gap and the second attach failed
    /// with ENOMEM (LTP shm_test, thirty threads attaching and detaching
    /// at once). The record's address is the result.
    pub fn add_vma_placed(&self, vma: &mut Vma) -> Result<VirtAddr, MapError> {
        let size = vma.size();
        let mut vma_mgr = self.vma_write();
        let chosen = self.find_free_area_locked(&vma_mgr, size)?;
        vma.relocate(VirtAddr::new(chosen.as_usize()));
        let pages = vma.page_count() as u64;
        vma_mgr.add(*vma).map_err(|_| MapError::Invalid)?;
        drop(vma_mgr);

        // Update statistics
        self.add_total_vm(pages);

        // Update highest end address
        self.update_highest_vm_end(vma.end().as_usize());

        Ok(vma.start())
    }

    /// Remove VMA and update statistics
    pub fn remove_vma(&self, start: VirtAddr) -> Result<(), MapError> {
        let mut vma_mgr = self.vma_write();
        let vma = vma_mgr.get(start).cloned();

        if let Some(vma) = vma {
            let pages = vma.page_count() as u64;
            vma_mgr.remove(start).map_err(|_| MapError::NotMapped)?;
            self.sub_total_vm(pages);
            Ok(())
        } else {
            Err(MapError::NotMapped)
        }
    }

    // ==================== ELF Loading Helpers ====================

    /// Set code/data segment ranges based on ELF segment type
    ///
    /// Called during ELF loading to set start_code, end_code, start_data, end_data
    pub fn setup_segment_layout(
        &self,
        code_start: usize,
        code_end: usize,
        data_start: usize,
        data_end: usize,
        entry_point: usize,
    ) {
        self.set_start_code(code_start);
        self.set_end_code(code_end);
        self.set_start_data(data_start);
        self.set_end_data(data_end);

        // Update executable segment page count
        let code_pages = ((code_end.saturating_sub(code_start) + 4095) / 4096) as u64;
        self.exec_vm.store(code_pages, Ordering::Release);

        // Update data segment page count
        let data_pages = ((data_end.saturating_sub(data_start) + 4095) / 4096) as u64;
        self.data_vm.store(data_pages, Ordering::Release);

        // Update total page count
        self.add_total_vm(code_pages + data_pages);
    }

    /// Set up stack layout
    ///
    /// Set stack address and statistics
    pub fn setup_stack(&self, stack_top: usize, stack_size: usize) {
        self.set_start_stack(stack_top);

        let stack_pages = ((stack_size + 4095) / 4096) as u64;
        self.stack_vm.store(stack_pages, Ordering::Release);
        self.add_total_vm(stack_pages);

        // Update highest end address
        self.update_highest_vm_end(stack_top);
    }

    /// Set up command line arguments layout
    pub fn setup_argv(&self, arg_start: usize, arg_end: usize) {
        self.set_arg_start(arg_start);
        self.set_arg_end(arg_end);
    }

    /// Set up environment variables layout
    pub fn setup_envp(&self, env_start: usize, env_end: usize) {
        self.set_env_start(env_start);
        self.set_env_end(env_end);
    }

    /// Save the exec-time auxiliary vector for a later core dump
    /// (NT_AUXV source). `words` is (type, value) pairs ending with the
    /// AT_NULL pair; anything past the terminator or past
    /// AT_VECTOR_SIZE words is dropped.
    pub fn set_saved_auxv(&self, words: &[u64]) {
        let n = words.len().min(AT_VECTOR_SIZE);
        let mut auxv = self.saved_auxv.write();
        auxv[..n].copy_from_slice(&words[..n]);
    }

    /// Read back the saved auxiliary vector as (type, value) pairs up to
    /// and including the AT_NULL terminator. Returns an empty Vec when
    /// no auxv was ever saved.
    pub fn saved_auxv(&self) -> alloc::vec::Vec<u64> {
        let auxv = self.saved_auxv.read();
        // AT_NULL == 0 terminates the pair list.
        let mut n = 0;
        while n + 1 < AT_VECTOR_SIZE && auxv[n] != 0 {
            n += 2;
        }
        if n == 0 {
            return alloc::vec::Vec::new();
        }
        // Include the AT_NULL pair itself (n points AT it), clamped to the
        // array for a completely full vector with no terminator.
        let end = (n + 2).min(AT_VECTOR_SIZE);
        auxv[..end].to_vec()
    }
}

// Send/Sync proofs live in mm::edges (INV-MM-2 family) — the Arc'd mm
// crosses threads only through the pinned-reference discipline the
// edges document.

impl Drop for MmStruct {
    fn drop(&mut self) {
        // Exec text hold (reference allow_write_access at the final mmput):
        // this mm dying releases its share of the write denial on the
        // exec'd image — the last drop re-enables write opens of the file.
        if let Some(key) = self.exe_text_key.lock().take() {
            crate::fs::locks::inode_text_hold_release(key);
        }

        // Free ASID
        self.free_asid();

        // Free page tables when the last reference is dropped
        // Only free for user address spaces (not kernel)
        //
        // Per-VMA teardown note (review 4.2, "Drop does not walk the VMA tree"): the actual
        // page teardown walks the PAGE TABLES (free_user_page_tables visits
        // every leaf PTE, does page_remove_rmap + put_page and frees the
        // page-table pages). Driving VmaManager::unmap_pages per VMA here
        // would put_page every resident page a SECOND time (double free).
        // The VMA tree itself is released with the struct. RSS/LRU stats
        // are already drained by that PTE walk.
        if self.space_type == PageTableType::User {
            crate::debug::memwatch::MM_DROPS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);

            // forkprof (cmdline forkprof=1): drop-phase split — VMA
            // release / grace wait / page-table free.
            let fp = crate::debug::forkprof::on();
            if fp {
                crate::debug::forkprof::bump(crate::debug::forkprof::S_MM_DROPS, 1);
            }
            let fp_t_vma = if fp { crate::debug::forkprof::now() } else { 0 };

            // ===== SysV shm detach (exactly once, Linux exit_mmap parity) =====
            // nattch must drop exactly once per mm, at the point its address
            // space goes away — NOT per task exit (CLONE_VM siblings share
            // one Arc) and not twice. do_exit's old pre-drop
            // `Arc::strong_count == 1` check was racy: a concurrently
            // cloned walker reference (ptrace/OOM/rmap) could make the
            // check read >1 at exit and 1 by drop time (nattch leak), or
            // two sibling exits could both observe 1 (double detach). The
            // Drop impl runs exactly once by construction. Runs before the
            // VMA tree is released with the struct.
            {
                let vma_mgr = self.vma_read();
                for vma in vma_mgr.iter() {
                    if vma.vma_type() == crate::mm::vma::VmaType::SharedMemory {
                        let shmid = vma.file_fd();
                        if shmid >= 0 {
                            crate::ipc::sysv_shm::shm_detach_vma(shmid);
                        }
                    }
                }
            }

            // ===== VMA tree release under vma_write (walker exclusion) =====
            // procfs generate_maps/smaps/status hold `vma_read()` across
            // their whole btree iteration on an UNPINNED &MmStruct borrow
            // of a foreign task. Freeing the btree nodes with the struct
            // while such a reader navigates them is the #GP-in-btree-
            // navigate family (reference OH log pid 554; exitwalk pid 314:
            // atomic_load inside the node comparison chasing a
            // non-canonical child pointer). Dropping the tree under its
            // OWN write lock mutually excludes every vma_read holder — a
            // reader that armed before us blocks the write acquisition
            // until it finishes; readers after see an empty (dying) tree.
            // Same treatment for the pinned-file table (get_vma_file
            // readers).
            //
            // (sysmm-2x lane) The VMA range list is snapshotted under the
            // SAME write guard, before the tree is released: the teardown
            // walk below uses it to bound its leaf-table scans (see
            // free_user_page_tables).
            let vma_ranges: alloc::vec::Vec<(u64, u64)> = {
                let mut mgr = self.vma_write();
                let ranges = mgr
                    .iter()
                    .map(|vma| (vma.start().0 as u64, vma.end().0 as u64))
                    .collect();
                // old tree's nodes are freed HERE, under the write lock
                *mgr = VmaManager::new();
                self.vma_files.write().clear();
                ranges
            };
            if fp {
                crate::debug::forkprof::add(crate::debug::forkprof::P_DROP_VMAFREE, fp_t_vma);
            }

            // ===== No grace-period wait =====
            // The reference frees an mm at its last reference (__mmdrop):
            // every reader that can outlive the task holds a reference of
            // its own — get_task_mm() there, address_space_arc() here (the
            // procfs generators, ptrace, coredump, rmap, the diagnostic
            // decoders). A grace-period wait used to stand here for raw
            // `task.address_space()` borrows of a foreign task; none is
            // left outside current-task use, and the wait cost every
            // process exit a full grace period inside exit_mm.

            // Teardown-context witness (FUT-STALE family): a teardown in a
            // context that is not the (still-live) owner names a
            // deferred/wrong-context drop — the shape the PTLEDGER
            // DOUBLE-FREE ring then attributes. The owner counts as
            // still-live ONLY when it can still reach THIS mm: not
            // PF_EXITING (do_exit's first store — exit_mm clears the
            // slot long before the ZOMBIE transition, and the exitwalk
            // churn showed every MM-DROP-CTX hit was an owner inside
            // exactly that window while a /proc maps walker's pinned Arc
            // dropped last in the walker's context — the designed
            // deferred drop, not a UAF) and its slot still names this
            // MmStruct (identity compare; a slot-held Arc keeps the
            // refcount above zero, so a live slot here would mean the
            // refcount itself is corrupt — the real UAF signal).
            {
                let owner = self.owner_pid();
                let cur = crate::sched::get_current_pid() as i32;
                let owner_live = crate::process::find_task_by_pid(owner as u32)
                    .map(|t| {
                        let st = t.state();
                        !st.is_dead()
                            && !st.contains(crate::process::task::TaskState::ZOMBIE)
                            && t.ti_flags()
                                & crate::process::task::task_flags::TaskFlags::PF_EXITING
                                    .bits()
                                == 0
                            && t.mm_ptr_peek()
                                == Some(self as *const MmStruct as *const AddressSpace)
                    })
                    .unwrap_or(false);
                if owner > 0 && owner != cur && owner_live {
                    static DEFER_REPORTS: AtomicUsize = AtomicUsize::new(0);
                    if DEFER_REPORTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
                        crate::pr_warn!(
                            "MM-DROP-CTX: mm root={:#x} owner pid={} still holds this mm, dropped in pid={} context",
                            self.pgd, owner, cur
                        );
                    }
                }
            }

            let fp_t_pt = if fp { crate::debug::forkprof::now() } else { 0 };
            // The dying mm's OWN PteLock (INV-LOCK-7): uncontended by
            // construction here (this is the last reference), so
            // the teardown chunks never queue behind a live mm's
            // sections (free_user_page_tables is a safe fn — the old
            // wrapper was vestigial).
            crate::arch::mm::free_user_page_tables(self.pte_lock(), self.pgd, &vma_ranges);
            if fp {
                crate::debug::forkprof::add(crate::debug::forkprof::P_DROP_PTFREE, fp_t_pt);
            }
        }
    }
}

// ============================================================================
// Helper type aliases (backward compatibility)
// ============================================================================

/// Address space type alias (backward compatibility)
///
/// Recommend using MmStruct directly
pub type AddressSpace = MmStruct;
