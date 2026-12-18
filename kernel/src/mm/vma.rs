//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Virtual Memory Area Management - Platform-Independent Part
//!
//!
//! VMA represents a contiguous virtual memory region in a process address space,
//! with the same access permissions and mapping attributes.
//!
//! This module only contains platform-independent data structures:
//! - VmaFlags: VMA flags
//! - Vma: VMA struct
//! - VmaManager: VMA manager
//! - AddressSpace: Platform-independent address space abstraction
//!
//! Architecture-specific implementations (such as page table management,
//! mmap/munmap/brk system calls) should be in arch/*/mm.rs
//!
//! # Safety Invariants — VMA Layout
//!
//! - **INV-VMA-1**: No two VMAs in the same address space overlap
//!   (their `[start, end)` intervals are pairwise disjoint).
//!
//! - **INV-VMA-2**: VMAs are sorted by start address, enforced by the BTreeMap key.
//!
//! - **INV-VMA-3**: `max_end` (if maintained) equals `max(end)` across all VMAs
//!   in the address space.
//!
//! - **INV-VMA-4**: Every VMA's `start` and `end` are `PAGE_SIZE`-aligned.
//!
//! - **INV-VMA-5**: A VMA record that carries `vm_ops` holds one reference
//!   on the kernel object whose pages it maps. `open` runs exactly once for
//!   every record that comes to exist — a fresh insert, every copy fork
//!   adds into the child, every piece a split re-adds — and `close`
//!   exactly once for every record that stops existing — `remove`,
//!   `clear`, dropping the manager, and the neighbour records a merge
//!   absorbs. The owner releases the backing only after the last `close`
//!   (reference `vm_ops->open` / `->close`: `drm_gem_vm_open` /
//!   `drm_gem_vm_close`). Two obligations follow for every path that
//!   derives a record from an existing one: the derived record keeps
//!   `vm_ops` and its private word — [`Vma::slice`] is the only way to
//!   cut one (fork hands the whole record over) — and a record is never
//!   cut by remove-then-re-add, which lets the reference count dip to
//!   zero between the two steps: piece surgery goes through
//!   [`VmaManager::replace`], where the pieces open before the old
//!   record closes.

pub use crate::mm::page::{VirtAddr, PAGE_SIZE};
use alloc::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmaFlags(u32);

impl VmaFlags {
    /// Readable (VM_READ)
    pub const READ: u32 = 0x00000001;
    /// Writable (VM_WRITE)
    pub const WRITE: u32 = 0x00000002;
    /// Executable (VM_EXEC)
    pub const EXEC: u32 = 0x00000004;
    /// Shared mapping (VM_SHARED)
    pub const SHARED: u32 = 0x00000008;
    /// Private mapping (VM_PRIVATE)
    pub const PRIVATE: u32 = 0x00000010;
    /// May extend to heap (VM_GROWSDOWN)
    pub const GROWSDOWN: u32 = 0x00000100;
    /// May extend to stack (VM_GROWSUP)
    pub const GROWSUP: u32 = 0x00000200;
    /// Deny rmap (VM_DENYWRITE)
    pub const DENYWRITE: u32 = 0x00000800;
    /// Executable control/heap (VM_EXECUTABLE)
    pub const EXECUTABLE: u32 = 0x00001000;
    /// Locked memory (VM_LOCKED)
    pub const LOCKED: u32 = 0x00002000;
    /// I/O mapping (VM_IO)
    pub const IO: u32 = 0x00004000;
    /// Do not copy this VMA across fork (Linux VM_DONTCOPY,
    /// 0x04000000). The binder driver stamps this on its mmap so a
    /// forked child never inherits the parent's transaction buffers —
    /// the child must open /dev/binder itself (Linux binder_mmap sets
    /// VM_DONTCOPY unconditionally, which is what keeps forked OH
    /// appspawn children from sharing the daemon's binder_proc).
    pub const DONTFORK: u32 = 0x04000000;

    #[inline]
    pub const fn new() -> Self {
        Self(0)
    }

    #[inline]
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    #[inline]
    pub fn bits(&self) -> u32 {
        self.0
    }

    #[inline]
    pub fn contains(&self, flags: u32) -> bool {
        self.0 & flags == flags
    }

    #[inline]
    pub fn insert(&mut self, flags: u32) {
        self.0 |= flags;
    }

    #[inline]
    pub fn remove(&mut self, flags: u32) {
        self.0 &= !flags;
    }

    /// Check if readable
    #[inline]
    pub fn is_readable(&self) -> bool {
        self.0 & Self::READ != 0
    }

    /// Check if writable
    #[inline]
    pub fn is_writable(&self) -> bool {
        self.0 & Self::WRITE != 0
    }

    /// Check if executable
    #[inline]
    pub fn is_executable(&self) -> bool {
        self.0 & Self::EXEC != 0
    }

    /// Check if shared
    #[inline]
    pub fn is_shared(&self) -> bool {
        self.0 & Self::SHARED != 0
    }

    /// Check if private
    #[inline]
    pub fn is_private(&self) -> bool {
        self.0 & Self::PRIVATE != 0
    }

