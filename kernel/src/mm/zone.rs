//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Zone Allocator Infrastructure
//!
//! This module implements memory zones for physical page management.
//! Zones are used to group pages with similar characteristics or constraints.
//!
//! # Safety Invariants — Buddy Free List Integrity
//!
//! The zone buddy allocator (FreeArea free lists) must maintain these invariants:
//!
//! - **INV-BUDDY-1**: Every page on a free list has `_refcount == 0`.
//!
//! - **INV-BUDDY-2**: A page's `private` order field matches the order of the
//!   free list it resides on.
//!
//! - **INV-BUDDY-3**: Each order's free list forms a valid singly-linked list
//!   (no cycles, no nodes outside the zone's PFN range).
//!
//! - **INV-BUDDY-4**: `free_count[order]` matches the actual list length for
//!   every order.
//!
//! - **INV-BUDDY-5**: The buddy of a free page is either free (same order),
//!   allocated, or outside the zone boundaries — never free at a different order.

#![forbid(unsafe_code)]

extern crate alloc;

use core::sync::atomic::{AtomicUsize, AtomicBool, Ordering};
use alloc::string::ToString;
use crate::sync::spinlock::Spinlock;

use super::PAGE_SIZE;
use super::page_desc::{pfn_to_page, pfn_to_page_mut, PageFlag, page_desc};

// ==================== Zone Type Definitions ====================

/// Zone types
///
/// On RISC-V, we typically only need ZONE_NORMAL since there are no
/// DMA constraints like on x86. However, we define all zones for
/// completeness and future compatibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(usize)]
pub enum ZoneType {
    /// Zone for DMA-constrained devices (0-16MB on x86)
    /// Not typically needed on RISC-V, but included for compatibility
    ZoneDma = 0,

    /// Zone for 32-bit DMA devices (0-4GB on 64-bit systems)
    /// May be needed for some RISC-V SoCs with 32-bit DMA limitations
    ZoneDma32 = 1,

    /// Normal zone for all general-purpose memory
    /// This is the primary zone used for most allocations on RISC-V
    ZoneNormal = 2,

    /// Zone for movable pages (can be migrated/compacted)
    /// Used for memory hotplug and compaction
    ZoneMovable = 3,

    /// Number of zone types
    ZoneCount = 4,
}

impl ZoneType {
    /// Get zone name as string
    pub fn name(&self) -> &'static str {
        match self {
            ZoneType::ZoneDma => "DMA",
            ZoneType::ZoneDma32 => "DMA32",
            ZoneType::ZoneNormal => "Normal",
            ZoneType::ZoneMovable => "Movable",
            ZoneType::ZoneCount => "Invalid",
        }
    }

    /// Get zone index
    pub fn index(&self) -> usize {
        *self as usize
    }
}

// ==================== Free Area (Buddy System) ====================

/// Maximum order for buddy allocator (2^MAX_ORDER pages = 4MB with 4KB pages)
pub const MAX_ORDER: usize = 10;

/// Null pointer for free list
pub const FREE_LIST_NULL: usize = usize::MAX;

/// Free area for one order level
pub struct FreeArea {
    /// Head of free list (stores PFN of first free block)
    free_list: AtomicUsize,
    /// Number of free blocks at this order
    nr_free: AtomicUsize,
}

impl FreeArea {
    pub const fn new() -> Self {
        Self {
            free_list: AtomicUsize::new(FREE_LIST_NULL),
            nr_free: AtomicUsize::new(0),
        }
    }

    /// Check if free list is empty
    pub fn is_empty(&self) -> bool {
        self.free_list.load(Ordering::Acquire) == FREE_LIST_NULL
    }

    /// Get number of free blocks
    pub fn nr_free(&self) -> usize {
        self.nr_free.load(Ordering::Acquire)
    }

    /// Increment free count
    pub fn inc_free(&self) {
        self.nr_free.fetch_add(1, Ordering::Relaxed);
    }

    /// Decrement free count
    pub fn dec_free(&self) {
        self.nr_free.fetch_sub(1, Ordering::Relaxed);
    }
}

// ==================== Watermark Constants ====================

/// Watermark indices
pub const WMARK_MIN: usize = 0;
pub const WMARK_LOW: usize = 1;
pub const WMARK_HIGH: usize = 2;
pub const NR_WMARK: usize = 3;

// ==================== Zone Structure ====================

/// Memory zone
///
/// Represents a contiguous range of physical memory pages with
/// similar characteristics. Each zone has its own buddy allocator.
pub struct Zone {
    /// Zone type
    zone_type: ZoneType,

    /// Zone ID (index in node's zone array)
    zone_id: usize,

    /// Node ID (NUMA node this zone belongs to)
    node_id: usize,

    /// Start page frame number (PFN)
    zone_start_pfn: AtomicUsize,

    /// End page frame number (exclusive)
    zone_end_pfn: AtomicUsize,

    /// Total number of pages in the zone
    spanned_pages: AtomicUsize,

    /// Number of present pages (excluding holes)
    present_pages: AtomicUsize,

    /// Number of managed pages (available for allocation)
    managed_pages: AtomicUsize,

    /// Number of currently free pages
    free_pages: AtomicUsize,

    /// Free areas for each order (buddy allocator)
    free_area: [FreeArea; MAX_ORDER + 1],

    /// Zone lock for buddy operations. Taken with the interrupts of the
    /// CPU saved, as the reference takes `zone->lock`: the page allocator
    /// is called from a softirq too (the socket buffers of the receive
    /// path, once the kernel heap has no block for them), and a softirq
    /// that ran on a CPU holding this lock would wait for it forever
    /// (the soak of 2026-12-27: `spinlock stuck` on this lock, the word
    /// naming the waiting CPU itself, three boots in a row).
    lock: Spinlock<()>,

    /// Zone initialized flag
    initialized: AtomicBool,

    /// Watermark levels: [WMARK_MIN, WMARK_LOW, WMARK_HIGH]
    /// Set once during init by setup_per_zone_wmarks().
    _watermark: [AtomicUsize; NR_WMARK],
}

// Static array of free areas
const fn new_free_areas() -> [FreeArea; MAX_ORDER + 1] {
    let mut arr: [FreeArea; MAX_ORDER + 1] = [
        FreeArea::new(), FreeArea::new(), FreeArea::new(), FreeArea::new(),
        FreeArea::new(), FreeArea::new(), FreeArea::new(), FreeArea::new(),
        FreeArea::new(), FreeArea::new(), FreeArea::new(),
    ];
    arr
}

