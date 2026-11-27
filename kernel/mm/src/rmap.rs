//! reverse-mapping operations and statistics
//!
//! Shrink stage (p23-shrink-mm, whole-subsystem move 2026-11-27): moved
//! out of the core's mm/hotpath.rs per the blueprint allocation table —
//! no staying-core caller by name, zero samples in the campaign hotmap
//! union (docs/development/core-hotmap.md). Compiled under the mm
//! service crate's crate-level forbid(unsafe_code).

#![forbid(unsafe_code)]

#[allow(unused_imports)]
use rux::mm::hotpath::*;

#[allow(unused_imports)]
use rux::mm::types::*;

#[allow(unused_imports)]
use rux::mm::r#unsafe::*;
use core::cell::Cell;
use alloc::vec::Vec;
use crate::pagetable::flush_tlb_page_local;
use crate::unwatch::KIND_TRY_TO_UNMAP;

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
        page.set_flag(rux::mm::types::PageFlag::Anonymous);
        page.set_flag(rux::mm::types::PageFlag::SwapBacked);

        // Set index (virtual page offset) for rmap
        let index = address / rux::mm::types::PAGE_SIZE;
        page.set_index(index);

        // Increment map count
        page.inc_mapcount();

        // Add to LRU_INACTIVE_ANON on first mapping
        // Safe now: LRU uses dedicated lru_next field, not mapping/index
        if page.mapcount() == 0 {
            rux::api::mm::page_add_anon_lru(page);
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
            rux::api::mm::page_add_file_lru(page);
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
    page.test_flag(rux::mm::types::PageFlag::Referenced)
}

/// Clear referenced flag on a page
pub fn page_clear_referenced(page: &Page) {
    page.clear_flag(rux::mm::types::PageFlag::Referenced);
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
    try_to_unmap_inner(page, rux::api::mm::make_migration_entry())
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

    let target_pfn = rux::mm::hotpath::page_to_pfn(page as *const Page);
    let target_index = page.index();
    if target_index == 0 && !page.test_flag(rux::mm::types::PageFlag::RmapOverflow) {
        return 0;
    }

    // Candidate virtual addresses: slot 0 (page.index) plus every alternate
    // rmap slot (multi-mapping pages — MAP_FIXED re-maps of the same frame).
    // Review 4.10: with only slot 0, unmapping a double-mapped page left the
    // second PTE in place while the page was freed/reused (stale-PTE UAF).
    let mut target_vaddrs: Vec<usize> = Vec::new();
    if target_index != 0 {
        target_vaddrs.push(target_index * (rux::mm::types::PAGE_SIZE as usize));
    }
    page.rmap_alt_for_each(|_mm, vpn| {
        let vaddr = vpn * (rux::mm::types::PAGE_SIZE as usize);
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
    let mm_pins = Cell::new(Vec::<alloc::sync::Arc<rux::mm::types::MmStruct>>::new());
    rux::sched::hotpath::for_each_task(|task| {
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
                    vma.contains(rux::mm::types::VirtAddr::new(target_vaddr))
                        && matches!(
                            vma.vma_type(),
                            rux::mm::types::VmaType::Anonymous
                                | rux::mm::types::VmaType::FileBacked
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
                    rux::sync::r#unsafe::pt_walk(root_ppn, target_vaddr as u64);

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
                        if rux::arch::mm::mm_ops::leaf_pte_replace(
                            mm,
                            root_ppn,
                            target_vaddr as u64,
                            target_pfn as u64,
                            swap_entry,
                        ) {
                            crate::pagetable::flush_tlb_page_local(target_vaddr as u64);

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
        rux::arch::ipi::flush_tlb_others();
        #[cfg(feature = "x86_64")]
        rux::arch::ipi::flush_tlb_others(0, 0);
        #[cfg(feature = "aarch64")]
        rux::arch::ipi::flush_tlb_others();
    }

    // hp89 hunt: rmap-driven unmap (reclaim swap-out / migration) —
    // record for post-hoc #GP attribution (mm/unwatch).
    if unmapped_count.get() > 0 {
        rux::mm::hotpath::note(
            crate::unwatch::KIND_TRY_TO_UNMAP,
            target_pfn as u64,
            swap_entry,
            unmapped_count.get() as u64,
        );
    }

    unmapped_count.get()
}

/// Get rmap statistics
pub fn rmap_stats() -> RmapStats {
    // Placeholder: would need to track these globally
    RmapStats::default()
}