    /// Convert to page permissions (Perm)
    ///
    /// Infer page table permissions from VMA flags
    ///
    /// Mapping:
    /// - No READ/WRITE/EXEC -> Perm::None
    /// - READ only -> Perm::Read
    /// - READ + WRITE -> Perm::ReadWrite
    /// - READ + WRITE + EXEC -> Perm::ReadWriteExec
    /// - READ + EXEC -> Perm::Read (no ReadExec option, use Read)
    /// - WRITE + EXEC -> Perm::ReadWrite (no WriteExec option, use ReadWrite)
    ///
    pub fn to_page_perm(&self) -> crate::mm::pagemap::Perm {
        use crate::mm::pagemap::Perm;

        let readable = self.is_readable();
        let writable = self.is_writable();
        let executable = self.is_executable();

        match (readable, writable, executable) {
            (false, false, false) => Perm::None,
            (true, false, false) => Perm::Read,
            (true, true, false) => Perm::ReadWrite,
            (true, true, true) => Perm::ReadWriteExec,
            (true, false, true) => Perm::ReadExec,    // Read + Execute
            (false, true, false) => Perm::ReadWrite,   // Write-only (unusual)
            (false, true, true) => Perm::ReadWriteExec, // Write + Execute
            (false, false, true) => Perm::Exec,         // Execute-only (Sv39 supports X=1,R=0)
        }
    }
}

impl Default for VmaFlags {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-VMA callbacks — the reference kernel's `vm_operations_struct`
/// open/close pair. `open` runs for every VMA record that
/// comes to exist and `close` for every record that stops existing
/// (INV-VMA-5); a driver whose mapping shows a kernel-owned buffer uses
/// the pair to hold one reference per record, so the buffer cannot be
/// released while any mapping still shows it.
pub struct VmaOps {
    pub open: fn(&Vma),
    pub close: fn(&Vma),
}

/// Same callback table (by identity) — the merge condition's vm_ops arm.
fn same_vm_ops(a: Option<&'static VmaOps>, b: Option<&'static VmaOps>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => core::ptr::eq(x, y),
        _ => false,
    }
}

#[derive(Clone, Copy)]
pub struct Vma {
    /// Start virtual address (inclusive)
    start: VirtAddr,

    /// End virtual address (exclusive)
    end: VirtAddr,

    /// Access permissions and attributes
    flags: VmaFlags,

    /// VMA offset (for file mapping)
    offset: usize,

    /// VMA type
    vma_type: VmaType,

    /// File descriptor for file-backed mappings (-1 for anonymous)
    file_fd: i32,

    /// File size for file-backed mappings (0 for anonymous)
    file_size: u64,

    /// Identity of the open file the record maps: the address of the file
    /// the mapping keeps (`MmStruct::pin_vma_file`), 0 when the record
    /// keeps none. The reference's `vma_merge` compares two records'
    /// `vm_file`; a descriptor number is reused by a later open and says
    /// nothing about the file.
    file_id: usize,

    /// Origin stamp — which kernel path created this record (see
    /// [`VmaOrigin`). Forensic-only; fits existing struct padding.
    origin: VmaOrigin,

    /// Driver callbacks for this mapping (`vm_ops`), None for plain
    /// mappings.
    vm_ops: Option<&'static VmaOps>,

    /// Driver private word (`vm_private_data`): what `vm_ops` acts on.
    vm_private: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmaType {
    /// Anonymous mapping (heap, stack, private data)
    Anonymous,
    /// File mapping
    FileBacked,
    /// Device mapping (MMIO)
    Device,
    /// Shared memory
    SharedMemory,
}

/// Origin stamp: which kernel path CREATED this Vma record.
///
/// Forensic attribute for fault-path VMA dumps (leg-31B render_service
/// adjudication). A fault into an unexpected permission shape — e.g. a
/// PROT_NONE piece sitting on top of a thread's RW stack — has exactly two
/// possible owners: the image itself established the shape (its own
/// mprotect guard, its own PROT_NONE mmap reserve) or a kernel-side
/// split/copy produced it (fork snapshot, mprotect surgery bug). The
/// origin names the establishing path in one line at the dump site, with
/// no new print traffic — it rides the existing fault-only dump lines.
///
/// Semantics: the stamp records the path that created THIS Vma node —
/// after mprotect splits a mapping, the covered piece carries `Mprotect`
/// while head/tail pieces inherit the original stamp (splits never
/// change permissions of the pieces they preserve). On fork the child's
/// copies inherit the parent's stamp plus the `FORKED` modifier bit, so
/// "mprotect+FORK" reads as "an mprotect established the shape, fork
/// carried it into this process" — the stamp survives inheritance
/// without erasing its creator. VMA merges keep the left survivor's
/// stamp (a merge only extends `end`), so a stamp can under-report the
/// newest contributor of a merged range — acceptable for adjudication:
/// permission *changes* always split first, so the changed piece's stamp
/// is exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmaOrigin(u8);

impl VmaOrigin {
    /// Unstamped (default for paths not yet annotated).
    pub const UNKNOWN: u8 = 0;
    /// ELF loader: PT_LOAD / interpreter segments / fillers.
    pub const EXEC: u8 = 1;
    /// Main-thread stack created at exec.
    pub const EXEC_STACK: u8 = 2;
    /// mmap(2) install (fresh placement and MAP_FIXED replacement).
    pub const MMAP: u8 = 3;
    /// Covered piece of an mprotect(2) — the piece whose flags changed.
    pub const MPROTECT: u8 = 4;
    /// brk(2) heap growth.
    pub const BRK: u8 = 5;
    /// mremap(2) derived mapping.
    pub const MREMAP: u8 = 6;
    /// SysV shared-memory attach.
    pub const SHM: u8 = 7;
    /// binder(4) mmap (the transaction-buffer mapping).
    pub const BINDER: u8 = 8;
    /// Misc kernel-established mapping (io_uring, ...).
    pub const OTHER: u8 = 9;
    /// Modifier bit: this record was copied into a new mm by fork.
    pub const FORKED: u8 = 0x80;