impl Zone {
    /// Create a new uninitialized zone
    pub const fn new(zone_type: ZoneType, zone_id: usize, node_id: usize) -> Self {
        Self {
            zone_type,
            zone_id,
            node_id,
            zone_start_pfn: AtomicUsize::new(0),
            zone_end_pfn: AtomicUsize::new(0),
            spanned_pages: AtomicUsize::new(0),
            present_pages: AtomicUsize::new(0),
            managed_pages: AtomicUsize::new(0),
            free_pages: AtomicUsize::new(0),
            free_area: new_free_areas(),
            lock: Spinlock::new(()),
            initialized: AtomicBool::new(false),
            _watermark: {
                const INIT: AtomicUsize = AtomicUsize::new(0);
                [INIT; NR_WMARK]
            },
        }
    }

    /// Initialize the zone
    ///
    /// # Arguments
    /// - `start_pfn`: Start page frame number
    /// - `end_pfn`: End page frame number (exclusive)
    pub fn init(&self, start_pfn: usize, end_pfn: usize) {
        if self.initialized.load(Ordering::Acquire) {
            return;
        }

        let _guard = self.lock.lock_irqsave();

        if self.initialized.load(Ordering::Acquire) {
            return;
        }

        let spanned = end_pfn.saturating_sub(start_pfn);

        self.zone_start_pfn.store(start_pfn, Ordering::Release);
        self.zone_end_pfn.store(end_pfn, Ordering::Release);
        self.spanned_pages.store(spanned, Ordering::Release);
        self.present_pages.store(spanned, Ordering::Release);
        self.managed_pages.store(spanned, Ordering::Release);
        // Don't set free_pages here - it will be updated as pages are added

        self.initialized.store(true, Ordering::Release);
    }

    /// Check if zone is initialized
    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    /// Get zone type
    pub fn zone_type(&self) -> ZoneType {
        self.zone_type
    }

    /// Get zone ID
    pub fn zone_id(&self) -> usize {
        self.zone_id
    }

    /// Get node ID
    pub fn node_id(&self) -> usize {
        self.node_id
    }

    /// Get start PFN
    pub fn start_pfn(&self) -> usize {
        self.zone_start_pfn.load(Ordering::Acquire)
    }

    /// Get end PFN (exclusive)
    pub fn end_pfn(&self) -> usize {
        self.zone_end_pfn.load(Ordering::Acquire)
    }

    /// Get spanned pages
    pub fn spanned_pages(&self) -> usize {
        self.spanned_pages.load(Ordering::Acquire)
    }

    /// Get present pages
    pub fn present_pages(&self) -> usize {
        self.present_pages.load(Ordering::Acquire)
    }

    /// Get managed pages
    pub fn managed_pages(&self) -> usize {
        self.managed_pages.load(Ordering::Acquire)
    }

    /// Get free pages count
    pub fn nr_free(&self) -> usize {
        self.free_pages.load(Ordering::Acquire)
    }

    /// Add n to the free-page counter (pcp cache bookkeeping, INV-PCP-2:
    /// free_pages counts buddy-list frames AND pcp-cached frames).
    pub fn free_pages_add(&self, n: usize) {
        self.free_pages.fetch_add(n, Ordering::Release);
    }

    /// Subtract n from the free-page counter (pcp cache bookkeeping).
    pub fn free_pages_sub(&self, n: usize) {
        self.free_pages.fetch_sub(n, Ordering::Release);
    }

    /// Set managed pages (boot-time only): the count of pages actually
    /// handed to the buddy (span minus reserved/hole pages), mirroring
    /// Linux zone->managed_pages vs spanned_pages.
    pub fn set_managed_pages(&self, n: usize) {
        self.managed_pages.store(n, Ordering::Release);
    }

    /// Get watermark value for the given level (WMARK_MIN/LOW/HIGH).
    pub fn watermark(&self, wmark: usize) -> usize {
        self._watermark[wmark].load(Ordering::Relaxed)
    }

    /// Set watermark value.
    pub fn set_watermark(&self, wmark: usize, val: usize) {
        self._watermark[wmark].store(val, Ordering::Relaxed);
    }

    /// Check whether this zone has enough free pages to satisfy an
    /// allocation of the given order above the specified watermark level.
    ///
    /// Following `__zone_watermark_ok()` in mm/page_alloc.c:
    ///   min = watermark[level] + (1 << order) - 1
    ///   return free_pages >= min
    pub fn watermark_ok(&self, order: usize, level: usize) -> bool {
        let min = self._watermark[level].load(Ordering::Relaxed)
            .saturating_add((1usize << order).saturating_sub(1));
        self.free_pages.load(Ordering::Acquire) >= min
    }

    /// Get free pages at a specific order
    pub fn free_pages_order(&self, order: usize) -> usize {
        if order > MAX_ORDER {
            return 0;
        }
        self.free_area[order].nr_free()
    }

    /// Allocate pages from this zone
    ///
    /// # Arguments
    /// - `order`: Order of allocation (2^order pages)
    ///
    /// # Returns
    /// - PFN of allocated block, or None if allocation fails
    pub fn alloc_pages(&self, order: usize) -> Option<usize> {
        if order > MAX_ORDER {
            return None;
        }

        let _guard = self.lock.lock_irqsave();
        self.alloc_pages_locked(order)
    }

