//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Reverse Mapping (rmap) Infrastructure
//!
//! This module implements reverse mapping, which allows finding all
//! virtual addresses that map a given physical page. This is essential
//! for page migration, memory compaction, and page reclamation.

// (INV-RMAP-1: the reverse-map family — the anon/file rmap walks
// hold the map's lock; the descriptor index words are read under the
// rmap lock's Release publication.)

#![forbid(unsafe_code)]

extern crate alloc;

use core::cell::Cell;
use core::sync::atomic::{AtomicUsize, AtomicPtr, Ordering};
use alloc::vec::Vec;
use alloc::sync::Arc;
use crate::sync::rwlock::RwSpinlock;

use super::page_desc::Page;
use super::vma::Vma;

// ==================== AnonVma ====================

/// Anonymous VMA
///
/// Represents a group of VMAs that share anonymous pages.
/// When a page is shared (e.g., after fork), all processes
/// mapping that page are linked through anon_vma.
pub struct AnonVma {
    /// Reference count
    refcount: AtomicUsize,

    /// Associated VMA
    vma: AtomicUsize,
}

impl AnonVma {
    /// Create a new anon_vma
    pub fn new() -> Self {
        Self {
            refcount: AtomicUsize::new(1),
            vma: AtomicUsize::new(0),
        }
    }

    /// Increment reference count
    pub fn get(&self) {
        self.refcount.fetch_add(1, Ordering::Relaxed);
    }

    /// Decrement reference count
    /// Returns true if this was the last reference
    pub fn put(&self) -> bool {
        self.refcount.fetch_sub(1, Ordering::AcqRel) == 1
    }

    /// Get reference count
    pub fn refcount(&self) -> usize {
        self.refcount.load(Ordering::Acquire)
    }

    /// Set associated VMA
    pub fn set_vma(&self, vma: *const Vma) {
        self.vma.store(vma as usize, Ordering::Release);
    }

    /// Get associated VMA
    pub fn get_vma(&self) -> Option<&Vma> {
        let ptr = self.vma.load(Ordering::Acquire) as *const Vma;
        if ptr.is_null() {
            None
        } else {
            // ptr was stored by set_vma() and the VMA outlives the page
            // (INV-MM-2 reachability arm).
            Some(crate::syscall::edges::boxed_ref(ptr))
        }
    }
}

/// Anonymous VMA chain entry
pub type AnonVmaChain = AnonVma;

// ==================== Page Rmap Operations ====================

/// Add reverse mapping for an anonymous page
///
/// # Arguments
/// - `page`: Page descriptor
/// - `vma`: VMA containing the mapping
/// - `address`: Virtual address of the mapping
/// - `exclusive`: Whether this is an exclusive mapping
pub fn page_add_anon_rmap(page: &Page, _vma: &Vma, address: usize, _exclusive: bool) {
    // page is exclusively owned (refcount == 1) when adding rmap
    // (Page's mutators are interior-mutable &self — the old wrappers
    // were vestigial).
    {
        // Set anonymous and swap-backed flags
        page.set_flag(super::page_desc::PageFlag::Anonymous);
        page.set_flag(super::page_desc::PageFlag::SwapBacked);

        // Set index (virtual page offset) for rmap
        let index = address / super::PAGE_SIZE;
        page.set_index(index);

        // Increment map count
        page.inc_mapcount();

        // Add to LRU_INACTIVE_ANON on first mapping
        // Safe now: LRU uses dedicated lru_next field, not mapping/index
        if page.mapcount() == 0 {
            super::lru::page_add_anon_lru(page);
        }
    }
}