    #[inline]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// Stamp a creator (clears any previous creator, keeps FORKED).
    #[inline]
    pub fn set_creator(&mut self, creator: u8) {
        self.0 = (self.0 & Self::FORKED) | (creator & !Self::FORKED);
    }

    /// Mark this record as fork-copied (adds the modifier bit).
    #[inline]
    pub fn mark_forked(&mut self) {
        self.0 |= Self::FORKED;
    }

    #[inline]
    pub fn bits(&self) -> u8 {
        self.0
    }

    /// Creator name (without the fork modifier).
    #[inline]
    pub fn creator_name(&self) -> &'static str {
        match self.0 & !Self::FORKED {
            Self::UNKNOWN => "unknown",
            Self::EXEC => "exec",
            Self::EXEC_STACK => "exec-stack",
            Self::MMAP => "mmap",
            Self::MPROTECT => "mprotect",
            Self::BRK => "brk",
            Self::MREMAP => "mremap",
            Self::SHM => "shm",
            Self::BINDER => "binder",
            Self::OTHER => "other",
            _ => "?",
        }
    }

    /// True when the record was copied into this mm by fork.
    #[inline]
    pub fn is_forked(&self) -> bool {
        self.0 & Self::FORKED != 0
    }
}

impl Default for VmaOrigin {
    fn default() -> Self {
        Self(Self::UNKNOWN)
    }
}

impl Vma {
    /// Create new VMA
    pub fn new(start: VirtAddr, end: VirtAddr, flags: VmaFlags) -> Self {
        assert!(start.as_usize() < end.as_usize(), "Invalid VMA range");
        assert!(start.as_usize() % PAGE_SIZE == 0, "VMA start not page aligned");
        assert!(end.as_usize() % PAGE_SIZE == 0, "VMA end not page aligned");

        Self {
            start,
            end,
            flags,
            offset: 0,
            vma_type: VmaType::Anonymous,
            file_fd: -1,
            file_size: 0,
            file_id: 0,
            origin: VmaOrigin::default(),
            vm_ops: None,
            vm_private: 0,
        }
    }

    /// Set the driver callbacks (`vm_ops`) and the private word they act
    /// on. Must precede the record's insertion: `VmaManager::add` runs
    /// `open` on exactly the records it creates from this one.
    pub fn set_vm_ops(&mut self, ops: &'static VmaOps, private: usize) {
        self.vm_ops = Some(ops);
        self.vm_private = private;
    }