    /// Pop up to `n` ORDER-0 pages under ONE lock acquisition.
    ///
    /// Page-cache batch inserts used to pay one zone lock round trip (plus
    /// descriptor init) per 4 KiB page — the dominant cold-read cost once
    /// the block layer was batched. Order-0 only: eviction frees these
    /// pages individually, so no compound/allocation-group semantics are
    /// involved. Returns the number of pages popped; their PFNs are
    /// written to `out`.
    ///
    /// BUFW-PARITY (2026-11-18): the per-page body inside the lock also
    /// paid one locked RMW on EACH shared line per page — free_pages,
    /// free_area[0].nr_free and the vmstat pgalloc counter — plus the full order-scan and a double descriptor
    /// init (alloc_from_order stamps refcount/order/next_free, then
    /// alloc_pages_locked's loop re-stamps flags/mapcount/refcount). The
    /// TSC phase probe measured ~188 c/page here (~48k cycles per 1 MiB
    /// buffered write, the row's largest non-copy term after the
    /// mandatory cold-frame fill). This bulk form pops the order-0 free
    /// list directly and claims every shared counter ONCE PER BATCH:
    /// per page only the forensic seed-check loads, the head-pointer
    /// store and ONE descriptor init remain (MM-H2 holds — descriptor
    /// init stays inside the zone lock). When the order-0 list empties
    /// mid-batch the existing single-page path (alloc_pages_locked(0),
    /// which splits a higher-order block and re-seeds the order-0 list)
    /// serves the remainder with its original exact accounting.
    pub fn alloc_pages_order0_batch(&self, n: usize, out: &mut [usize]) -> usize {
        let _guard = self.lock.lock_irqsave();
        let want = n.min(out.len());
        let mut got = 0usize;
        let mut bulk = 0usize; // pages served off the zone fast path:
        // list-drain pops + full-shatter hand-outs (free_pages/vmstat/
        // are claimed once for all of them below).
        let mut drained = 0usize; // subset popped off the order-0 free
        // list (free_area[0].nr_free covers exactly these; shatter
        // hand-outs were counted at nr_free[shard_order], not here).
        let mut leaked = 0usize; // P0-U6: refused two-owner heads — off
        // the list but never handed out; self.free_pages drops by this
        // too (they are not free anymore); vmstat does not.

        while got < want {
            // Bulk segment: drain the order-0 free list directly.
            let mut head = self.free_area[0].free_list.load(Ordering::Acquire);
            while head != FREE_LIST_NULL && got < want {
                let page = pfn_to_page(head);
                if page.is_null() {
                    // Defensive: descriptor missing — treat as list end
                    // (same stance as remove_from_free_list).
                    self.free_area[0].free_list.store(FREE_LIST_NULL, Ordering::Release);
                    head = FREE_LIST_NULL;
                    break;
                }
                // head came from the order-0 free list under the zone
                // lock; descriptor access is exclusive here
                // (INV-MM-2 locked-chain arm).
                let p = super::edges::page_ref_of(head).unwrap();
                let (rc, linked, next) = (
                    p.refcount(),
                    p.test_flag(PageFlag::OnFreelist),
                    p.next_free(),
                );
                // P0-U6 bad_page backstop (same contract as
                // alloc_from_order): a popped head with a live refcount is
                // a two-owner frame — REFUSE the handout, leak the frame.
                // The unlink below still advances the list (it stays
                // consistent) and the batched accounting counts the frame
                // in both free_pages and nr_free as gone (leaked, not
                // handed out).
                if rc != 0 {
                    crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
                    if SEED_ALARMS.fetch_add(1, Ordering::Relaxed) < 8 {
                        crate::pr_err!(
                            "SEED-ALLOC-BAD-POP pfn={} bulk order=0: refcount={} on_freelist={} zone_free_cnt={} — REFUSED, two-owner frame leaked (P0-U6)",
                            head, rc, linked,
                            self.free_pages.load(Ordering::Relaxed)
                        );
                    }
                        self.free_area[0].free_list.store(next, Ordering::Release);
                        // The next block is first now.
                        if next != FREE_LIST_NULL {
                            if let Some(p) = super::edges::page_of(next) {
                                p.set_prev_free(FREE_LIST_NULL);
                            }
                        }
                        drained += 1;
                        leaked += 1;
                        head = next;
                        continue;
                }
                // A clear OnFreelist here (rc==0) is counter/list desync —
                // the pop itself relinks the frame consistently; report the
                // first few and proceed.
                if !linked {
                    if SEED_ALARMS.fetch_add(1, Ordering::Relaxed) < 8 {
                        crate::pr_err!(
                            "SEED-ALLOC-BAD-POP pfn={} bulk order=0: UNLINKED head (desync) — relinked by pop, refcount={} zone_free_cnt={}",
                            head, rc,
                            self.free_pages.load(Ordering::Relaxed)
                        );
                    }
                }
                // Pop: head := next (Release pairs with the free-side push).
                self.free_area[0].free_list.store(next, Ordering::Release);
                // The next block is first now.
                if next != FREE_LIST_NULL {
                    if let Some(p) = super::edges::page_of(next) {
                        p.set_prev_free(FREE_LIST_NULL);
                    }
                }
                // Descriptor init INSIDE the zone lock (review MM-H2):
                // leaving refcount=0 (free-looking) outside the lock let a
                // concurrent free path treat these pages as buddies and
                // corrupt the free lists. One pass — flags, mapcount,
                // refcount, order, and the stale next_free severed.
                {
                    let p = super::edges::page_of(head).unwrap();
                    p.clear_all_flags();
                    p.reset_mapcount();
                    p.set_refcount(1);
                    p.set_order(0);
                    p.set_next_free(FREE_LIST_NULL);
                }
                out[got] = head;
                got += 1;
                bulk += 1;
                drained += 1;
                head = next;
            }
            if got >= want {
                break;
            }
            // Order-0 exhausted. Full-shatter arm (BUFW-PARITY): when the
            // remainder still wants a run of pages, pop the SMALLEST
            // available higher-order block ONCE and hand its members out
            // directly — one list unlink, one batched set of shared-line
            // claims, per page only the in-use descriptor init. The old
            // per-page split path (alloc_pages_locked(0)) remains for
            // small remainders: it leaves buddies at every intermediate
            // order, which keeps fragmentation coarser when only a page
            // or two are needed. Frees re-merge shattered order-0 runs,
            // so the choice is a policy, not an invariant.
            let remaining = want - got;
            if remaining >= 8 {
                let mut shard_order = 0usize;
                for m in 1..=MAX_ORDER {
                    if self.free_area[m].free_list.load(Ordering::Acquire) != FREE_LIST_NULL {
                        shard_order = m;
                        break;
                    }
                }
                if shard_order > 0 {
                    let block = self.free_area[shard_order].free_list.load(Ordering::Acquire);
                    let page = pfn_to_page(block);
                    if !page.is_null() {
                        // block came from the shard_order free list
                        // under the zone lock (INV-MM-2).
                        let p = super::edges::page_ref_of(block).unwrap();
                        let (rc, linked) = (
                            p.refcount(),
                            p.test_flag(PageFlag::OnFreelist),
                        );
                        if rc != 0 {
                            // P0-U6 bad_page backstop: a shatter source
                            // block with a live head refcount is a
                            // two-owner frame — refuse the whole handout
                            // and leak the block (its members never
                            // circulate; the live owner keeps its count).
                            // The unlink keeps the lists consistent and
                            // frees the next head for the retry pass.
                            crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
                            if SEED_ALARMS.fetch_add(1, Ordering::Relaxed) < 8 {
                                crate::pr_err!(
                                    "SEED-ALLOC-BAD-POP pfn={} shatter order={}: refcount={} zone_free_cnt={} — REFUSED, two-owner block leaked (P0-U6)",
                                    block, shard_order, rc,
                                    self.free_pages.load(Ordering::Relaxed)
                                );
                            }
                            self.remove_from_free_list(block, shard_order);
                            self.free_pages
                                .fetch_sub(1usize << shard_order, Ordering::Relaxed);
                            continue;
                        }
                        // rc==0 with a clear OnFreelist is counter/list
                        // desync — remove_from_free_list below relinks the
                        // bookkeeping consistently; report the first few
                        // and proceed with the handout.
                        if !linked {
                            if SEED_ALARMS.fetch_add(1, Ordering::Relaxed) < 8 {
                                crate::pr_err!(
                                    "SEED-ALLOC-BAD-POP pfn={} shatter order={}: UNLINKED head (desync) — relinked by pop, refcount={} zone_free_cnt={}",
                                    block, shard_order, rc,
                                    self.free_pages.load(Ordering::Relaxed)
                                );
                            }
                        }
                    }
                    // Unlink the block from its list (one unlink;
                    // remove_from_free_list owns the nr_free decrement
                    // and clears the head's OnFreelist bit).
                    self.remove_from_free_list(block, shard_order);
                    let block_n = 1usize << shard_order;
                    let n_take = block_n.min(remaining);
                    // Hand out the first n_take members as order-0 pages.
                    for i in 0..n_take {
                        if let Some(p) = page_desc(block + i) {
                            // SAFETY: member of the just-popped block;
                            // zone lock held (MM-H2).
                                                    p.clear_all_flags();
                            p.reset_mapcount();
                            p.set_refcount(1);
                            p.set_order(0);
                            p.set_next_free(FREE_LIST_NULL);
                        }
                        out[got + i] = block + i;
                        bulk += 1;
                    }
                    got += n_take;
                    // Excess members go to the order-0 free list (they
                    // stay "free" for accounting — only the handed-out
                    // n_take leave it; the batched free_pages sub below
                    // covers exactly those).
                    let excess = block_n - n_take;
                    if excess > 0 {
                        let first = block + n_take;
                        let old_head = self.free_area[0].free_list.load(Ordering::Acquire);
                        // The members go on the list in address order, the
                        // first of them ahead of the old head.
                        for j in 0..excess {
                            if let Some(p) = page_desc(first + j) {
                                // SAFETY: member of the just-popped block;
                                // zone lock held.
                                                            p.set_refcount(0);
                                p.set_order(0);
                                p.set_next_free(if j + 1 < excess { first + j + 1 } else { old_head });
                                p.set_prev_free(if j == 0 { FREE_LIST_NULL } else { first + j - 1 });
                                p.set_flag(PageFlag::OnFreelist);
                            }
                        }
                        if old_head != FREE_LIST_NULL {
                            if let Some(p) = page_desc(old_head) {
                                p.set_prev_free(first + excess - 1);
                            }
                        }
                        self.free_area[0].free_list.store(first, Ordering::Release);
                        self.free_area[0].nr_free.fetch_add(excess, Ordering::Relaxed);
                    }
                    continue;
                }
            }
            // Small remainder: the original per-page path (its
            // free_pages/nr_free/vmstat accounting stays per-page
            // and exact — the counters below only cover the bulk segment).
            match self.alloc_pages_locked(0) {
                Some(pfn) => {
                    out[got] = pfn;
                    got += 1;
                }
                None => break,
            }
        }

        // Batched shared-line accounting for the bulk segment only.
        if bulk > 0 || leaked > 0 {
            self.free_pages.fetch_sub(bulk + leaked, Ordering::Relaxed);
            self.free_area[0].nr_free.fetch_sub(drained, Ordering::Relaxed);
            super::vmstat::note_alloc(self.zone_type, bulk as u64);
        }
        got
    }