/// Add reverse mapping for a file-backed page
///
/// # Arguments
/// - `page`: Page descriptor
/// - `mapping`: Address space (file mapping)
/// - `index`: Page offset in the file
pub fn page_add_file_rmap(page: &Page, mapping: usize, index: usize) {
    // page is exclusively owned when adding file rmap (interior-
    // mutable mutators; vestigial wrapper removed).
    {
        // Set mapping and index (rmap only; LRU uses dedicated field)
        page.set_mapping(mapping as *mut core::ffi::c_void);
        page.set_index(index);

        // Increment map count
        page.inc_mapcount();

        // Add to LRU_INACTIVE_FILE on first mapping
        // Safe now: LRU uses dedicated lru_next field, not mapping/index
        if page.mapcount() == 0 {
            super::lru::page_add_file_lru(page);
        }
    }
}

/// Remove reverse mapping for a page
///
/// # Arguments
/// - `page`: Page descriptor
pub fn page_remove_rmap(page: &Page) {
    // caller holds page lock (or page is unshared).
    {
        // R21-1: dec_mapcount returns the POST-decrement value; the
        // convention is -1 (PAGE_MAPCOUNT_BIAS) = unmapped, 0 = one
        // mapping. The old `== 0` check fired one mapping EARLY (a
        // fork-COW page lost Anonymous/LRU at 2->1) and never on the true
        // last unmap (page freed to buddy still LRU-linked).
        let new_count = page.dec_mapcount();

        // If last mapping, clear flags and remove from LRU.
        // Safe now: LRU uses dedicated lru_next field, not mapping/index
        //
        // PageCache frames (mm filemap_fault, x86_64): the file LRU
        // membership and the mapping/index fields belong to the PAGE
        // CACHE — the last PTE unmap must NOT unlink the frame from the
        // cache's LRU (eviction would lose sight of a still-cached page)
        // and must not clear bookkeeping the cache still needs. The
        // mapping's own release (descriptor put + cache pin put) happens
        // in the unmap/teardown callers keyed off the PTE's PCACHE bit.
        if new_count == -1 && page.page_type() != super::page_desc::PageType::PageCache {
            page.clear_flag(super::page_desc::PageFlag::Anonymous);
            page.clear_flag(super::page_desc::PageFlag::SwapBacked);
            super::lru::page_remove_lru(page);
        }
    }
}

/// Check if a page is mapped (has at least one PTE)
pub fn page_mapped(page: &Page) -> bool {
    page.mapcount() >= 0
}

/// Get all virtual addresses mapping a page
///
/// This is used for page migration and memory compaction.
///
/// # Returns
/// Vector of (mm_struct_ptr, virtual_address) pairs
pub fn page_get_mappings(_page: &Page) -> Vec<(usize, usize)> {
    // In a full implementation, this would:
    // 1. Check if page is anonymous or file-backed
    // 2. For anonymous pages: walk anon_vma chain
    // 3. For file pages: walk address_space i_mmap tree
    // 4. Return all (mm, address) pairs

    // Placeholder: return empty vector
    Vec::new()
}

/// Check if page was recently referenced
///
/// Used by page reclamation to determine if a page is still
/// being accessed.
pub fn page_referenced(page: &Page) -> bool {
    // Check referenced flag
    page.test_flag(super::page_desc::PageFlag::Referenced)
}

/// Clear referenced flag on a page
pub fn page_clear_referenced(page: &Page) {
    page.clear_flag(super::page_desc::PageFlag::Referenced);
}

/// Try to unmap a page from all processes.
///
/// Used during page reclamation (vmscan) to remove all PTEs mapping
/// a given physical page so it can be freed back to the zone allocator.
///
/// # Returns
/// Number of PTEs successfully unmapped.
pub fn try_to_unmap(page: &Page) -> i32 {
    try_to_unmap_inner(page, 0)
}

/// Try to unmap a page from all processes, replacing PTEs with a swap entry.
///
/// Like `try_to_unmap()` but writes `swap_entry` into each PTE instead of
/// zeroing it. Used by the swap-out path in vmscan.
///
/// # Returns
/// Number of PTEs successfully replaced with swap entries.
pub fn try_to_unmap_with_swap(page: &Page, swap_entry: u64) -> i32 {
    try_to_unmap_inner(page, swap_entry)
}