    /// Driver callbacks of this mapping, if any.
    #[inline]
    pub fn vm_ops(&self) -> Option<&'static VmaOps> {
        self.vm_ops
    }

    /// Driver private word (`vm_private_data`).
    #[inline]
    pub fn vm_private(&self) -> usize {
        self.vm_private
    }

    /// Get start address
    #[inline]
    pub fn start(&self) -> VirtAddr {
        self.start
    }

    /// Get end address
    #[inline]
    pub fn end(&self) -> VirtAddr {
        self.end
    }

    /// Get VMA size (bytes)
    #[inline]
    pub fn size(&self) -> usize {
        self.end.as_usize() - self.start.as_usize()
    }

    /// Get VMA size (page count)
    #[inline]
    pub fn page_count(&self) -> usize {
        self.size() / PAGE_SIZE
    }

    /// Get flags
    #[inline]
    pub fn flags(&self) -> VmaFlags {
        self.flags
    }

    /// Set flags
    pub fn set_flags(&mut self, flags: VmaFlags) {
        self.flags = flags;
    }

    /// Get type
    #[inline]
    pub fn vma_type(&self) -> VmaType {
        self.vma_type
    }

    /// Set type
    pub fn set_type(&mut self, vma_type: VmaType) {
        self.vma_type = vma_type;
    }

    /// Check if address is within VMA range
    #[inline]
    pub fn contains(&self, addr: VirtAddr) -> bool {
        addr.as_usize() >= self.start.as_usize() && addr.as_usize() < self.end.as_usize()
    }

    /// Check if two VMAs overlap
    pub fn overlaps(&self, other: &Vma) -> bool {
        self.start.as_usize() < other.end.as_usize()
            && other.start.as_usize() < self.end.as_usize()
    }

    /// Set file offset (for file mapping)
    pub fn set_offset(&mut self, offset: usize) {
        self.offset = offset;
    }

    /// Get file offset
    #[inline]
    pub fn offset(&self) -> usize {
        self.offset
    }

    /// Set file descriptor (for file-backed mapping)
    pub fn set_file_fd(&mut self, fd: i32) {
        self.file_fd = fd;
    }

    /// Get file descriptor
    #[inline]
    pub fn file_fd(&self) -> i32 {
        self.file_fd
    }

    /// Set file size (for file-backed mapping)
    pub fn set_file_size(&mut self, size: u64) {
        self.file_size = size;
    }

    /// Get file size
    #[inline]
    pub fn file_size(&self) -> u64 {
        self.file_size
    }

    /// Set the identity of the open file the record maps (0: none).
    #[inline]
    pub fn set_file_id(&mut self, id: usize) {
        self.file_id = id;
    }

    /// Get the identity of the open file the record maps (0: none).
    #[inline]
    pub fn file_id(&self) -> usize {
        self.file_id
    }

    /// Get origin stamp (which path created this Vma record).
    #[inline]
    pub fn origin(&self) -> VmaOrigin {
        self.origin
    }

    /// Set origin stamp.
    #[inline]
    pub fn set_origin(&mut self, origin: VmaOrigin) {
        self.origin = origin;
    }

    /// Split VMA at specified address
    ///
    /// Returns (first half, second half) or None if address not in range
    pub fn split(&self, addr: VirtAddr) -> Option<(Vma, Vma)> {
        if !self.contains(addr) {
            return None;
        }

        // Ensure split address is page aligned
        let aligned_addr = VirtAddr::new(addr.as_usize() & !(PAGE_SIZE - 1));
        if aligned_addr.as_usize() <= self.start.as_usize()
            || aligned_addr.as_usize() >= self.end.as_usize()
        {
            return None;
        }

        let first = self.slice(self.start, aligned_addr);
        let second = self.slice(aligned_addr, self.end);

        Some((first, second))
    }

    /// The piece of this mapping covering `[s, e)` as its own record.
    ///
    /// EVERY attribute is kept — type, flags, origin, file, `vm_ops` and
    /// its private word — and the file offset advances by the piece's
    /// distance from `start`. This is the only way to derive a record
    /// from an existing one: a record rebuilt field by field
    /// (`Vma::new` plus setters) silently drops `vm_ops`, and with it
    /// the mapping's reference on the mapped object (INV-VMA-5). The
    /// reference kernel copies the whole `vm_area_struct` in
    /// `__split_vma` for the same reason.
    pub fn slice(&self, s: VirtAddr, e: VirtAddr) -> Vma {
        debug_assert!(s.as_usize() >= self.start.as_usize() && e.as_usize() <= self.end.as_usize());
        Vma {
            start: s,
            end: e,
            flags: self.flags,
            offset: self.offset + (s.as_usize() - self.start.as_usize()),
            vma_type: self.vma_type,
            file_fd: self.file_fd,
            file_size: self.file_size,
            file_id: self.file_id,
            origin: self.origin,
            vm_ops: self.vm_ops,
            vm_private: self.vm_private,
        }
    }

    /// The same record over another range of its size, starting at
    /// `start`: the placement of a record that was built without an
    /// address (start 0) by `MmStruct::add_vma_placed`.
    pub fn relocate(&mut self, start: VirtAddr) {
        let size = self.size();
        self.start = start;
        self.end = VirtAddr::new(start.as_usize() + size);
    }

    /// Can merge with another VMA?
    ///
    /// Adjacent with identical attributes.  For anonymous VMAs the file
    /// offset is irrelevant — Linux (can_vma_merge_before/after) merges on
    /// offset *continuity* (`self.offset + size == other.offset` style),
    /// which for anonymous mappings is always satisfiable; requiring exact
    /// offset equality fragmented anonymous heaps (mmap chains after brk).
    /// For file-backed VMAs the offset must be continuous with the
    /// preceding mapping's extent (merging two mappings of DIFFERENT
    // files/offsets corrupted reads through the first fd — review MM-H1).
    pub fn can_merge(&self, other: &Vma) -> bool {
        if self.end.as_usize() != other.start.as_usize() {
            return false;
        }
        if self.flags.bits() != other.flags.bits()
            || self.vma_type != other.vma_type
            || self.file_fd != other.file_fd
            || self.file_size != other.file_size
            || !same_vm_ops(self.vm_ops, other.vm_ops)
            || self.vm_private != other.vm_private
        {
            return false;
        }
        // A record that names a descriptor merges only with a record of
        // the same open file (the reference compares `vm_file`). The
        // number alone is reused by a later open, and the merged record
        // would serve both ranges through the first one's pinned file. A
        // record that keeps no file (a shared memory attachment names its
        // segment id here) has nothing to compare and does not merge.
        if self.file_fd >= 0 && (self.file_id == 0 || self.file_id != other.file_id) {
            return false;
        }
        // Backing continuity: a mapping with a backing object merges only
        // where its offset continues this one's extent (the reference's
        // can_vma_merge_after and _before test `vm_pgoff + pages == pgoff`
        // for every mapping that has a file); anonymous mappings have no
        // backing, so any (contiguous) offset is fine. A shared memory
        // attachment is a mapping of its segment at offset 0, every
        // attachment in its own right. Until 2026-12-13 the test was
        // skipped for the type: two adjacent attachments of one segment
        // became one record, and the first shmdt() of the pair removed
        // the whole record, the other thread's attachment included (LTP
        // shm_test, a thread dead one page before the end of its segment).
        match self.vma_type {
            VmaType::Anonymous => true,
            _ => {
                let self_pages = (self.end.as_usize() - self.start.as_usize()) / PAGE_SIZE;
                self.offset + self_pages * PAGE_SIZE == other.offset
            }
        }
    }

    /// Merge with another VMA
    pub fn merge(&mut self, other: Vma) -> bool {
        if self.can_merge(&other) {
            self.end = other.end;
            true
        } else {
            false
        }
    }

    /// Extend end to cover an adjacent VMA (for forward merge in VmaManager::add)
    pub fn merge_at_end(&mut self, new_end: VirtAddr) {
        self.end = new_end;
    }
}

impl core::fmt::Debug for Vma {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Vma")
            .field("range", &format_args!("0x{:x}-0x{:x}", self.start.as_usize(), self.end.as_usize()))
            .field("size", &self.size())
            .field("flags", &self.flags)
            .field("type", &self.vma_type)
            .field("origin", &self.origin.creator_name())
            .finish()
    }
}

/// VMA Manager
///
/// Uses BTreeMap to store VMAs, sorted by start address
/// - O(log n) lookup, insert, delete
/// - Dynamic expansion, no limit on count
pub struct VmaManager {
    /// VMA map (sorted by start address)
    vmas: BTreeMap<VirtAddr, Vma>,