    /// alloc_pages body WITHOUT taking the lock — caller holds self.lock.
    fn alloc_pages_locked(&self, order: usize) -> Option<usize> {
        if order > MAX_ORDER {
            return None;
        }

        // Find a free block at this order or higher
        for current_order in order..=MAX_ORDER {
            let head = self.free_area[current_order].free_list.load(Ordering::Acquire);
            if head != FREE_LIST_NULL {
                // Found a block, remove it and split if needed
                let result = self.alloc_from_order(current_order, order);
                if let Some(pfn) = result {
                    // Initialize ALL page descriptors of the block while still
                    // holding the zone lock: leaving refcount=0 (free-looking)
                    // outside the lock let a concurrent free path treat these
                    // pages as buddies and corrupt the free lists
                    // (review MM-H2).
                    //
                    // NOTE on the compound-page convention (review 4.4):
                    // Linux keeps tail refcounts at 0 with only the head
                    // counted.  Rux CANNOT adopt that: the arch teardown
                    // path (free_user_page_tables) walks every PTE and
                    // put_page()s EACH member page individually, so every
                    // member must own a count.  Blocks here are "allocation
                    // groups", not Linux compound pages.  The corresponding
                    // protection is the member-state check in free_pages()
                    // (an order>0 block is only released when every member
                    // is unreferenced).
                    let count = 1usize << order;
                    // /proc/vmstat pgalloc_* counters.
                    super::vmstat::note_alloc(self.zone_type, count as u64);
                    for i in 0..count {
                        if let Some(page) = page_desc(pfn + i) {
                            // SAFETY: pfn+i from alloc_from_order is valid; lock held.
                                                    page.clear_all_flags();
                            page.reset_mapcount();
                            page.set_refcount(1);
                        }
                    }
                    if let Some(leader) = page_desc(pfn) {
                        // SAFETY: leader pfn valid; lock held.
                                            leader.set_order(order as u8);
                        // SP-7 (stress-port r7): NO Referenced flag
                        // here. The reference kernel's prep_new_page
                        // hands out flag-clear pages — PG_referenced
                        // exists only after mark_page_accessed(). The
                        // old plant made every freshly allocated page
                        // look hot to reclaim: measured on the
                        // exhaustion class, 46% of all examined anon
                        // candidates rotated away on flags that no
                        // access ever set (the SP-7 VSCAN-CENSUS
                        // baseline; nothing in Rux sets Referenced on
                        // anon pages legitimately — lru_note_refs has
                        // no callers and the hardware accessed bit is
                        // never propagated).
                    }
                }
                if result.is_some() {
                    return result;
                }
                // P0-U6: alloc_from_order refused this order's head
                // (two-owner frame — leaked off every list). Fall through
                // to the next higher order instead of failing the
                // allocation while good blocks sit above it.
                continue;
            }
        }

        None
    }