/// Record a (mm, virtual page number) mapping on the page (review 4.10).
///
/// Slot 0 (the `index` field) holds the FIRST mapping; up to three more
/// fit in `rmap_alt`. Beyond that the page keeps only slot 0 and the
/// `RmapOverflow` flag sends reverse-map lookups through the full task
/// scan (degraded single-value recording).
///
/// Called from the fault paths that install a PTE (page_fault.rs /
/// mm_ops.rs) — `page_add_anon_rmap` has no live callers.
pub fn page_record_mapping(page: &Page, mm_ptr: usize, vaddr: usize) {
    let vpn = vaddr / super::PAGE_SIZE;
    if page.index() == 0 {
        // First mapping — slot 0.
        page.set_index(vpn);
        return;
    }
    if page.index() == vpn {
        return; // re-recording the same mapping (index only) — no-op
    }

    // TRIPWIRE (heapstress/gnome-shell corruption hunt): a SECOND mapping
    // of the same frame into the SAME mm at a different va, on a PRIVATE
    // anonymous page. In the anonymous single-mm workloads that reproduce
    // the heap corruption this never happens legitimately — it means the
    // frame was handed to two faults (allocator double-handout, or freed
    // while still mapped and reused). Slot 0 carries no mm; only alt
    // slots are checkable.
    //
    // SwapBacked is the private-anonymous marker at this call site (the
    // anon fault arm sets it, the SharedMemory arm does not): the same mm
    // legitimately maps a SHARED page at two addresses — mmap the same
    // memfd twice (libffi's closure double-map does exactly that, and
    // checks the two views alias) — so an unfiltered tripwire fires ~20
    // times per OH boot on shmem pages with mapcount in the dozens. Only
    // a private page's same-mm double map is the corruption signature.
    {
        static DMAP_N: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        let mut same_mm = false;
        page.rmap_alt_for_each(|m, _v| {
            if m == mm_ptr {
                same_mm = true;
            }
        });
        if same_mm
            && page.test_flag(super::page_desc::PageFlag::SwapBacked)
            && DMAP_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 40
        {
            crate::pr_err!(
                "FRAME-DOUBLE-MM page={:#x} slot0_vpn={} new_vpn={} mm={:#x} pid={} mapcount={}",
                page as *const _ as usize,
                page.index(),
                vpn,
                mm_ptr,
                crate::process::current_pid(),
                page.mapcount()
            );
        }
    }

    if !page.rmap_alt_add(mm_ptr, vpn) {
        // All 3 alternate slots busy: degrade to single-value recording.
        page.set_flag(super::page_desc::PageFlag::RmapOverflow);
    }
}

/// Try to unmap a page from all processes, replacing PTEs with a
/// migration-entry marker (compaction, review 4.16).
///
/// Like `try_to_unmap()` but writes a migration marker into each PTE
/// instead of zeroing it: a fault on the marker WAITS for the migration to
/// complete instead of installing a zero page (which the subsequent remap
/// would overwrite — silent user-write loss).
///
/// # Returns
/// Number of PTEs successfully replaced with migration markers.
pub fn try_to_unmap_migration(page: &Page) -> i32 {
    try_to_unmap_inner(page, super::swap::make_migration_entry())
}