    /// Cached maximum end address (for fast overlap detection)
    max_end: VirtAddr,
}

impl VmaManager {
    /// Create new VMA manager
    pub fn new() -> Self {
        Self {
            vmas: BTreeMap::new(),
            max_end: VirtAddr::new(0),
        }
    }

    /// Add VMA
    ///
    /// Follows Linux `vma_merge()`: the new VMA is merged with the
    /// PREDECESSOR and (chained) with any SUCCESSORS that are adjacent and
    /// compatible, so [A][new][B] collapses to a single VMA when all three
    /// are mergeable.  The old implementation merged at most one side.
    ///
    /// # Parameters
    /// - `vma`: VMA to add
    ///
    /// # Returns
    /// - `Ok(())`: Added successfully
    /// - `Err(VmaError::Overlap)`: Overlaps with existing VMA
    ///
    /// # Performance
    /// O(log n) overlap check + O(log n) insert + O(k log n) chain merge
    pub fn add(&mut self, vma: Vma) -> Result<(), VmaError> {
        // mmprof (cmdline mmprof=1): tree-add attempt counter (merges and
        // rejects visible from the delta against the other mmprof slots).
        if crate::debug::mmprof::on() {
            crate::debug::mmprof::bump(crate::debug::mmprof::S_VMAADD, 1);
        }
        let start = vma.start();
        let end = vma.end();

        // TRIPWIRE: inserting a VMA whose start key already exists used to
        // silently REPLACE the incumbent (BTreeMap insert) — two owners for
        // one range. Linux never adds an existing start; every caller
        // removes first. (heapstress/gnome-shell corruption hunt.) The add
        // is now REJECTED with Overlap by construction: the prev-merge
        // branch is skipped (has_vma_starting_within sees the incumbent's
        // key) and the overlap check below catches key == start — so this
        // line names the caller that tried, and its Err path is the
        // evidence to chase.
        if self.vmas.contains_key(&start) {
            static DUP_N: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
            if DUP_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 40 {
                crate::pr_err!(
                    "VMA-ADD-DUP start={:#x} end={:#x} pid={} — add will be REJECTED with Overlap (incumbent kept)",
                    start.as_usize(),
                    end.as_usize(),
                    crate::process::current_pid()
                );
            }
        }

        // Check if previous VMA overlaps
        if let Some((_, prev_vma)) = self.vmas.range(..start).next_back() {
            if prev_vma.end().as_usize() > start.as_usize() {
                return Err(VmaError::Overlap);
            }

            // Try to merge with previous VMA (same flags, adjacent).
            // R7-5: the merge must not swallow a VMA starting inside
            // [start, end) — can_merge only compares prev and the new vma,
            // so an enclosed successor (different flags/backing) would be
            // silently overlapped (verify proptest: 0xf000-0x13000 vs
            // 0x12000-0x13000).
            if prev_vma.can_merge(&vma) && !self.has_vma_starting_within(start, end) {
                let prev_start = prev_vma.start();
                // INV-VMA-5: the incoming VMA never becomes a record of
                // its own (the predecessor's record grows over it), so it
                // opens nothing; the successors absorbed below stop
                // existing.
                let hooked = vma.vm_ops().is_some();
                let mut absorbed: alloc::vec::Vec<Vma> = alloc::vec::Vec::new();

                // Chain-merge successors of the incoming VMA (Linux
                // vma_merge merges prev + new + next in one pass).
                let mut merged = vma;
                loop {
                    let cur_end = merged.end();
                    let next = self.vmas.range(cur_end..).next().map(|(_, nv)| *nv);
                    match next {
                        Some(nv) if nv.start() == cur_end && merged.can_merge(&nv) => {
                            merged.merge_at_end(nv.end());
                            self.vmas.remove(&nv.start());
                            if hooked {
                                absorbed.push(nv);
                            }
                        }
                        _ => break,
                    }
                }

                if let Some(prev) = self.vmas.get_mut(&prev_start) {
                    prev.merge_at_end(merged.end());
                    if prev.end().as_usize() > self.max_end.as_usize() {
                        self.max_end = prev.end();
                    }
                }
                for nv in &absorbed {
                    vma_close_record(nv);
                }
                return Ok(());
            }
        }

        // Reject overlaps: any VMA starting inside [start, end)
        if let Some((_, next_vma)) = self.vmas.range(start..=end).next() {
            if next_vma.start().as_usize() < end.as_usize() {
                return Err(VmaError::Overlap);
            }
        }

        // Fresh insert; chain-merge adjacent successors into it.
        let mut merged = vma;
        let hooked = merged.vm_ops().is_some();
        let mut absorbed: alloc::vec::Vec<Vma> = alloc::vec::Vec::new();
        loop {
            let cur_end = merged.end();
            let next = self.vmas.range(cur_end..).next().map(|(_, nv)| *nv);
            match next {
                Some(nv) if nv.start() == cur_end && merged.can_merge(&nv) => {
                    merged.merge_at_end(nv.end());
                    self.vmas.remove(&nv.start());
                    if hooked {
                        absorbed.push(nv);
                    }
                }
                _ => break,
            }
        }

        let final_end = merged.end();
        let vm_ops = merged.vm_ops();
        self.vmas.insert(start, merged);

        if final_end.as_usize() > self.max_end.as_usize() {
            self.max_end = final_end;
        }
        if hooked {
            // INV-VMA-5: the new record exists from the insert on. Open it
            // BEFORE closing the absorbed ones — they carry the same
            // vm_ops and private word (can_merge), so the reference count
            // never dips to zero across the merge.
            if let Some(v) = self.vmas.get(&start) {
                if let Some(ops) = vm_ops {
                    (ops.open)(v);
                }
            }
            for nv in &absorbed {
                vma_close_record(nv);
            }
        }
        Ok(())
    }