    /// Allocate a block from a specific order level
    fn alloc_from_order(&self, current_order: usize, target_order: usize) -> Option<usize> {
        let head = self.free_area[current_order].free_list.load(Ordering::Acquire);
        if head == FREE_LIST_NULL {
            return None;
        }

        // Remove from free list
        self.remove_from_free_list(head, current_order);

        // P0-U6 bad_page backstop (2026-12-05, fake-OOM family): a popped
        // block carrying a live refcount is a TWO-OWNER frame — its producer
        // is a free of a frame some owner still holds (allocated-frame
        // re-free, or a table/data run freed through the raw path), which
        // relinked it here. The old detector printed and handed the frame
        // out anyway: the handout IS the collision (the second owner
        // scribbles over the first; the cascade ends in the NULL+offset
        // dereferences observed after the systemd freeze stage). The
        // reference's check_new_page refuses such a page and leaks it —
        // mirror that: the block stays off every list (leaked, never
        // circulated) and the allocation fails loudly instead.
        {
            // Descriptor access under the zone lock (INV-MM-2 locked-chain
            // arm).
            if let Some(p) = super::edges::page_ref_of(head) {
                if p.refcount() != 0 {
                    crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
                    if SEED_ALARMS.fetch_add(1, Ordering::Relaxed) < 8 {
                        crate::pr_err!(
                            "SEED-ALLOC-BAD-POP pfn={} from order={} (want {}): refcount={} zone_free_cnt={} — REFUSED, two-owner frame leaked (P0-U6)",
                            head, current_order, target_order, p.refcount(),
                            self.free_pages.load(Ordering::Relaxed)
                        );
                    }
                    return None;
                }
            }
        }

        let mut pfn = head;
        let mut order = current_order;

        // Split blocks until we reach target order
        while order > target_order {
            order -= 1;
            let buddy_pfn = pfn + (1usize << order);

            // Add buddy to free list
            self.add_to_free_list(buddy_pfn, order);
        }

        // Update free pages count
        self.free_pages.fetch_sub(1usize << target_order, Ordering::Relaxed);

        // Update page descriptor
        if let Some(page) = page_desc(pfn) {
            // SAFETY: pfn is within zone range (validated above), lock is held.
                    page.set_refcount(1);
            page.set_order(target_order as u8);
            // CRITICAL: Clear next_free to prevent stale pointer corruption
            page.set_next_free(FREE_LIST_NULL);
        }

        Some(pfn)
    }