/// Shared implementation for try_to_unmap and try_to_unmap_with_swap.
///
/// When `swap_entry == 0`, PTEs are zeroed (unmap).
/// When `swap_entry != 0`, PTEs are replaced with the swap entry (swap-out).
fn try_to_unmap_inner(page: &Page, swap_entry: u64) -> i32 {
    if !page_mapped(page) {
        return 0;
    }

    if !page.is_anonymous() {
        // File-backed pages: not yet supported (needs address_space walk).
        return 0;
    }

    let target_pfn = super::page_desc::page_to_pfn(page as *const Page);
    let target_index = page.index();
    if target_index == 0 && !page.test_flag(super::page_desc::PageFlag::RmapOverflow) {
        return 0;
    }

    // Candidate virtual addresses: slot 0 (page.index) plus every alternate
    // rmap slot (multi-mapping pages — MAP_FIXED re-maps of the same frame).
    // Review 4.10: with only slot 0, unmapping a double-mapped page left the
    // second PTE in place while the page was freed/reused (stale-PTE UAF).
    let mut target_vaddrs: Vec<usize> = Vec::new();
    if target_index != 0 {
        target_vaddrs.push(target_index * (super::PAGE_SIZE as usize));
    }
    page.rmap_alt_for_each(|_mm, vpn| {
        let vaddr = vpn * (super::PAGE_SIZE as usize);
        if !target_vaddrs.contains(&vaddr) {
            target_vaddrs.push(vaddr);
        }
    });

    let unmapped_count = Cell::new(0i32);

    // mm-teardown vs spinlocks: for_each_task holds pid-hash bucket locks
    // across the callback; an mm Arc dropped there could be the LAST
    // reference, running the page-table teardown (which may schedule an
    // RCU grace-period wait) under the spinlock. Collect the pinned Arcs
    // under the locks (moved into the vector — never dropped there), then
    // walk them with no locks held. RefCell: the walker takes F: Fn.
    let mm_pins = Cell::new(Vec::<alloc::sync::Arc<crate::mm::mm_struct::MmStruct>>::new());
    crate::sched::for_each_task(|task| {
        // for_each_task hands out &Task references; the task struct is
        // protected by the task list lock inside for_each_task.
        {
            let task = task;

            // Skip tasks without an address space (kernel threads)
            // R25-2: PIN the address space — do_exit's set_address_space(None)
            // + Drop(MmStruct) free the page tables without the VMA lock;
            // a raw borrow raced that free (NEW2-shaped UAF-read). The
            // clone is mm-slot-lock serialized (cannot resurrect a freed
            // Arc).
            if let Some(mm_arc) = task.address_space_arc() {
                let mut pins = mm_pins.take();
                pins.push(mm_arc);
                mm_pins.set(pins);
            }
        }
    });

    for mm_arc in mm_pins.take() {
        // The Arc pins this mm (page tables and VMA tree stay
        // allocated); everything below is safe API except the single
        // leaf_pte_replace edge (audited at its call).
        {
        let mm = mm_arc.as_ref();

            for target_vaddr in target_vaddrs.iter() {
                let target_vaddr = *target_vaddr;

                // Hold VMA lock across both the check and page table walk
                // to prevent concurrent munmap from freeing page tables (fixes F03-07).
                //
                // SP-8 (stress-port r8): admit FileBacked VMAs too. A
                // PRIVATE file VMA hosts anonymous COW pages (the fault
                // paths' FileBacked write-fault arm flags the exclusive
                // copy Anonymous+SwapBacked and links it on the anon LRU
                // — do_cow_fault parity), and the reference kernel swaps
                // those pages: page_add_new_anon_rmap chains them into
                // the VMA's anon_vma and rmap_walk_anon never looks at
                // the VMA type. Our old Anonymous-only filter made every
                // private-COW page (an exec'd binary's .data/.bss under
                // fork churn) permanently unswappable: vmscan passed all
                // its filters, the walk found no Anonymous VMA at the
                // recorded address, unmap0 freed the slot, and the page
                // was re-skipped on every later scan (the r7 unmap0
                // residual bucket). The PTE ppn==target_pfn match below
                // stays the authority — widening the VMA gate can only
                // find MORE real mappings of the target frame; shared
                // file VMAs never host Anonymous-flagged frames, and
                // shmem pages (Anonymous but not SwapBacked) never reach
                // this walk from vmscan.
                let vma_mgr = mm.vma_read();
                let vma_matches = vma_mgr.iter().any(|vma| {
                    vma.contains(super::page::VirtAddr::new(target_vaddr))
                        && matches!(
                            vma.vma_type(),
                            super::vma::VmaType::Anonymous
                                | super::vma::VmaType::FileBacked
                        )
                });

                if !vma_matches {
                    continue;
                }
                // vma_mgr still held — protects page table walk below

                let root_ppn = mm.pgd();
                // SAFETY: root_ppn is the Arc-pinned mm's live root;
                // the walker only reads page-table pages.
                // INV-SY-1 walk edge (Arc-pinned mm's live root).
                let walk_result =
                    crate::sync::edges::pt_walk(root_ppn, target_vaddr as u64);

                if let Some((ppn, _pte_bits)) = walk_result {
                    if ppn as usize == target_pfn {
                        // FD-1: the leaf replace (lock, ppn re-validation,
                        // raw write, unlock) is the arch's leaf_pte_replace
                        // — the manual Sv39 descent that used to live here
                        // indexed the root with the wrong bits on the
                        // 4-level arches and silently no-oped, so swap-out
                        // unmap and migration never unmapped anything on
                        // x86_64/aarch64. TLB flush stays with the caller
                        // (R10-6: hart-local; the batch shootdown below).
                        // FD-1 — the arch's audited leaf replace: mm is
                        // Arc-pinned, root_ppn is this mm's live root,
                        // the ppn was just re-validated by the walk
                        // above (leaf_pte_replace is a safe fn — the
                        // old wrapper was vestigial).
                        if crate::arch::mm::mm_ops::leaf_pte_replace(
                            mm,
                            root_ppn,
                            target_vaddr as u64,
                            target_pfn as u64,
                            swap_entry,
                        ) {
                            crate::mm::flush_tlb_page_local(target_vaddr as u64);

                            // Decrement mapcount
                            page.dec_mapcount();
                            unmapped_count.set(unmapped_count.get() + 1);
                        }
                    }
                }
            }
        }
    }

    // R-SC-TLB (abi-review session 4, class-a): every PTE this pass
    // replaced (zero / swap entry / migration marker) may still sit in
    // ANOTHER CPU's TLB. The per-address flush inside the loop is
    // hart-local (R9-18: a "global" sfence buys nothing locally — but
    // it also reaches no other hart), and unlike the munmap/mprotect/
    // fork paths — where mm_ops issues arch::ipi::flush_tlb_others for
    // exactly this reason — the reclaim/migration callers never had a
    // shootdown. A remote CPU holding a stale entry keeps TRANSLATING
    // through it after this pass: for compaction that is a write into
    // the source frame AFTER migrate_page freed it back to the buddy
    // (cross-frame corruption; the stale entry survives until an
    // unrelated flush evicts it), and for swap-out a write into a frame
    // the swap layer already captured (silent lost write + stale-data
    // readback). One range-agnostic broadcast per pass (the same coarse
    // form mm_ops uses) closes the window: the fault path's
    // Migrating-marker wait covers fresh faults in the migration window,
    // and for swap there is no re-create race (the PTE now holds the
    // swap entry).
    if unmapped_count.get() > 0 {
        #[cfg(feature = "riscv64")]
        crate::arch::ipi::flush_tlb_others();
        #[cfg(feature = "x86_64")]
        crate::arch::ipi::flush_tlb_others(0, 0);
        #[cfg(feature = "aarch64")]
        crate::arch::ipi::flush_tlb_others();
    }

    // hp89 hunt: rmap-driven unmap (reclaim swap-out / migration) —
    // record for post-hoc #GP attribution (mm/unwatch).
    if unmapped_count.get() > 0 {
        super::unwatch::note(
            super::unwatch::KIND_TRY_TO_UNMAP,
            target_pfn as u64,
            swap_entry,
            unmapped_count.get() as u64,
        );
    }

    unmapped_count.get()
}

// ==================== Rmap Statistics ====================

/// Reverse mapping statistics
#[derive(Debug, Clone, Copy, Default)]
pub struct RmapStats {
    /// Number of anon_vmas allocated
    pub anon_vma_count: usize,
    /// Number of pages with reverse mappings
    pub mapped_pages: usize,
    /// Number of pages currently being migrated
    pub migrating_pages: usize,
}

/// Get rmap statistics
pub fn rmap_stats() -> RmapStats {
    // Placeholder: would need to track these globally
    RmapStats::default()
}