    /// Find VMA containing specified address
    ///
    /// # Performance
    /// O(log n) using BTreeMap range lookup
    pub fn find(&self, addr: VirtAddr) -> Option<&Vma> {
        // Fast path: if address >= maximum end address, cannot find
        if addr.as_usize() >= self.max_end.as_usize() {
            return None;
        }

        // Use BTreeMap range lookup
        // Find largest VMA with start address <= addr
        // range(..=addr) returns all elements with key <= addr
        if let Some((_, vma)) = self.vmas.range(..=addr).next_back() {
            // Check if address is within this VMA range
            if vma.contains(addr) {
                return Some(vma);
            }
        }

        None
    }

    /// Find VMA containing specified address (mutable reference)
    pub fn find_mut(&mut self, addr: VirtAddr) -> Option<&mut Vma> {
        // Fast path
        if addr.as_usize() >= self.max_end.as_usize() {
            return None;
        }

        // Find VMA that may contain this address
        let start_addr = if let Some((&key, _)) = self.vmas.range(..=addr).next_back() {
            key
        } else {
            return None;
        };

        // Get mutable reference and check
        let vma = self.vmas.get_mut(&start_addr)?;
        if vma.contains(addr) {
            Some(vma)
        } else {
            None
        }
    }

    /// Remove VMA
    ///
    /// # Parameters
    /// - `start`: VMA start address
    pub fn remove(&mut self, start: VirtAddr) -> Result<(), VmaError> {
        let removed = self.take(start)?;
        // INV-VMA-5: the record stops existing.
        vma_close_record(&removed);
        Ok(())
    }

    /// Replace the record starting at `old_start` by `pieces` as ONE step
    /// for the `vm_ops` hooks (INV-VMA-5): the pieces open first and the
    /// old record closes last, so the mapped object's reference count
    /// never dips to zero the way remove-then-re-add lets it — a close
    /// racing that dip releases the object under the pieces. `pieces` must
    /// tile a sub-range of the old record, derived from it (`Vma::slice`);
    /// an empty `pieces` is a `remove`.
    pub fn replace(&mut self, old_start: VirtAddr, pieces: &[Vma]) -> Result<(), VmaError> {
        let old = self.take(old_start)?;
        // Validated before the first insert, so no add below can fail:
        // the pieces lie inside the old range and do not overlap.
        let mut prev_end = old.start().as_usize();
        for p in pieces {
            if p.start().as_usize() < prev_end || p.end().as_usize() > old.end().as_usize() {
                self.put_back(old);
                return Err(VmaError::Overlap);
            }
            prev_end = p.end().as_usize();
        }
        for p in pieces {
            let _ = self.add(*p);
        }
        vma_close_record(&old);
        Ok(())
    }

    /// Take the record starting at `start` out of the tree WITHOUT its
    /// `close` hook — the caller closes it or puts it back.
    fn take(&mut self, start: VirtAddr) -> Result<Vma, VmaError> {
        let removed = self.vmas.remove(&start).ok_or(VmaError::NotFound)?;
        // If removed VMA had maximum end address, need to recalculate
        if removed.end() == self.max_end {
            self.max_end = self.vmas.values()
                .map(|v| v.end())
                .max()
                .unwrap_or(VirtAddr::new(0));
        }
        Ok(removed)
    }

    /// Put a taken record back unchanged (no hook).
    fn put_back(&mut self, vma: Vma) {
        if vma.end().as_usize() > self.max_end.as_usize() {
            self.max_end = vma.end();
        }
        self.vmas.insert(vma.start(), vma);
    }

    /// Get iterator over all VMAs
    pub fn iter(&self) -> impl Iterator<Item = &Vma> {
        self.vmas.values()
    }

    /// Iterate VMAs whose start is strictly greater than `after`
    /// (leg-26 maps chunking: resume a chunked walk after dropping and
    /// re-taking the reader lock between batches).
    pub fn iter_after(
        &self,
        after: VirtAddr,
    ) -> impl Iterator<Item = &Vma> {
        use core::ops::Bound::{Excluded, Unbounded};
        self.vmas.range((Excluded(after), Unbounded)).map(|(_, v)| v)
    }

    /// Last VMA whose start is at or before `addr` — the candidate for
    /// the VMA *containing* `addr`. iter_after only yields VMAs that
    /// start after a key, so a walk that must begin coverage at `addr`
    /// (mprotect's range check) has to fetch the containing VMA
    /// separately or a strict sub-range of a larger VMA looks like a
    /// gap (geekbench's 8MB RWX arena carve died exactly there).
    pub fn last_at_or_before(&self, addr: VirtAddr) -> Option<&Vma> {
        use core::ops::Bound::{Included, Unbounded};
        self.vmas
            .range((Unbounded, Included(addr)))
            .next_back()
            .map(|(_, v)| v)
    }

    /// True if any VMA starts within [start, end) — used by add() to
    /// reject forward merges that would swallow a successor VMA (R7-5).
    fn has_vma_starting_within(&self, start: VirtAddr, end: VirtAddr) -> bool {
        self.vmas.range(start..end).next().is_some()
    }

    /// Get VMA count
    #[inline]
    pub fn count(&self) -> usize {
        self.vmas.len()
    }