    /// Free pages to this zone
    ///
    /// # Arguments
    /// - `pfn`: Page frame number of the block to free
    /// - `order`: Order of the block
    pub fn free_pages(&self, pfn: usize, order: usize) {
        // /proc/vmstat pgfree counter (the pages really go back to the
        // free lists further down, after the range check).
        super::vmstat::note_free(1u64 << order);

        if order > MAX_ORDER {
            return;
        }

        // Check if pfn is within zone range
        let start = self.zone_start_pfn.load(Ordering::Acquire);
        let end = self.zone_end_pfn.load(Ordering::Acquire);
        if pfn < start || pfn >= end {
            return;
        }

        // FORENSIC (fake-OOM family) RAW-FREE WATCHPOINT: a frame carrying a
        // LIVE page-table ledger stamp is about to be freed through the RAW
        // path (not free_page_table_checked). That stamps-out a live table
        // tree — the seed of the stale-tree/cascade corruption. The stamp
        // stays live, so the alloc side can also catch the frame being
        // handed out again ("DOUBLE-ALLOC still live"). Print with a
        // frame-pointer chain to name the offender.
        if crate::arch::mm::mmu_init::alloc_stage_is_late()
            && crate::arch::mm::mmu_init::PtLedger::is_live_table(pfn as u64)
        {
            static RAWFREE_REPORTS: AtomicUsize = AtomicUsize::new(0);
            if RAWFREE_REPORTS.fetch_add(1, Ordering::Relaxed) < 6 {
                crate::pr_err!(
                    "RAW-FREE-OF-LIVE-TABLE pfn={:#x} order={} by pid={} — stack:",
                    pfn, order,
                    crate::process::current_pid()
                );
                let mut frames: [u64; 10] = [0; 10];
                // Reads the frame-pointer chain of the current stack
                // (INV-MM-2 diag arm: this CPU's own stack).
                {
                    let s0 = crate::debug::backtrace::current_frame_pointer();
                    super::edges::walk_fp_chain(s0, &mut frames);
                }
                for f in frames.iter() {
                    if *f == 0 {
                        break;
                    }
                    crate::pr_err!("  RAW-FREE frame {:#x}", f);
                }
            }
            // mmforensics fix (2026-11-15): REFUSE the free and QUARANTINE
            // the frame. The capture evidence (pfn 0x6bd1 boot) showed the
            // old print-then-free behavior is the double-availability
            // engine itself: the frame re-enters the buddy while its
            // previous owners (live table stamp, cache entry, stale PTEs)
            // all still reference it, and every re-allocation re-collides
            // (observed: one frame re-stamped by five trees in one boot,
            // ending in a SIGSEGV cascade). A live-stamped frame has NO
            // legitimate raw free (legit table frees clear the stamp via
            // PtLedger::take() first) — leak it and mark it poisoned so
            // no other free path ever picks it up either.
            crate::arch::mm::mmu_init::PtLedger::poison_table(pfn as u64);
            return;
        }

        let _guard = self.lock.lock_irqsave();

        // R21-2: reset the descriptor — every raw-free caller's comments
        // claim this happens here, but no store existed: pages landed on
        // the freelist with refcount==1, is_buddy_free rejected every
        // merge involving them (order-0 accumulation, INV-REF-2 violation)
        // and meminfo miscounted them as used.
        {
            if let Some(page) = page_desc(pfn) {
                            page.set_refcount(0);
                page.clear_flag(super::page_desc::PageFlag::Referenced);
            }
        }

        // R15-3: TRUE double-free tripwire on the primary allocator path.
        // OnFreelist is the authoritative linked-state bit: if it is still
        // set, the page is STILL LINKED in a freelist, so this is a genuine
        // double free. Proceeding would relink an already-linked block
        // (two lists share its next_free) and corrupt both — leak it
        // instead, like Linux's bad_page() path.
        //
        // pcachewedge (2026-11-15): OnPcp is the SAME class of linked
        // state — the frame sits on a per-CPU pageset row. A raw zone
        // free of a pcp-cached frame (the teardown echo of a stale tree
        // reference: the frame was freed once before, cached, and the
        // stale walk frees it again) links it into the buddy WHILE the
        // row still hands it out — one frame, two future owners, and
        // the re-alloc stamps it as a live page table in between (the
        // observed RAW-FREE-OF-LIVE-TABLE mid-flight re-stamp). Refuse
        // identically: leak + taint, never double-link.
        {
            if let Some(page) = page_desc(pfn) {
                            if page.test_flag(PageFlag::OnFreelist)
                    || page.test_flag(PageFlag::OnPcp)
                {
                    // Taint-only reporting: this runs under the zone
                    // lock; raw putchar / printk here can wedge the
                    // console path (same discipline as the heap
                    // buddy's R43 tripwires).
                    crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
                    DOUBLE_FREE_COUNT.fetch_add(1, Ordering::Relaxed);
                    return;
                }
            }
        }
        // QUARANTINE refusal (mmforensics lane): a poisoned frame (ever
        // double-tracked — see PtLedger::poison_table) must never re-enter
        // the allocator; its stale references make every future owner a
        // collision. Silent + taint + counter (zone lock held — same
        // discipline as R15-3 above).
        if crate::arch::mm::mmu_init::PtLedger::is_poisoned(pfn as u64) {
            crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
            crate::debug::driftwatch::MM_POISON_FREES.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // P0-U6 (2026-12-05): a free carrying MORE than one reference is
        // broken in every known caller discipline — put-first teardowns
        // arrive at 0, the single-reference disciplines (page-table frames
        // via free_page_table, compaction, vmap stacks) arrive at exactly
        // 1. rc >= 2 means the block still has two or more owners; linking
        // it here hands it to a third. Refuse the free (the block leaks
        // with its owners intact). R15-3 reporting discipline: zone lock
        // held — taint + counter only, no console traffic.
        {
            if let Some(page) = page_desc(pfn) {
                if page.refcount() > 1 {
                    crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
                    MULTIREF_FREE_COUNT.fetch_add(1, Ordering::Relaxed);
                    return;
                }
            }
        }
        // Member-state invariant for high-order frees (review 4.4):
        // the block's members are reset by add_to_free_list() when the
        // (possibly merged) block joins the free list (R25-4 zeroes every
        // member).  A caller freeing an order>0 block therefore must not
        // have outstanding put_page-able references on any member —
        // members carry per-page refcounts in Rux (see alloc_pages note);
        // freeing a block whose members are still PTE-mapped is a caller
        // bug that no metadata here can detect.
        let mut current_pfn = pfn;
        let mut current_order = order;

        // Try to merge with buddy
        while current_order < MAX_ORDER {
            let buddy_pfn = self.find_buddy(current_pfn, current_order);

            // Check if buddy is free
            if !self.is_buddy_free(buddy_pfn, current_order) {
                break;
            }

            // Remove buddy from free list
            self.remove_from_free_list(buddy_pfn, current_order);

            // Merge: take lower address
            current_pfn = current_pfn.min(buddy_pfn);
            current_order += 1;
        }

        // Add merged block to free list
        self.add_to_free_list(current_pfn, current_order);

        // Update free pages count
        self.free_pages.fetch_add(1usize << order, Ordering::Relaxed);
    }

    /// Find buddy PFN
    fn find_buddy(&self, pfn: usize, order: usize) -> usize {
        pfn ^ (1usize << order)
    }

    /// Check if buddy is free
    ///
    /// Mirrors `page_is_buddy()` in mm/page_alloc.c: the candidate must
    /// actually be ON the free list (PageBuddy/OnFreelist), not merely
    /// look free.  Checking only `refcount == 0 && order == order`
    /// misjudged pages that are free-looking but not linked (PCP-resident
    /// pages, freshly-allocated-but-not-yet-initialized pages, reserved
    /// pages outside memblock tracking) as mergeable — merging such a page
    /// gave one PFN two owners (review 4.5).
    fn is_buddy_free(&self, buddy_pfn: usize, order: usize) -> bool {
        // Check if buddy is in zone range
        let start = self.zone_start_pfn.load(Ordering::Acquire);
        let end = self.zone_end_pfn.load(Ordering::Acquire);
        if buddy_pfn < start || buddy_pfn >= end {
            return false;
        }

        // buddy_pfn is within zone range; read-only access — the zone
        // lock is held so the descriptor's linked-state is stable
        // (INV-MM-2 locked-chain arm).
        match super::edges::page_ref_of(buddy_pfn) {
            // A buddy is only suitable for merging if ALL of:
            // 1. refcount == 0 (free)
            // 2. OnFreelist is set (authoritative linked-state bit)
            // 3. order matches the free-list order being merged at
            // 4. not a reserved page
            Some(page) => {
                page.refcount() == 0
                    && page.test_flag(PageFlag::OnFreelist)
                    && page.order() == order as u8
                    && !page.test_flag(PageFlag::Reserved)
            }
            None => false,
        }
    }

    /// Add block to free list (at the head, the reference's list_add)
    fn add_to_free_list(&self, pfn: usize, order: usize) {
        // R25-4: every page joining a freelist takes refcount 0 — split
        // buddies previously re-entered with the parent allocation's
        // refcount==1, permanently disabling merges (INV-BUDDY-1).
        {
            let count = 1usize << order;
            for i in 0..count {
                if let Some(pg) = super::edges::page_of(pfn + i) {
                    pg.set_refcount(0);
                }
            }
        }
        let head = self.free_area[order].free_list.load(Ordering::Acquire);

        // Update Page descriptor's free list pointers
        if let Some(page) = page_desc(pfn) {
            // SAFETY: pfn is from alloc_pages (valid), lock is held.
                    page.set_next_free(head);
            page.set_prev_free(FREE_LIST_NULL);
            page.set_flag(PageFlag::OnFreelist);
            page.set_order(order as u8);
        }
        // The old head is no longer first.
        if head != FREE_LIST_NULL {
            if let Some(first) = page_desc(head) {
                // head came from this free list under the zone lock (INV-MM-2).
                first.set_prev_free(pfn);
            }
        }

        // Set new head
        self.free_area[order].free_list.store(pfn, Ordering::Release);
        self.free_area[order].inc_free();
    }

    /// Add block to free list during initialization (no buddy merging)
    /// This is used during zone initialization when we know pages are not in any list
    pub fn add_to_free_list_init(&self, pfn: usize, order: usize) {
        let head = self.free_area[order].free_list.load(Ordering::Acquire);

        // Update Page descriptor's free list pointers
        if let Some(page) = page_desc(pfn) {
            // SAFETY: pfn is within zone range, called during init (single-threaded).
            page.set_next_free(head);
            page.set_prev_free(FREE_LIST_NULL);
            page.set_order(order as u8);
            page.set_flag(PageFlag::OnFreelist);
        }
        if head != FREE_LIST_NULL {
            if let Some(first) = page_desc(head) {
                first.set_prev_free(pfn);
            }
        }

        // Set new head
        self.free_area[order].free_list.store(pfn, Ordering::Release);
        self.free_area[order].inc_free();

        // Update free pages count
        self.free_pages.fetch_add(1usize << order, Ordering::Relaxed);
    }

    /// Remove block from free list: the reference's list_del — two
    /// pointer updates whatever the block's position (every buddy merge
    /// takes its buddy out of the list, and the lists hold thousands of
    /// blocks; walking to the block from the head kept the zone lock and
    /// interrupts off for seconds on one munmap).
    fn remove_from_free_list(&self, pfn: usize, order: usize) {
        let head = self.free_area[order].free_list.load(Ordering::Acquire);
        match super::edges::page_ref_of(pfn) {
            // pfn is on the free list, lock held (INV-MM-2).
            Some(page) => {
                let prev = page.prev_free();
                let next = page.next_free();
                if head == pfn {
                    debug_assert!(prev == FREE_LIST_NULL);
                    self.free_area[order].free_list.store(next, Ordering::Release);
                } else {
                    debug_assert!(super::edges::page_ref_of(prev)
                        .is_some_and(|before| before.next_free() == pfn));
                    if let Some(before) = super::edges::page_ref_of(prev) {
                        before.set_next_free(next);
                    }
                }
                debug_assert!(next == FREE_LIST_NULL
                    || super::edges::page_ref_of(next)
                        .is_some_and(|after| after.prev_free() == pfn));
                if next != FREE_LIST_NULL {
                    if let Some(after) = super::edges::page_ref_of(next) {
                        after.set_prev_free(if head == pfn { FREE_LIST_NULL } else { prev });
                    }
                }
            }
            // No descriptor for a block said to be on the list: the old
            // stance for a missing descriptor, kept — drop the rest of
            // the list it heads.
            None => {
                if head == pfn {
                    self.free_area[order].free_list.store(FREE_LIST_NULL, Ordering::Release);
                }
            }
        }

        self.free_area[order].dec_free();
        // R15-6: the removed page leaves the freelist — clear the
        // authoritative linked bit.
        if let Some(rp) = super::edges::page_of(pfn) {
            rp.clear_flag(PageFlag::OnFreelist);
        }
    }

    /// Allocate a single page from the buddy free list (for compaction).
    ///
    /// Unlike `alloc_pages()`, this does not update page descriptor refcount
    /// or flags — the caller is responsible for that.
    pub fn alloc_single_page(&self) -> Option<usize> {
        // R31-6: serialize like alloc_pages — the sole caller (compaction)
        // runs at peak zone pressure; the unlocked twin corrupted freelists.
        let _guard = self.lock.lock_irqsave();
        self.alloc_from_order(0, 0)
    }

    /// Check if a free block of the given order exists.
    pub fn has_free_block(&self, order: usize) -> bool {
        if order > MAX_ORDER {
            return false;
        }
        !self.free_area[order].is_empty()
    }

    /// FORENSIC (fake-OOM family): compare each order's DECLARED free-block
    /// count with the length actually reachable by walking the `next_free`
    /// chain. A declared count above the walked length means the chain is
    /// broken (a linked page's `next_free` no longer points into the list —
    /// every page after the break is unreachable to the allocator while the
    /// counters still claim it). Walk is bounded and cycle-guarded; it runs
    /// WITHOUT the zone lock (diagnostic path only).
    ///
    /// Returns (declared_blocks, walked_blocks, head_pfn) per order.
    pub fn forensic_free_report(&self) -> [(usize, usize, usize); MAX_ORDER + 1] {
        let mut out = [(0usize, 0usize, 0usize); MAX_ORDER + 1];
        for order in 0..=MAX_ORDER {
            let declared = self.free_area[order].nr_free();
            let mut cur = self.free_area[order].free_list.load(Ordering::Acquire);
            let head = cur;
            let mut walked = 0usize;
            let mut guard = 0usize;
            while cur != FREE_LIST_NULL {
                walked += 1;
                guard += 1;
                if guard > 4_000_000 {
                    break; // runaway/cyclic chain
                }
                // Read-only descriptor access on the diagnostic path
                // (INV-MM-2 chain arm).
                let Some(page) = super::edges::page_ref_of(cur) else {
                    break;
                };
                let next = page.next_free();
                if next == cur {
                    break; // self-loop
                }
                cur = next;
            }
            out[order] = (declared, walked, if head == FREE_LIST_NULL { 0 } else { head });
        }
        out
    }

    /// Get zone statistics
    pub fn stats(&self) -> ZoneStats {
        ZoneStats {
            zone_type: self.zone_type,
            zone_id: self.zone_id,
            node_id: self.node_id,
            start_pfn: self.start_pfn(),
            end_pfn: self.end_pfn(),
            spanned_pages: self.spanned_pages(),
            present_pages: self.present_pages(),
            managed_pages: self.managed_pages(),
            free_pages: self.nr_free(),
            free_blocks: [
                self.free_area[0].nr_free(),
                self.free_area[1].nr_free(),
                self.free_area[2].nr_free(),
                self.free_area[3].nr_free(),
                self.free_area[4].nr_free(),
                self.free_area[5].nr_free(),
                self.free_area[6].nr_free(),
                self.free_area[7].nr_free(),
                self.free_area[8].nr_free(),
                self.free_area[9].nr_free(),
                self.free_area[10].nr_free(),
            ],
        }
    }
}

/// Zone statistics
#[derive(Debug, Clone, Copy)]
pub struct ZoneStats {
    pub zone_type: ZoneType,
    pub zone_id: usize,
    pub node_id: usize,
    pub start_pfn: usize,
    pub end_pfn: usize,
    pub spanned_pages: usize,
    pub present_pages: usize,
    pub managed_pages: usize,
    pub free_pages: usize,
    pub free_blocks: [usize; MAX_ORDER + 1],
}

// ==================== GFP Flags ====================

/// GFP (Get Free Pages) flags
///
/// These flags control allocation behavior and zone selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GfpFlags(pub u32);

impl GfpFlags {
    /// Normal kernel allocation
    pub const GFP_KERNEL: GfpFlags = GfpFlags(0x01);