    /// Find VMA at specified start address
    pub fn get(&self, start: VirtAddr) -> Option<&Vma> {
        self.vmas.get(&start)
    }

    /// Find VMA at specified start address (mutable reference)
    pub fn get_mut(&mut self, start: VirtAddr) -> Option<&mut Vma> {
        self.vmas.get_mut(&start)
    }

    /// Find first VMA
    pub fn first(&self) -> Option<&Vma> {
        self.vmas.values().next()
    }

    /// Find last VMA
    pub fn last(&self) -> Option<&Vma> {
        self.vmas.values().next_back()
    }

    /// Find first VMA with start address >= addr
    pub fn find_vma_after(&self, addr: VirtAddr) -> Option<&Vma> {
        self.vmas.range(addr..).next().map(|(_, vma)| vma)
    }

    /// Clear all VMAs
    pub fn clear(&mut self) {
        // INV-VMA-5: every record stops existing.
        for v in self.vmas.values() {
            vma_close_record(v);
        }
        self.vmas.clear();
        self.max_end = VirtAddr::new(0);
    }

    /// Get maximum end address
    #[inline]
    pub fn max_end(&self) -> VirtAddr {
        self.max_end
    }

    /// Expand VMA downward (for stack expansion)
    ///
    /// This is used for stack growth when accessing an address below the current VMA start.
    /// Expand VMA downwards.
    ///
    /// # Arguments
    /// - `vma_start`: Start address of the VMA to expand
    /// - `new_start`: New start address (must be <= current start, page-aligned)
    ///
    /// # Returns
    /// - `Ok(())`: Expanded successfully
    /// - `Err(VmaError::NotFound)`: VMA not found at given start address
    /// - `Err(VmaError::Overlap)`: Would overlap with another VMA
    /// - `Err(VmaError::Invalid)`: Invalid new_start (not page aligned or above current start)
    pub fn expand_downwards(&mut self, vma_start: VirtAddr, new_start: VirtAddr) -> Result<(), VmaError> {
        // Validate new_start is page aligned
        if new_start.as_usize() % PAGE_SIZE != 0 {
            return Err(VmaError::Invalid);
        }

        // Get the VMA to expand
        let cur_start = {
            let vma = self.vmas.get(&vma_start).ok_or(VmaError::NotFound)?;
            // new_start must be below current start
            if new_start.as_usize() >= vma.start.as_usize() {
                return Err(VmaError::Invalid);
            }
            vma.start
        };

        // Full-interval overlap check (review 4.1): the extension covers
        // [new_start, cur_start) — the OLD code only looked at the VMA
        // preceding new_start, so a mapping living strictly INSIDE the
        // extension window was silently swallowed and the expanded stack
        // overlapped it.
        if self.has_vma_starting_within(new_start, cur_start) {
            return Err(VmaError::Overlap);
        }
        // The extension must also not be covered by a predecessor that
        // reaches into the window.
        if let Some((_, prev_vma)) = self.vmas.range(..new_start).next_back() {
            if prev_vma.end().as_usize() > new_start.as_usize() {
                // Would overlap with previous VMA
                return Err(VmaError::Overlap);
            }
        }

        // Remove old VMA from BTreeMap (keyed by old start)
        let mut vma = self.vmas.remove(&vma_start).ok_or(VmaError::NotFound)?;

        // Expand the VMA
        vma.start = new_start;

        // Re-insert with new key (new start address)
        self.vmas.insert(new_start, vma);

        Ok(())
    }

    /// Find stack VMA (VMA with GROWSDOWN flag) containing or below the address
    ///
    /// Lookup is O(log n) via the BTreeMap: the candidate is either the VMA
    /// containing `addr`, or — for a fault BELOW the stack bottom — the
    /// first VMA starting above `addr`.  The caller (page fault path)
    /// asks `stack_growth_refusal` whether the mapping may grow to `addr`
    /// (the lowest mappable address, RLIMIT_STACK and the guard gap); this
    /// allows growing to any depth below the current bottom until one of
    /// them or a collision — the rules of the reference's
    /// `expand_downwards()`.
    ///
    /// # Arguments
    /// - `addr`: Address to check
    ///
    /// # Returns
    /// - `Some((start_addr, vma))`: Stack VMA found, returns its start address for expansion
    /// - `None`: No stack VMA found
    pub fn find_stack_vma(&self, addr: VirtAddr) -> Option<(VirtAddr, &Vma)> {
        // Case 1: addr falls inside a VMA — return it if growable.
        if addr.as_usize() < self.max_end.as_usize() {
            if let Some((_, vma)) = self.vmas.range(..=addr).next_back() {
                if vma.contains(addr) && vma.flags().contains(VmaFlags::GROWSDOWN) {
                    return Some((vma.start(), vma));
                }
            }
        }

        // Case 2: addr is below the first VMA starting above it — that VMA
        // is the downward-growth candidate.
        if let Some((start, vma)) = self.vmas.range(addr..).next() {
            if vma.flags().contains(VmaFlags::GROWSDOWN) {
                return Some((*start, vma));
            }
        }

        None
    }

    /// Whether the mapping `vma` may grow down to `new_start`, by the
    /// rules the reference applies in `expand_downwards`: the new start
    /// is not below `min_addr` (the lowest address a mapping may have),
    /// the grown mapping is at most `max_size` long (RLIMIT_STACK;
    /// `acct_stack_growth`), and it leaves `STACK_GUARD_GAP` to the
    /// mapping below unless that one grows down too or cannot be
    /// accessed. The tree may change after this answer; `expand_downwards`
    /// repeats the overlap test under the write lock.
    pub fn stack_growth_refusal(
        &self,
        vma: &Vma,
        new_start: usize,
        min_addr: usize,
        max_size: u64,
    ) -> Option<StackGrowthRefusal> {
        if new_start < min_addr {
            return Some(StackGrowthRefusal::BelowMinAddr);
        }
        if (vma.end().as_usize() - new_start) as u64 > max_size {
            return Some(StackGrowthRefusal::TooLong);
        }
        if let Some((_, prev)) = self.vmas.range(..vma.start()).next_back() {
            let prev_flags = prev.flags();
            let accessible =
                prev_flags.is_readable() || prev_flags.is_writable() || prev_flags.is_executable();
            let prev_end = prev.end().as_usize();
            // A new start inside that mapping (the lookup hands the stack
            // out for a fault in its neighbor) is a gap of none.
            if !prev_flags.contains(VmaFlags::GROWSDOWN)
                && accessible
                && (new_start < prev_end || new_start - prev_end < STACK_GUARD_GAP)
            {
                return Some(StackGrowthRefusal::GuardGap);
            }
        }
        None
    }
}

/// The room a mapping that grows down keeps to the mapping below it
/// (`stack_guard_gap` of the reference: 256 pages).
pub const STACK_GUARD_GAP: usize = 256 * PAGE_SIZE;

/// The address a new mapping has to stay below `vma` for: the start of
/// `vma`, less the guard gap when `vma` grows down (`vm_start_gap` of the
/// reference). A placement inside the gap would be grown into.
pub fn vma_start_gap(vma: &Vma) -> usize {
    if vma.flags().contains(VmaFlags::GROWSDOWN) {
        vma.start().as_usize().saturating_sub(STACK_GUARD_GAP)
    } else {
        vma.start().as_usize()
    }
}

/// Why a mapping may not grow down (`VmaManager::stack_growth_refusal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackGrowthRefusal {
    /// The new start is below the lowest address a mapping may have.
    BelowMinAddr,
    /// The grown mapping would be longer than RLIMIT_STACK.
    TooLong,
    /// The grown mapping would come closer than the guard gap to the
    /// mapping below.
    GuardGap,
}

/// INV-VMA-5 bookkeeping: `v` stops existing — run its record's `close`.
fn vma_close_record(v: &Vma) {
    if let Some(ops) = v.vm_ops() {
        (ops.close)(v);
    }
}

impl Drop for VmaManager {
    fn drop(&mut self) {
        // INV-VMA-5: a manager released without clear() (exit_mmap swaps
        // in an empty tree under the write lock) still closes every
        // record it held.
        for v in self.vmas.values() {
            vma_close_record(v);
        }
    }
}

impl Default for VmaManager {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmaError {
    /// VMA overlap
    Overlap,
    /// No space (reserved for compatibility)
    NoSpace,
    /// Not found
    NotFound,
    /// Invalid parameter
    Invalid,
}

// Send/Sync proofs live in mm::edges (same contracts the inline impls
// documented).


// ============================================================================
// Address Space Platform-Specific Parameter Interface
// ============================================================================

/// Address Space Platform-Specific Parameters
///
/// Different architectures need to provide their specific address space layout parameters
///
pub trait AddressSpaceLayout {
    /// User address space start address
    fn user_start() -> usize;

    /// User address space end address
    fn user_end() -> usize;

    /// Default stack size
    fn default_stack_size() -> usize;

    /// Default stack top (from user space top, going down)
    fn default_stack_top() -> usize;

    /// Heap start address
    fn heap_start() -> usize;

    /// Heap end address (maximum heap value)
    fn heap_end() -> usize;
}

// ============================================================================
// Address Space Layout Implementation
// ============================================================================

/// Address space layout driven by the arch interface's `user_addr`
/// constants (riscv64: Sv39 256GB user space; x86_64: 128TB 4-level user
/// space — each backend publishes the same constant set).
///
/// User space layout:
/// - 0x0 ~ 0x1000: Null page (unmapped, null pointer guard)
/// - 0x1000+: ELF code/data segments
/// - brk area: follows ELF segments, grows up to TASK_SIZE/3
/// - mmap area: TASK_SIZE/3 ~ TASK_SIZE (top-down allocation)
/// - Stack: TASK_SIZE - stack_size, grows down
pub struct KernelAddressSpaceLayout;

/// Historical name (Sv39 era) — same layout source.
pub type RiscVAddressSpaceLayout = KernelAddressSpaceLayout;

impl AddressSpaceLayout for KernelAddressSpaceLayout {
    /// User space start address (0, but null page protected)
    #[inline]
    fn user_start() -> usize {
        crate::arch::mm::user_addr::USER_START
    }

    /// User space end address = TASK_SIZE = 256GB for Sv39
    #[inline]
    fn user_end() -> usize {
        crate::arch::mm::user_addr::TASK_SIZE
    }

    /// Default stack size (8MB)
    #[inline]
    fn default_stack_size() -> usize {
        crate::arch::mm::user_addr::STACK_MAX_SIZE
    }

    /// Default stack top (TASK_SIZE, stack grows down)
    #[inline]
    fn default_stack_top() -> usize {
        crate::arch::mm::user_addr::STACK_TOP
    }

    /// Heap start address (brk default)
    #[inline]
    fn heap_start() -> usize {
        crate::arch::mm::user_addr::BRK_DEFAULT
    }

    /// Heap end address (maximum brk can grow to)
    #[inline]
    fn heap_end() -> usize {
        crate::arch::mm::user_addr::BRK_MAX
    }
}