    /// User space allocation
    pub const GFP_USER: GfpFlags = GfpFlags(0x02);

    /// High priority allocation (can use atomic reserves)
    pub const GFP_ATOMIC: GfpFlags = GfpFlags(0x04);

    /// DMA compatible allocation
    pub const GFP_DMA: GfpFlags = GfpFlags(0x08);

    /// DMA32 compatible allocation
    pub const GFP_DMA32: GfpFlags = GfpFlags(0x10);

    /// Zero pages on allocation
    pub const __GFP_ZERO: GfpFlags = GfpFlags(0x100);

    /// High memory allocation (not used on RISC-V)
    pub const __GFP_HIGHMEM: GfpFlags = GfpFlags(0x200);

    /// Movable allocation
    pub const __GFP_MOVABLE: GfpFlags = GfpFlags(0x400);

    /// Get zone type for this GFP mask
    pub fn zone_type(&self) -> ZoneType {
        if self.0 & Self::GFP_DMA.0 != 0 {
            ZoneType::ZoneDma
        } else if self.0 & Self::GFP_DMA32.0 != 0 {
            ZoneType::ZoneDma32
        } else if self.0 & Self::__GFP_MOVABLE.0 != 0 {
            ZoneType::ZoneMovable
        } else {
            ZoneType::ZoneNormal
        }
    }
}

// ==================== Helper Functions ====================

/// Integer square root (Newton's method).
/// Following int_sqrt() in lib/math/int_sqrt.c.
fn int_sqrt(n: usize) -> usize {
    if n < 2 {
        return n;
    }
    let mut x = n;
    let mut y = (x + 1) / 2;
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}

/// Setup per-zone watermarks following `__setup_per_zone_wmarks()` in
/// mm/page_alloc.c.
///
/// # Arguments
/// - `zones`: iterator over mutable references to initialised zones
/// - `total_managed`: sum of managed_pages across all zones
pub fn setup_per_zone_wmarks(
    zones: &[&Zone],
    total_managed: usize,
) {
    if total_managed == 0 {
        return;
    }

    // min_free_kbytes = int_sqrt(lowmem_kbytes * 16)
    // clamped to [128, 262144]
    // (mm/page_alloc.c __setup_per_zone_wmarks(); the historical "/ 4" here
    // made every watermark four times smaller than Linux's)
    let managed_kb = total_managed * PAGE_SIZE / 1024;
    let mut min_free_kbytes = int_sqrt(managed_kb * 16);
    if min_free_kbytes < 128 {
        min_free_kbytes = 128;
    }
    if min_free_kbytes > 262144 {
        min_free_kbytes = 262144;
    }

    // Convert to pages (PAGE_SIZE = 4096 = 4 KB)
    let pages_min = min_free_kbytes * 1024 / PAGE_SIZE;

    for zone in zones.iter() {
        let zone_managed = zone.managed_pages.load(Ordering::Acquire);
        if zone_managed == 0 {
            continue;
        }

        // WMARK_MIN = max(pages_min, pages_min * zone_managed / total_managed)
        let wmark_min = core::cmp::max(
            pages_min,
            pages_min * zone_managed / total_managed,
        );

        // watermark_gap = max(wmark_min / 4, zone_managed * 10 / 10000)
        let gap = core::cmp::max(
            wmark_min / 4,
            zone_managed * 10 / 10000,
        );

        let wmark_low = wmark_min + gap;
        let wmark_high = wmark_low + gap;

        zone.set_watermark(WMARK_MIN, wmark_min);
        zone.set_watermark(WMARK_LOW, wmark_low);
        zone.set_watermark(WMARK_HIGH, wmark_high);
    }
}

/// Convert PFN to physical address
/// Returns 0 if the multiplication would overflow
pub fn pfn_to_phys(pfn: usize) -> usize {
    pfn.checked_mul(PAGE_SIZE).unwrap_or(0)
}

/// Convert physical address to PFN
pub fn phys_to_pfn(phys: usize) -> usize {
    phys / PAGE_SIZE
}

/// Print zone information
pub fn print_zone_info(zone: &Zone) {
    crate::println!("Zone {} (Node {}):", zone.zone_type().name(), zone.node_id());
    crate::println!("  Start PFN:    {:#x}", zone.start_pfn());
    crate::println!("  End PFN:      {:#x}", zone.end_pfn());
    crate::println!("  Spanned:      {} pages ({} MB)",
        zone.spanned_pages(),
        zone.spanned_pages() * PAGE_SIZE / (1024 * 1024));
    crate::println!("  Present:      {} pages", zone.present_pages());
    crate::println!("  Managed:      {} pages", zone.managed_pages());
    crate::println!("  Free:         {} pages ({} MB)",
        zone.nr_free(),
        zone.nr_free() * PAGE_SIZE / (1024 * 1024));
    crate::println!("  Watermarks:   min={} low={} high={}",
        zone.watermark(WMARK_MIN),
        zone.watermark(WMARK_LOW),
        zone.watermark(WMARK_HIGH));
    crate::println!("  Free blocks per order:");
    for order in 0..=MAX_ORDER {
        let nr = zone.free_pages_order(order);
        if nr > 0 {
            crate::println!("    Order {}: {} blocks ({} pages each)",
                order, nr, 1usize << order);
        }
    }
}


// FORENSIC (fake-OOM family): rate-limit counters for the seed detectors —
// SEED-ALLOC-BAD-POP (allocating a block that was live or unlinked) and the
// OnFreelist double-free tripwire in free_pages().
pub static SEED_ALARMS: AtomicUsize = AtomicUsize::new(0);
pub static DOUBLE_FREE_COUNT: AtomicUsize = AtomicUsize::new(0);
/// P0-U6 (2026-12-05): frees REFUSED because the block still carries two
/// or more references (multi-owner frame — linking it would hand it to a
/// third owner). The block leaks with its owners intact.
pub static MULTIREF_FREE_COUNT: AtomicUsize = AtomicUsize::new(0);

