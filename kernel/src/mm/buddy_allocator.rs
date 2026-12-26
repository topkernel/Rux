//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! Buddy System Memory Allocator
//!
//! Improved version: Metadata and user data are stored separately to prevent BlockHeader corruption
//!
//! # Safety Invariants — Kernel Heap Buddy Free List
//!
//! This is the `#[global_allocator]` buddy for kernel heap allocations.
//! The same INV-BUDDY-1 through INV-BUDDY-5 invariants from `zone.rs` apply,
//! with `BlockMeta.free == 1` replacing `_refcount == 0` as the free indicator
//! and `BlockMeta.order` as the per-page order field.
//!
//! Additionally:
//!
//! - **INV-HEAP-1**: `BlockMeta.prev`/`next` are valid page indices (< MAX_PAGES)
//!   or `u32::MAX` (null sentinel). No truncation occurs — fields are `u32`.
//!
//! - **INV-HEAP-2**: `free_lists[order]` is either `EMPTY_LIST` or a valid
//!   page index within `[0, MAX_PAGES)`.
//!
//! - **INV-HEAP-3** (session 5, wedge fix): the per-page FREE bit lives in
//!   `free_bits`, a word-strided bitmap; `BlockMeta.free` is authoritative
//!   for LIST LEADERS only (interior pages' byte stays stale). The bitmap
//!   is the exact per-page free state and is what the R9-14 double-free
//!   check consults. Interior pages' `order` bytes are maintained by a
//!   tight raw-pointer fill (report fidelity for the ORDER_MISMATCH arm);
//!   they carry the order of the block they currently belong to.
//!
//!   Why: the old mark-every-page loops ran `meta.get_mut()` (bounds
//!   assert + UnsafeCell call) per page inside `add_to_free_list` /
//!   `remove_from_free_list` / `init_block`, all under the single
//!   irqsave heap lock. On a 1 GiB heap (2^18 pages, seeded as one
//!   order-18 block) an order-scale add/remove walked 262144 heavy
//!   iterations per level; gdb on the ww-v2 wedge caught cpu1 grinding
//!   exactly that loop under tcp_timer softirq while cpu0 spun on the
//!   same lock in the alloc path (terminal 15+ min system freeze,
//!   session-4 record). The bitmap fill is 4096 word ops for the same
//!   block; the order fill is a call-free byte loop.
//!
//! Mainline consolidation (2026-11-27): zero unsafe keywords — the
//! UnsafeCell block edges, the Send/Sync commitments and the GlobalAlloc
//! trait seams live in the audited unsafe file (`crate::mm::edges`,
//! INV-MM-14/15 families); this file holds the logic as safe code.

#![forbid(unsafe_code)]

use core::alloc::Layout;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use crate::sync::spinlock::Spinlock;

const PAGE_SIZE: usize = 4096;

// Use config value for max order
const MAX_ORDER: usize = crate::config::BUDDY_MAX_ORDER;

// Hardcoded heap start address for early boot.
// Uses phys_to_virt() to get the virtual address in the linear mapping region.
// riscv64: PAGE_OFFSET 0xffffffd600000000 over PHYS base 0x80000000.
// x86_64: linear map at 0xffff888000000000 over phys 0; heap placed at 1GB
// (clear of the image window 0x200000..0xa00000 and the q35 ECAM hole).
#[cfg(feature = "riscv64")]
// RUX-RISCV-LAYOUT-8 (cov campaign): moved with the window end again,
// 0x81e0_0000 -> 0x8220_0000 (see main.rs KERNEL_RESERVE_SIZE note).
const KERNEL_HEAP_PHYS: usize = 0x8220_0000;
#[cfg(feature = "riscv64")]
const VA_PA_OFFSET: usize = 0xffffffd600000000 - 0x80000000;
#[cfg(feature = "x86_64")]
const KERNEL_HEAP_PHYS: usize = 0x4000_0000;
#[cfg(feature = "x86_64")]
const VA_PA_OFFSET: usize = 0xffff_8880_0000_0000;
// aarch64: heap follows the 32MB kernel window (see memory_layout.rs)
#[cfg(feature = "aarch64")]
const KERNEL_HEAP_PHYS: usize = 0x4280_0000;
#[cfg(feature = "aarch64")]
// The aarch64 linear map places phys P at PAGE_OFFSET + P (identity from 0),
// unlike riscv64 which mounts phys RAM_BASE at PAGE_OFFSET.
const VA_PA_OFFSET: usize = 0xffff_c000_0000_0000;
const HEAP_START: usize = KERNEL_HEAP_PHYS + VA_PA_OFFSET;

// Heap size - read from configuration file
const HEAP_SIZE: usize = crate::config::KERNEL_HEAP_SIZE;

/// Maximum number of pages (for metadata array size)
const MAX_PAGES: usize = HEAP_SIZE / PAGE_SIZE;

/// Words in the per-page free bitmap (INV-HEAP-3).
pub(super) const FREE_BITMAP_WORDS: usize = (MAX_PAGES + 63) / 64;

/// Empty list marker (use out-of-range value)
const EMPTY_LIST: usize = MAX_PAGES + 1;

// ---------------------------------------------------------------------------
// alloc-crash r12-16 forensics: exact page-flow accounting for the
// "heap 100% full while the live-site ledger is nearly empty" contradiction
// (a2: 1015808K window, 68K free; a3: 0K free, tracked-live ~13MB).
//
// NET_PAGES[order] counts pages HANDED OUT minus pages RETURNED at each
// order (unconditional relaxed atomics — correctness-neutral). The sum
// over orders is the allocator's own "used" figure; comparing it with the
// free-list census at the ALLOCTHROW moment tells whether the pages are
// held by live allocations or vanished from both the free lists and the
// ledger (orphaning via the free-refuse paths below).
//
// FREE_REFUSED counts frees dropped on the floor by the guard rails —
// every refusal permanently orphans that block's pages (the block never
// returns to a free list). A refused-free count that grows with uptime IS
// the leak when the live table is clean.
// ---------------------------------------------------------------------------
pub static NET_PAGES: [AtomicUsize; MAX_ORDER + 1] =
    [const { AtomicUsize::new(0) }; MAX_ORDER + 1];

/// Free-refusal breakdown, indexed by FreeRefuse kind.
pub static FREE_REFUSED: [AtomicUsize; 8] = [const { AtomicUsize::new(0) }; 8];

/// Free-refusal kinds (index into FREE_REFUSED).
pub const FR_OUT_OF_WINDOW: usize = 0;
pub const FR_DOUBLE_FREE: usize = 1;
pub const FR_ORDER_MISMATCH: usize = 2;
pub const FR_TASK_LIVE: usize = 3;
pub const FR_ORDER_TOO_BIG: usize = 4;
pub const FR_UNALIGNED: usize = 5;

/// Last N refused frees: (addr, incoming order, meta_order, meta_free).
pub static REFUSED_RING: [AtomicUsize; 64] = [const { AtomicUsize::new(0) }; 64];
static REFUSED_RING_POS: AtomicUsize = AtomicUsize::new(0);

fn refused_free_note(kind: usize, addr: usize, order: usize, meta_order: u8, meta_free: u8) {
    FREE_REFUSED[kind.min(7)].fetch_add(1, Ordering::Relaxed);
    let pos = REFUSED_RING_POS.fetch_add(1, Ordering::Relaxed) % 16;
    let slot = pos * 4;
    REFUSED_RING[slot].store(addr, Ordering::Relaxed);
    REFUSED_RING[slot + 1].store(order, Ordering::Relaxed);
    REFUSED_RING[slot + 2].store(meta_order as usize, Ordering::Relaxed);
    REFUSED_RING[slot + 3].store(meta_free as usize, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Buddy IN-USE guard (childhang lane, 2026-12-02) — the packed-layer
// lying-slot treatment (9e4f4b108) extended to the page-granular layer.
//
// Defect class this convicts: page-granular blocks handed out while
// already owned. The live capture that motivates it: two FdTables'
// `slots: Box<[FdSlot; 1024]>` blocks (8 KB each, buddy order 1) read
// each other's slot words — the bench child's fd3 resolved the runner's
// pfd[0] File (fid-verified; W-EBADF-ROFLAGS flags=0x800 = pfd[0]'s
// genuine O_RDONLY|O_NONBLOCK) while an immediate re-read of the same
// task's own table returned the correct /dev/null File, and the fdget
// identity was stable — i.e. the slot WORD was physically shared
// (two owners, last writer visible). The 8 KB Box is a buddy order-1
// handout: the packed layers' IN-USE bitmaps cannot see it, which is
// exactly why no GUARD_ALLOC_COLLIDE ever printed.
//
// Mechanism (packed-layer parity): an OUT-OF-BAND per-page IN-USE
// bitmap, checked at BOTH slot transitions under the existing heap
// lock. Alloc arm: a block whose pages are already IN-USE is never
// handed out — the block is retired from its free list (a bounded,
// LOUD leak), the heap is tainted, and the handoff is named with the
// taker's first frames. Free arm: a block whose pages are not all
// IN-USE is a double/foreign free — refused + tainted. The bitmap is
// whole-page (one bit per page): order-0/1 blocks — the alias sizes —
// cost one word RMW per transition; a MAX_ORDER block costs 64.
//
// Not covered by design: single-owner writes THROUGH a live block to a
// neighboring live block's memory are address-space corruption above
// this layer (the packed guard's boundary, too). This guard convicts
// the allocator's own double-handoff/double-reclaim transitions.
// ---------------------------------------------------------------------------

/// One IN-USE bit per heap page (INV-HEAP-4): set at alloc handoff,
/// cleared at accepted free. Out-of-band — never lives inside a block.
static BUDDY_IN_USE: [AtomicU64; FREE_BITMAP_WORDS] =
    [const { AtomicU64::new(0) }; FREE_BITMAP_WORDS];

/// Colliding handoffs observed (the packed layer's GUARD_ALLOC_COLLIDE
/// page-granular twin).
pub static BUDDY_GUARD_COLLIDE: AtomicUsize = AtomicUsize::new(0);
/// Refused foreign/double frees observed at the page layer.
pub static BUDDY_GUARD_REFUSED: AtomicUsize = AtomicUsize::new(0);

/// Any page of [page_idx, page_idx + npages) already IN-USE?
/// Caller holds the heap lock (the bits are buddy-lock-protected).
fn guard_range_in_use(page_idx: usize, npages: usize) -> bool {
    let mut i = page_idx;
    let end = page_idx + npages;
    while i < end {
        if BUDDY_IN_USE[i / 64].load(Ordering::Relaxed) >> (i % 64) & 1 == 1 {
            return true;
        }
        i += 1;
    }
    false
}

/// Mark [page_idx, page_idx + npages) IN-USE (alloc handoff).
fn guard_range_set(page_idx: usize, npages: usize) {
    let mut i = page_idx;
    let end = page_idx + npages;
    while i < end {
        BUDDY_IN_USE[i / 64].fetch_or(1u64 << (i % 64), Ordering::Relaxed);
        i += 1;
    }
}

/// Clear [page_idx, page_idx + npages) IN-USE (accepted free).
fn guard_range_clear(page_idx: usize, npages: usize) {
    let mut i = page_idx;
    let end = page_idx + npages;
    while i < end {
        BUDDY_IN_USE[i / 64].fetch_and(!(1u64 << (i % 64)), Ordering::Relaxed);
        i += 1;
    }
}

/// Budgeted collision report + taint. `ra` names the taker (the fp walk
/// is bounded to 4 frames; the buddy lock is held — direct console bytes,
/// the deadlock-printer discipline).
fn guard_note_collide(addr: usize, page_idx: usize, npages: usize, order: usize) {
    BUDDY_GUARD_COLLIDE.fetch_add(1, Ordering::Relaxed);
    crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
    static COLL_N: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
    if COLL_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
        let mut frames = [0u64; 4];
        let s0 = crate::debug::backtrace::current_frame_pointer();
        crate::mm::edges::walk_fp_chain(s0, &mut frames);
        let f0 = crate::debug::ksyms::lookup_ra(frames[0])
            .map(|(n, _, off)| alloc::format!("{}+{:#x}", n, off))
            .unwrap_or_else(|| alloc::string::String::from("?"));
        use crate::console::putchar_no_lock as gput;
        let mut s = alloc::string::String::new();
        use core::fmt::Write;
        // name the first colliding page offset inside the block
        let mut first = npages;
        let mut i = page_idx;
        while i < page_idx + npages {
            if BUDDY_IN_USE[i / 64].load(Ordering::Relaxed) >> (i % 64) & 1 == 1 {
                first = i - page_idx;
                break;
            }
            i += 1;
        }
        let _ = write!(
            s,
            "GUARD-ALLOC-COLLIDE block=[{:#x},{:#x}) order={} first-owned-page-off={} taker ra={:#x} ({})\n",
            addr,
            addr + npages * PAGE_SIZE,
            order,
            first,
            frames[0],
            f0
        );
        for &c in s.as_bytes() {
            gput(c);
        }
    }
}

/// Budgeted free-side refusal report + taint.
fn guard_note_refuse(addr: usize, npages: usize, order: usize) {
    BUDDY_GUARD_REFUSED.fetch_add(1, Ordering::Relaxed);
    crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
    static REF_N: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
    if REF_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
        use crate::console::putchar_no_lock as gput;
        let mut s = alloc::string::String::new();
        use core::fmt::Write;
        let _ = write!(
            s,
            "GUARD-FREE-REFUSED block=[{:#x},{:#x}) order={} (pages not IN-USE: double/foreign free)\n",
            addr,
            addr + npages * PAGE_SIZE,
            order
        );
        for &c in s.as_bytes() {
            gput(c);
        }
    }
}


/// Block metadata (stored separately, not mixed with user data).
/// `pub(super)`: the audited unsafe file's INV-MM-14 edges hand out
/// references/snapshots of it to the locked allocator paths.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct BlockMeta {
    /// Block size order (2^order * PAGE_SIZE); pub(super): written by
    /// the audited unsafe file's INV-MM-14 fill edge.
    pub(super) order: u8,
    /// Whether the block is free
    free: u8,
    /// Previous index (index in metadata array, u32::MAX means null)
    prev: u32,
    /// Next index (index in metadata array, u32::MAX means null)
    next: u32,
}

impl BlockMeta {
    const fn new() -> Self {
        Self {
            order: 0,
            free: 0,
            prev: 0,
            next: 0,
        }
    }
}

/// Metadata array wrapper (uses UnsafeCell for interior mutability).
/// `pub(super)`/named-field visibility: the audited unsafe file
/// (`crate::mm::edges`, INV-MM-14 family) reads the cell for the
/// Send/Sync commitments and the raw block edges.
pub(super) struct MetaArray {
    pub(super) data: UnsafeCell<[BlockMeta; MAX_PAGES]>,
}

// (MetaArray Send/Sync commitments moved to crate::mm::edges with the
// INV-MM-14 family — same SAFETY contract.)

impl MetaArray {
    const fn new() -> Self {
        Self {
            data: UnsafeCell::new([const { BlockMeta::new() }; MAX_PAGES]),
        }
    }

    /// Get metadata reference (idx bounds-checked here; the raw cell
    /// read is the audited edge's INV-MM-14 arm).
    fn get(&self, idx: usize) -> &BlockMeta {
        assert!(idx < MAX_PAGES, "buddy allocator: metadata index {} out of range (MAX_PAGES={})", idx, MAX_PAGES);
        super::edges::buddy_meta_get(self, idx)
    }

    /// Get mutable metadata reference
    fn get_mut(&self, idx: usize) -> &mut BlockMeta {
        assert!(idx < MAX_PAGES, "buddy allocator: metadata index {} out of range (MAX_PAGES={})", idx, MAX_PAGES);
        super::edges::buddy_meta_get_mut(self, idx)
    }
}

pub struct BuddyAllocator {
    /// Magic number (for corruption detection)
    magic: AtomicUsize,
    /// Heap start address (user data area)
    heap_start: AtomicUsize,
    /// Heap end address
    heap_end: AtomicUsize,
    /// Free block lists (one list per order, stores page indices)
    free_lists: [AtomicUsize; MAX_ORDER + 1],
    /// Whether initialized
    initialized: AtomicUsize,
    /// Metadata area (stores metadata for each page)
    meta: MetaArray,
    /// Per-page free bitmap (INV-HEAP-3): bit (page_idx % 64) of word
    /// (page_idx / 64). Maintained by the same locked paths that used to
    /// fill the per-page `BlockMeta.free` bytes; word-strided so an
    /// order-scale fill costs 2^order/64 word RMWs instead of 2^order
    /// per-page `get_mut` iterations under the irqsave lock.
    free_bits: [AtomicU64; FREE_BITMAP_WORDS],
    /// Pages whose free bit is set: kept by `fill_free_bits` as the bits
    /// it set minus the bits it cleared, so it always equals the
    /// bitmap's population count (the zone's nr_free_pages) and the free
    /// bytes are one load instead of a count over the bitmap.
    free_pages: AtomicUsize,
    /// Lock for buddy operations
    lock: Spinlock<()>,
}

// (BuddyAllocator Send/Sync commitments moved to crate::mm::edges with
// the INV-MM-14 family — same SAFETY contract.)

impl BuddyAllocator {
    /// R13-6: current heap virtual range (for allocation-validity checks).
    pub fn heap_bounds(&self) -> (usize, usize) {
        (self.heap_start.load(Ordering::Acquire), self.heap_end.load(Ordering::Acquire))
    }

    /// oh-crash 98th (SPINLOCK-STUCK holder hunt): map an arbitrary
    /// kernel-heap address to its containing DIRECT BUDDY allocation
    /// (the >1KB kmalloc path — Task structs, large fs/ipc objects).
    /// small_alloc::object_span names slab objects; this names the rest
    /// of the heap. Returns `(block_base, order, meta_free)` on a live
    /// allocated page, None outside the window / on a FREE block (a lock
    /// address inside a free block is itself strong evidence — the
    /// owning object was freed with the lock still referenced).
    /// Read-only over BlockMeta WITHOUT the buddy lock: fields are
    /// plain u8/u32 loads, worst case a torn value — acceptable for a
    /// forensic print (same rationale as small_alloc::object_span).
    pub fn buddy_block_span(&self, addr: usize) -> Option<(usize, u32, u8)> {
        let heap_start = self.heap_start.load(Ordering::Acquire);
        let heap_end = self.heap_end.load(Ordering::Acquire);
        if heap_start == 0 || addr < heap_start || addr >= heap_end {
            return None;
        }
        let idx = (addr - heap_start) / PAGE_SIZE;
        if idx >= MAX_PAGES {
            return None;
        }
        // INV-MM-14 snapshot arm (audited edge): read-only diagnostic
        // Copy of the metadata array; idx bounds-checked above.
        let m = super::edges::buddy_meta_snapshot(&self.meta, idx);
        if m.free != 0 {
            return None; // free block: no containing allocation
        }
        let order = (m.order as u32).min(MAX_ORDER as u32);
        let block = idx & !((1usize << order) - 1);
        Some((heap_start + block * PAGE_SIZE, order, m.free))
    }

    pub const fn new() -> Self {
        Self {
            magic: AtomicUsize::new(0xDEADBEEF),
            heap_start: AtomicUsize::new(0),
            heap_end: AtomicUsize::new(0),
            free_lists: [const { AtomicUsize::new(0) }; MAX_ORDER + 1],
            initialized: AtomicUsize::new(0),
            meta: MetaArray::new(),
            free_bits: [const { AtomicU64::new(0) }; FREE_BITMAP_WORDS],
            free_pages: AtomicUsize::new(0),
            lock: Spinlock::new(()),
        }
    }

    /// Check if magic number is valid
    fn check_magic(&self) -> bool {
        self.magic.load(Ordering::Acquire) == 0xDEADBEEF
    }

    /// Initialize the allocator
    ///
    /// Uses hardcoded addresses for early boot compatibility.
    /// The actual layout is tracked in mm::layout module for other components.
    pub fn init(&self) {
        self.init_sized(HEAP_SIZE);
    }

    /// Initialize the allocator with a heap window CLAMPED to the
    /// discovered memory map (the -m 512M panic family: `HEAP_SIZE` is the
    /// config NOMINAL size; on machines with less RAM the window must
    /// shrink or the buddy hands out addresses past the last DRAM page).
    ///
    /// Unlike the old single-block seeding (`heap_size_to_order` rounds UP
    /// to a power of two, poking the last block past the window), the
    /// window is seeded with the largest whole blocks that fit — the same
    /// discipline as zone init. `size` is capped at `HEAP_SIZE` (the
    /// metadata array bound).
    pub fn init_sized(&self, size: usize) {
        self.init_sized_at(HEAP_START, size);
    }

    /// init_sized with an explicit heap window base (linear-map VA).
    ///
    /// The small-RAM relocation (the -m 1G family) can move the heap off
    /// the compile-time KERNEL_HEAP_PHYS window when the discovered memory
    /// map has no usable region containing it; the effective base then
    /// travels with the size from the early boot block (lib.rs
    /// HEAP_BASE_EFF). Everything downstream reads heap_start/heap_end
    /// through the atomics, so no other consumer changes.
    pub fn init_sized_at(&self, base_va: usize, size: usize) {
        if self.initialized.load(Ordering::Acquire) != 0 {
            return;
        }

        if self.initialized.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            let size = size.min(HEAP_SIZE);
            // Set magic number
            self.magic.store(0xDEADBEEF, Ordering::Release);
            self.heap_start.store(base_va, Ordering::Release);
            self.heap_end.store(base_va + size, Ordering::Release);
            heap_watermarks_set(size);

            // Initialize all free lists to empty
            for i in 0..=MAX_ORDER {
                self.free_lists[i].store(EMPTY_LIST, Ordering::Release);
            }

            if size == 0 {
                return; // no heap window on this machine — allocations fail
            }

            // Seed: repeatedly add the largest order that is index-aligned
            // and fits in the remaining pages. Page 0 == HEAP_START.
            let mut remaining = size / PAGE_SIZE;
            let mut idx = 0usize;
            while remaining > 0 {
                let mut order = 0usize;
                for o in (0..=MAX_ORDER).rev() {
                    let block = 1usize << o;
                    if idx % block == 0 && remaining >= block {
                        order = o;
                        break;
                    }
                }
                self.init_block(idx, order, false);
                self.add_to_free_list(idx, order);
                idx += 1usize << order;
                remaining -= 1usize << order;
            }
        }
    }

    /// Read the per-page free bit (INV-HEAP-3). Exact for every page of
    /// the heap window. Callers either hold the allocator lock or tolerate
    /// a torn watermark (same discipline as the lock-free census).
    fn page_is_free(&self, page_idx: usize) -> bool {
        debug_assert!(page_idx < MAX_PAGES);
        (self.free_bits[page_idx / 64].load(Ordering::Relaxed) >> (page_idx % 64)) & 1 == 1
    }

    /// Set/clear the free bits of `npages` pages starting at `page_idx`
    /// (INV-HEAP-3). Word-strided masked RMW: whole words take the
    /// full-mask fast path, at most two partial edge words per call.
    /// Order-18 (whole-heap) fill = 4096 word ops. Each RMW adds the
    /// bits it changed to `free_pages` (a block's stale interior marks
    /// make `npages` an over-count), once per call.
    fn fill_free_bits(&self, page_idx: usize, npages: usize, free: bool) {
        if npages == 0 {
            return;
        }
        assert!(
            page_idx + npages <= MAX_PAGES,
            "buddy fill_free_bits out of range ({}+{} > MAX_PAGES={})",
            page_idx,
            npages,
            MAX_PAGES
        );
        let last = page_idx + npages; // exclusive
        let mut w = page_idx / 64;
        let end_word = (last + 63) / 64;
        let mut changed: isize = 0;
        while w < end_word {
            let base = w * 64;
            let lo = if page_idx > base { page_idx - base } else { 0 };
            let hi = (last - base).min(64);
            let mask: u64 = if hi - lo == 64 {
                !0u64
            } else {
                ((1u64 << (hi - lo)) - 1) << lo
            };
            if free {
                let old = self.free_bits[w].fetch_or(mask, Ordering::Relaxed);
                changed += (mask & !old).count_ones() as isize;
            } else {
                let old = self.free_bits[w].fetch_and(!mask, Ordering::Relaxed);
                changed -= (mask & old).count_ones() as isize;
            }
            w += 1;
        }
        if changed != 0 {
            // A negative delta wraps: the sum of the deltas is the count.
            let _ = self.free_pages.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                Some(n.wrapping_add(changed as usize))
            });
        }
    }

    /// Free pages of the heap (exact: see `free_pages`).
    #[inline]
    pub fn free_pages(&self) -> usize {
        self.free_pages.load(Ordering::Relaxed)
    }

    /// Fill the INTERIOR pages' `order` bytes for a block (leader is
    /// written by the caller). Tight raw-pointer byte loop, no per-page
    /// bounds call — this replaces the per-page `get_mut` interior marking
    /// that made order-scale add/remove the ww-v2 wedge grind. The order
    /// bytes keep the R9-14 ORDER_MISMATCH arm and report fidelity for
    /// aliased interior frees; the load-bearing free bit is the bitmap.
    fn fill_interior_order(&self, page_idx: usize, order: usize) {
        if order == 0 {
            return;
        }
        let last = page_idx + (1usize << order); // exclusive
        assert!(
            last <= MAX_PAGES,
            "buddy fill_interior_order out of range ({}+2^{} > MAX_PAGES={})",
            page_idx,
            order,
            MAX_PAGES
        );
        // INV-MM-14 fill arm (audited edge): indices bounds-checked
        // above; callers hold the allocator lock (or are the
        // single-threaded init_sized seeder); only the `order` byte of
        // each BlockMeta is written.
        super::edges::buddy_meta_fill_orders(&self.meta, page_idx + 1, last, order as u8);
    }

    /// Initialize block metadata
    fn init_block(&self, page_idx: usize, order: usize, free: bool) {
        let meta = self.meta.get_mut(page_idx);
        meta.order = order as u8;
        meta.free = if free { 1 } else { 0 };
        meta.prev = 0;
        meta.next = 0;
        // R17-A2: keep EVERY page of the block consistent — the split path
        // calls init_block(.., false) on the retained half; stale interior
        // marks let the R9-14 tripwire swallow legitimate frees (leak →
        // alloc failures under fork pressure: create/P2b/rename flakiness).
        // R17-A3 (session 5): the marking itself is now the bitmap + tight
        // order fill (see INV-HEAP-3) — same coverage, 2^order/64 words
        // plus a call-free byte loop instead of 2^order `get_mut` calls.
        self.fill_interior_order(page_idx, order);
        self.fill_free_bits(page_idx, 1usize << order, free);
    }

    /// Add block to free list
    fn add_to_free_list(&self, page_idx: usize, order: usize) {
        // Boundary check
        if order > MAX_ORDER {
            return;  // Cannot handle blocks exceeding maximum order
        }

        {
            let meta = self.meta.get_mut(page_idx);
            meta.order = order as u8;
            meta.free = 1;
        }
        // R17-A: mark EVERY page of the block free — interior pages kept
        // stale free=0 after merges/splits, letting second frees pass
        // silently (heap analog of the zone OnFreelist bug). R17-A3: the
        // mark is the word-strided bitmap + tight order fill (INV-HEAP-3),
        // not the per-page `get_mut` loop that ground order-scale adds.
        self.fill_interior_order(page_idx, order);
        self.fill_free_bits(page_idx, 1usize << order, true);

        // Get current free list head
        let list_head = self.free_lists[order].load(Ordering::Acquire);

        // Insert block at list head
        if list_head != EMPTY_LIST && list_head < MAX_PAGES {
            self.meta.get_mut(list_head).prev = page_idx as u32;
        }
        {
            let meta = self.meta.get_mut(page_idx);
            meta.next = if list_head == EMPTY_LIST { u32::MAX } else { list_head as u32 };
            meta.prev = u32::MAX;  // u32::MAX means null
        }

        // Update list head
        self.free_lists[order].store(page_idx, Ordering::Release);
    }

    /// Remove block from free list
    fn remove_from_free_list(&self, page_idx: usize, order: usize) {
        // Boundary check
        if order > MAX_ORDER {
            return;  // Cannot handle blocks exceeding maximum order
        }

        // R17-A: clear the free mark on EVERY page of the block
        // (R17-A3: via the bitmap — INV-HEAP-3).
        {
            let meta = self.meta.get_mut(page_idx);
            meta.free = 0;
        }
        self.fill_free_bits(page_idx, 1usize << order, false);

        let prev_idx = self.meta.get(page_idx).prev as usize;
        let next_idx = self.meta.get(page_idx).next as usize;

        if prev_idx != u32::MAX as usize && prev_idx < MAX_PAGES {
            self.meta.get_mut(prev_idx).next = next_idx as u32;
        } else {
            // This is the list head, update global list head
            let new_head = if next_idx == u32::MAX as usize { EMPTY_LIST } else { next_idx };
            self.free_lists[order].store(new_head, Ordering::Release);
        }

        if next_idx != u32::MAX as usize && next_idx < MAX_PAGES {
            self.meta.get_mut(next_idx).prev = prev_idx as u32;
        }

        self.meta.get_mut(page_idx).free = 0;
    }

    /// Calculate order for heap size (O(1) bit manipulation)
    fn heap_size_to_order(&self, size: usize) -> usize {
        if size <= PAGE_SIZE {
            return 0;
        }
        let pages = (size + PAGE_SIZE - 1) / PAGE_SIZE;
        let order = (usize::BITS - (pages - 1).leading_zeros()) as usize;
        if order > MAX_ORDER { MAX_ORDER } else { order }
    }

    /// Convert size to order (O(1) bit manipulation)
    ///
    /// R75 (GNOME scribbles): the old clamp `order > MAX_ORDER → MAX_ORDER`
    /// made every allocation larger than the largest buddy block
    /// (PAGE_SIZE << MAX_ORDER, 16 MB) come back as a MAX_ORDER block — a
    /// 64 MB Vec growth received 16 MB and then overwrote the following
    /// 48 MB of kernel heap (the R57 pick-state garbage / R46 phantoms /
    /// R74 slotless-TP / PREEMPT-UNDERFLOW family all match that
    /// fingerprint). Callers must never receive a block smaller than the
    /// requested layout: `alloc` rejects oversized requests with null
    /// (the GlobalAlloc failure contract) so the damage stays a loud,
    /// scoped ENOMEM kill instead of silent corruption.
    fn size_to_order(&self, size: usize) -> usize {
        if size <= PAGE_SIZE {
            return 0;
        }
        let pages = (size + PAGE_SIZE - 1) / PAGE_SIZE;
        (usize::BITS - (pages - 1).leading_zeros()) as usize
    }

    /// Get buddy page index for a block
    fn get_buddy_idx(&self, page_idx: usize, order: usize) -> usize {
        let block_size_pages = 1usize << order;  // Number of pages in block
        page_idx ^ block_size_pages
    }

    /// Convert page index to address (uses stored heap_start)
    fn page_idx_to_addr(&self, page_idx: usize) -> usize {
        let heap_start = self.heap_start.load(Ordering::Acquire);
        heap_start + page_idx * PAGE_SIZE
    }

    /// Convert address to page index (uses stored heap_start)
    /// Returns None if the address is outside the heap range
    fn addr_to_page_idx_checked(&self, addr: usize) -> Option<usize> {
        let heap_start = self.heap_start.load(Ordering::Acquire);
        let heap_end = self.heap_end.load(Ordering::Acquire);
        if addr < heap_start || addr >= heap_end {
            return None;
        }
        let idx = (addr - heap_start) / PAGE_SIZE;
        if idx >= MAX_PAGES {
            return None;
        }
        Some(idx)
    }

    /// Allocate memory
    fn alloc_blocks(&self, order: usize) -> *mut u8 {
        // Search starting from specified order
        for mut current_order in order..=MAX_ORDER {
            // childhang IN-USE guard: re-read the head after retiring a
            // colliding block so the same order keeps serving clean ones.
            loop {
            let list_head = self.free_lists[current_order].load(Ordering::Acquire);

            if list_head != EMPTY_LIST && list_head < MAX_PAGES {
                // IN-USE guard (alloc arm): a block whose pages are still
                // marked handed-out must never be given a second owner.
                // The colliding block is retired from its free list (a
                // bounded, LOUD leak) and the handoff named; the search
                // continues with the next block of this order.
                let block_pages = 1usize << current_order;
                if guard_range_in_use(list_head, block_pages) {
                    self.remove_from_free_list(list_head, current_order);
                    guard_note_collide(
                        self.page_idx_to_addr(list_head),
                        list_head,
                        block_pages,
                        current_order,
                    );
                    continue;
                }
                // Found free block
                self.remove_from_free_list(list_head, current_order);

                // Split block if needed
                let mut page_idx = list_head;
                while current_order > order {
                    let block_size_pages = 1usize << current_order;
                    let buddy_idx = page_idx + (block_size_pages / 2);

                    // Safety check: buddy must be within valid range
                    if buddy_idx >= MAX_PAGES {
                        break;
                    }

                    // Publish the buddy half at the smaller order.
                    // add_to_free_list performs the FULL marking (leader
                    // meta, interior order bytes, free bitmap) — the old
                    // init_block(.., true) in front of it repeated that
                    // marking byte-for-byte, and the retained half's
                    // init_block(.., false) re-marked 2^(co-1) pages that
                    // the NEXT iteration's add_to_free_list (split-off
                    // suffixes) and the loop's final init_block (kept
                    // prefix) fully rewrote anyway. The split loop runs
                    // under the heap irqsave lock, so the transient stale
                    // larger-order marks on the retained half are
                    // unobservable (session-5 follow-up: both dead-write
                    // fills folded out).
                    self.add_to_free_list(buddy_idx, current_order - 1);
                    current_order -= 1;
                }

                // Ensure final block is marked as allocated
                self.init_block(page_idx, order, false);
                // IN-USE guard (alloc arm): publish the handoff.
                guard_range_set(page_idx, 1usize << order);
                NET_PAGES[order].fetch_add(1usize << order, Ordering::Relaxed);

                let addr = self.page_idx_to_addr(page_idx);
                // R18-1 (alloc-side handoff probe): if this page is already
                // marked as a LIVE Task page and this allocation is NOT the
                // Task allocator itself, the page just received its SECOND
                // owner — the long-hunted first handoff, named at the
                // moment it happens. ra identifies the taker.
                // R34/R43: never print here (BUDDY lock held; console would
                // nest UART under BUDDY — the A-form wedge ingredient).
                // R69: the ownership bitmap is actually populated now
                // (task_page_mark from alloc_task_slot — before R69 the
                // probe read a table nobody wrote and never fired), so the
                // event is also recorded with a caller backtrace for the
                // deferred audit printer in hunt mode (module deleted).
                if !crate::sched::sched::IN_TASK_ALLOC.load(core::sync::atomic::Ordering::Acquire)
                    && crate::sched::sched::task_page_is_owned(addr as *const u8)
                {
                    crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE); // R18-1 double-handoff
                }
                return addr as *mut u8;
            }
            // This order is exhausted (empty list) — try the next order.
            break;
            }
        }

        // Not enough memory
        core::ptr::null_mut()
    }

    /// Free memory (the merge loop). The body is safe: metadata access
    /// goes through the bounds-checked MetaArray::get and the free-list
    /// ops are safe methods — this was signed only by declaration
    /// granularity.
    fn free_blocks(&self, ptr: *mut u8, order: usize) {
        let addr = ptr as usize;
        let mut page_idx = match self.addr_to_page_idx_checked(addr) {
            Some(idx) => idx,
            None => return,
        };
        // R9-14: double-free tripwire. The buddy previously accepted any
        // free unconditionally — one double free anywhere put a LIVE page
        // on a free list and the next two allocations shared it (the
        // "linked Task page wiped by a zeroing allocation" corruption).
        // Refuse the free and report instead of corrupting the heap.
        // R17-A3: the free arm consults the per-page bitmap (exact for
        // aliased interior pages too), the order arm the `order` byte
        // (leaders exact, interiors filled by fill_interior_order).
        // IN-USE guard (free arm): every page of the block must be marked
        // handed-out. A clear bit = a double free or a foreign free (the
        // caller is freeing memory it was never given at this range) —
        // refuse before the tripwire check and leave the pages untouched.
        {
            let block_pages = 1usize << order;
            if !guard_range_in_use(page_idx, block_pages) {
                guard_note_refuse(addr, block_pages, order);
                return;
            }
            guard_range_clear(page_idx, block_pages);
        }
        {
            let meta = self.meta.get(page_idx);
            if self.page_is_free(page_idx) || meta.order != order as u8 {
                // R43: taint-only (SBI ecall under the heap lock was an
                // A-form wedge ingredient — see the R18-1 note above).
                crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE); // R9-14 double-free/hoard
                // R17-A3: kind follows the bitmap (the authoritative free
                // state), not the leader-only `free` byte.
                let kind = if self.page_is_free(page_idx) { FR_DOUBLE_FREE } else { FR_ORDER_MISMATCH };
                refused_free_note(kind, addr, order, meta.order, meta.free);
                return;
            }
        }
        let mut current_order = order;
        NET_PAGES[order].fetch_sub(1usize << order, Ordering::Relaxed);

        loop {
            // Merge ceiling (page-buddy parity): stop coalescing AT the
            // maximum order. The old `> MAX_ORDER` guard let two
            // MAX_ORDER buddies merge first and only then registered the
            // oversized block at MAX_ORDER — the buddy half's free bits
            // were cleared by remove_from_free_list but its pages were on
            // no list: 2^MAX_ORDER pages orphaned per event, invisible to
            // both the allocator and the census. Unreachable with the
            // shipped config (BUDDY_MAX_ORDER=20 covers the whole heap),
            // but latent for any smaller max order.
            if current_order >= MAX_ORDER {
                // At the ceiling already: add directly to MAX_ORDER list.
                self.add_to_free_list(page_idx, MAX_ORDER);
                break;
            }

            let buddy_idx = self.get_buddy_idx(page_idx, current_order);

            // Check if buddy is in valid range
            if buddy_idx >= MAX_PAGES {
                // Buddy out of range, cannot merge
                self.add_to_free_list(page_idx, current_order);
                break;
            }

            // Check if buddy is free and size matches
            let buddy_meta = self.meta.get(buddy_idx);
            if buddy_meta.free == 0 || buddy_meta.order != current_order as u8 {
                // Buddy not free or size doesn't match, cannot merge
                self.add_to_free_list(page_idx, current_order);
                break;
            }

            // Buddy is free, remove from list
            self.remove_from_free_list(buddy_idx, current_order);

            // Merge: select smaller index as base address
            if page_idx > buddy_idx {
                page_idx = buddy_idx;
            }

            current_order += 1;
        }
    }
}

impl BuddyAllocator {
    // The GlobalAlloc trait seam for BuddyAllocator lives in the
    // subsystem's audited unsafe file (crate::mm::edges, INV-MM-15);
    // these are the safe inherent twins the trait delegates to. The
    // logic is byte-identical to the former trait bodies.

    /// Safe inherent twin of `GlobalAlloc::alloc` (INV-MM-15).
    pub fn alloc(&self, layout: Layout) -> *mut u8 {
        // DFX memwatch: own s0, captured unconditionally at the top of the
        // body. s0 is callee-saved so the value stays valid for the whole
        // body even across helper calls; the actual frame walk runs just
        // before the note call (see below). -O0 riscv64 frames keep
        // s0 = frame TOP: [s0-8] = own saved ra, [s0-0x10] = caller's s0,
        // so walking from s0 yields [ra-into-__rust_alloc, callers...].
        let mw_s0: u64 = crate::debug::backtrace::current_frame_pointer();

        // Opportunistic reclamation of time-deferred frees (see
        // mm/deferred_free.rs): one relaxed load on the fast path; the
        // same allocation churn that fills the pool drains it.
        crate::mm::deferred_free::drain_if_due();

        // Check magic number and initialization state
        if self.magic.load(Ordering::Acquire) != 0xDEADBEEF
            || self.initialized.load(Ordering::Acquire) == 0
            || self.heap_start.load(Ordering::Acquire) == 0 {
            return core::ptr::null_mut();
        }

        let size = layout.size();
        let align = layout.align();

        let order = self.size_to_order(size.max(align));

        // R75: requests larger than the biggest buddy block must FAIL, not
        // come back as an undersized MAX_ORDER block (see size_to_order).
        if order > MAX_ORDER {
            if size > 4 * 1024 * 1024 {
                crate::pr_err!(
                    "bigalloc: REJECTED size={:#x} (> max block {:#x})",
                    size,
                    PAGE_SIZE << MAX_ORDER
                );
            }
            return core::ptr::null_mut();
        }

        // Small-object packing layer (alloc-crash r12-16): layouts that
        // fit a <=1 KiB class are served from packed slab pages — one
        // buddy page holds dozens of objects instead of one. Falls
        // through to the plain buddy path if the layer cannot serve
        // (uninitialized heap, out of pages).
        if size <= crate::mm::small_alloc::SMALL_MAX
            && align <= crate::mm::small_alloc::SMALL_MAX
        {
            let p = crate::mm::small_alloc::alloc(size, align);
            if !p.is_null() {
                trace_kmalloc_at(
                    mw_s0,
                    p as u64,
                    size,
                    crate::mm::small_alloc::effective_size(size, align),
                );
                return p;
            }
        }

        let _guard = self.lock.lock_irqsave();
        // rux:allocwatch (retired dfx=allocwatch): cross-CPU holder stamp (see debug/allocwatch.rs).
        // The GlobalAlloc main path — RawVec finish_grow lands here for
        // sizes above the small_alloc classes.
        let _aw = crate::debug::allocwatch::guard(
            crate::debug::allocwatch::SITE_BUDDY,
            0,
        );
        let ptr = self.alloc_blocks(order);
        if ptr.is_null() && size > 4 * 1024 * 1024 {
            crate::pr_err!("bigalloc: FAILED size={:#x}", size);
        }
        drop(_guard);
        // kmem:kmalloc — the buddy-served tail of the same event: one
        // record per allocation through the GlobalAlloc chokepoint, with
        // bytes_alloc the true serving size (the buddy block).
        if !ptr.is_null() {
            trace_kmalloc_at(mw_s0, ptr as u64, size, PAGE_SIZE << order);
        }
        if !ptr.is_null() && crate::debug::memwatch::armed() {
            let mut mw_frames: [u64; crate::debug::memwatch::SITE_FRAMES] =
                [0; crate::debug::memwatch::SITE_FRAMES];
            // f[0] = own saved ra (== the ra at entry, before any helper
            // could clobber the register), f[1..] = the s0 chain above.
            // s0 is callee-saved, so the walk stays valid even here, after
            // alloc_blocks().
            crate::mm::edges::walk_fp_chain(mw_s0, &mut mw_frames);
            crate::debug::memwatch::note_alloc(
                ptr,
                self.heap_start.load(Ordering::Relaxed),
                size,
                &mw_frames,
            );
        }
        ptr
    }

    /// Safe inherent twin of `GlobalAlloc::realloc` (INV-MM-15). DFX
    /// memwatch leak hunt: explicit realloc (instead of the default trait
    /// method) so the frame-pointer chain can be walked past the whole
    /// raw_vec/alloc growth machinery into the allocating kernel code.
    /// This is how the GNOME-oom leak was run to ground (the
    /// "129..256-byte buffer reallocated ~4.6x/s" signature was BTreeMap
    /// node growth in timer add_timer_wakeup). At -O0 the chain is: this
    /// method <- __rust_realloc <- realloc_nonnull <- grow_impl <-
    /// Allocator::grow <- finish_grow <- grow_amortized <- do_reserve <-
    /// reserve <- append_elements <- THE KERNEL CODE, so 12 frames are
    /// captured.
    pub fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // DFX memwatch leak hunt (see the method-level comment above for
        // the chain shape). The walk is gated: disabled = zero added work
        // on the realloc hot path; enabled = 12-frame pointer chase per
        // realloc.
        let mut mw_frames: [u64; crate::debug::memwatch::SITE_FRAMES] =
            [0; crate::debug::memwatch::SITE_FRAMES];
        if crate::debug::memwatch::armed() {
            let mut fp: u64 = crate::debug::backtrace::current_frame_pointer();
            // f[0] = return address out of this method (into __rust_realloc);
            // f[1..] ascend the caller chain through the growth machinery.
            crate::mm::edges::walk_fp_chain(fp, &mut mw_frames);
            crate::debug::memwatch::note_realloc(new_size, &mw_frames);
        }

        // Default GlobalAlloc::realloc behavior.
        let new_layout = match Layout::from_size_align(new_size, layout.align()) {
            Ok(l) => l,
            Err(_) => return core::ptr::null_mut(),
        };
        let new_ptr = self.alloc(new_layout);
        if new_ptr.is_null() {
            return core::ptr::null_mut();
        }
        let copy_len = layout.size().min(new_size);
        // INV-MM-14 realloc arm (audited edge): both blocks are live
        // owned heap memory for copy_len bytes.
        super::edges::heap_block_copy(ptr, new_ptr, copy_len);
        self.dealloc(ptr, layout);
        new_ptr
    }

    /// Safe inherent twin of `GlobalAlloc::dealloc` (INV-MM-15).
    pub fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if self.initialized.load(Ordering::Acquire) == 0 {
            return;
        }
        // LANE PROBE (ubu-dbg wild-jump hunt): a heap free whose block
        // INTERSECTS any live task's kernel stack is the wrongful-free
        // producer of the CPU1 idle-jump family (the freed block is
        // re-handed by the buddy, the next kstack alloc zeroes it — the
        // all-zero restored context — or the new tenant's writes land in
        // the live frame). Stack-sized frees are rare; the task walk
        // only runs on those. Prints only on the anomaly.
        if layout.size() >= 65536 {
            let addr = ptr as usize;
            let end = addr + layout.size();
            let mut hit: Option<(u32, usize, usize)> = None;
            crate::sched::sched::for_each_task(|t| {
                if hit.is_some() {
                    return;
                }
                let bottom = t.kernel_stack_bottom();
                if bottom == 0 {
                    return;
                }
                let top = bottom + crate::process::task::KERNEL_STACK_SIZE;
                if addr < top && end > bottom {
                    hit = Some((t.pid() as u32, bottom, top));
                }
            });
            if let Some((pid, bottom, top)) = hit {
                let mut frames = [0u64; 8];
                let s0 = crate::debug::backtrace::current_frame_pointer();
                crate::mm::edges::walk_fp_chain(s0, &mut frames);
                crate::println!(
                    "KSTACK-COLLIDE-FREE va={:#x} sz={:#x} stack=[{:#x},{:#x}) pid={} f0={:#x} f1={:#x} f2={:#x}",
                    addr, layout.size(), bottom, top, pid,
                    frames[0], frames[1], frames[2],
                );
            }
        }
        // kmem:kfree — one event per free, at entry, before the
        // deferred-free interception decides where the block goes (the
        // reference fires kfree at kfree() entry, whatever the backend
        // does with it afterwards). armed() first: the disabled path on
        // this, the kernel's hottest function pair, is one branch.
        trace_kfree_at(ptr as u64);

        // Teardown-race guard (mm/deferred_free.rs): frees of the
        // registered size class (the MmStruct ArcInner block) are held
        // back briefly so unaccounted &MmStruct borrowers (procfs
        // generators) preempted mid-syscall resume against coherent
        // post-teardown memory instead of heap-reused garbage (the
        // #GP-in-btree-navigate family). NOTE: this impl is the live
        // #[global_allocator] (GLOBAL_ALLOCATOR: BuddyAllocator) — the
        // interception must live HERE, not in CombinedAllocator.
        if crate::mm::deferred_free::try_defer(ptr, &layout) {
            return;
        }

        self.dealloc_untracked(ptr, layout);
    }
}

/// kmem:kmalloc record from the GlobalAlloc boundary. `s0` is the
/// caller's own frame pointer captured at entry (callee-saved — the
/// same discipline memwatch uses); the call_site is the first frame
/// above the __rust_alloc plumbing. Disarmed = two relaxed loads and a
/// branch, the tracepoint contract.
#[inline]
fn trace_kmalloc_at(s0: u64, ptr: u64, bytes_req: usize, bytes_alloc: usize) {
    if !crate::trace::EVENT_KMALLOC.armed() {
        return;
    }
    let mut frames = [0u64; 8];
    // s0 is GlobalAlloc::alloc's own fp (captured at entry,
    // callee-saved); the walk reads only kernel frames — the audited
    // edge's INV-MM-2 diag arm.
    crate::mm::edges::walk_fp_chain(s0, &mut frames);
    crate::trace::trace_kmalloc(
        crate::trace::alloc_call_site(&frames),
        ptr,
        bytes_req as u64,
        bytes_alloc as u64,
        0xcc0, // GFP_KERNEL — Rux's allocator takes no gfp mask
        -1,    // NUMA_NO_NODE
        false, // __GFP_ACCOUNT not set
    );
}

/// kmem:kfree record from the GlobalAlloc boundary, same origin
/// discipline as the alloc twin.
#[inline]
fn trace_kfree_at(ptr: u64) {
    if !crate::trace::EVENT_KFREE.armed() {
        return;
    }
    let s0 = crate::debug::backtrace::current_frame_pointer();
    let mut frames = [0u64; 8];
    // s0 is current_frame_pointer() read in THIS frame, the dealloc twin
    // of the alloc capture — the audited edge's INV-MM-2 diag arm.
    crate::mm::edges::walk_fp_chain(s0, &mut frames);
    crate::trace::trace_kfree(crate::trace::alloc_call_site(&frames), ptr);
}

/// Free through the live global allocator, bypassing the deferred-free
/// interception (drainer entry point, mm/deferred_free.rs).
pub fn dealloc_untracked_pub(ptr: *mut u8, layout: Layout) {
    GLOBAL_ALLOCATOR.dealloc_untracked(ptr, layout);
}

impl BuddyAllocator {
    /// Raw order-0 page for the small-object packing layer (mm/
    /// small_alloc.rs): same accounting and locking as the GlobalAlloc
    /// path (NET_PAGES, tripwires) but no memwatch note and no
    /// size-to-order walk. Callers must NOT hold the buddy lock; the
    /// small-alloc class lock MAY be held (class -> buddy order only).
    pub fn alloc_page_raw(&self) -> *mut u8 {
        if self.magic.load(Ordering::Acquire) != 0xDEADBEEF
            || self.initialized.load(Ordering::Acquire) == 0
        {
            return core::ptr::null_mut();
        }
        let _guard = self.lock.lock_irqsave();
        // rux:allocwatch (retired dfx=allocwatch): cross-CPU holder stamp (see debug/allocwatch.rs).
        // Runs NESTED under the small_alloc class lock (class -> buddy
        // order) — a stamp pair names the whole frozen chain.
        let _aw = crate::debug::allocwatch::guard(
            crate::debug::allocwatch::SITE_BUDDY,
            0,
        );
        let ptr = self.alloc_blocks(0);
        drop(_guard);
        ptr
    }

    /// Raw order-0 free, the matching twin of alloc_page_raw.
    pub fn free_page_raw(&self, ptr: *mut u8) {
        if self.initialized.load(Ordering::Acquire) == 0 {
            return;
        }
        let addr = ptr as usize;
        let heap_start = self.heap_start.load(Ordering::Acquire);
        let heap_end = self.heap_end.load(Ordering::Acquire);
        if addr < heap_start || addr >= heap_end {
            refused_free_note(FR_OUT_OF_WINDOW, addr, 0, 0, 0);
            return;
        }
        let _guard = self.lock.lock_irqsave();
        // rux:allocwatch (retired dfx=allocwatch): cross-CPU holder stamp (see debug/allocwatch.rs).
        let _aw = crate::debug::allocwatch::guard(
            crate::debug::allocwatch::SITE_BUDDY,
            0,
        );
        self.free_blocks(ptr, 0);
        drop(_guard);
    }
}

impl BuddyAllocator {
    /// The real buddy free path, unintercepted — the deferred-free
    /// drainer (mm/deferred_free.rs) calls this so a held-back entry can
    /// never be re-deferred.
    fn dealloc_untracked(&self, ptr: *mut u8, layout: Layout) {
        // Small-object packing layer FIRST (alloc-crash r12-16): slab-page
        // objects free through their page's freelist, never the buddy —
        // and this must run before the R69 task-page probe, whose
        // page-granular ownership bitmap would refuse frees of non-task
        // objects sharing a (now packed) slab page with a live Task.
        if crate::mm::small_alloc::free(ptr as usize) {
            return;
        }

        // R17-B withdrawn from the refuse path: the bitmap index aliases
        // for pages outside the heap's 8192-page window (stacks, page
        // tables), refusing legitimate frees and bleeding the machine to
        // the crashes seen in the r17 gate. The bitmap itself proved the
        // free side clean (never fired while corruption reproduced), so
        // the guard bought nothing; mark/unmark kept for the alloc-side
        // hunt next round.

        let size = layout.size();
        let align = layout.align();

        let ptr_addr = ptr as usize;
        let heap_start = self.heap_start.load(Ordering::Acquire);
        let heap_end = self.heap_end.load(Ordering::Acquire);

        let order = self.size_to_order(size.max(align));

        if ptr_addr < heap_start || ptr_addr >= heap_end {
            // Outside both of the allocator's regions: a block the page
            // allocator gave goes back to it (mm/page_block.rs).
            if crate::mm::page_block::free(ptr, order) {
                trace_kfree_at(ptr as u64);
                return;
            }
            crate::debug::memwatch::DEALLOC_OUTSIDE.fetch_add(1, Ordering::Relaxed);
            refused_free_note(FR_OUT_OF_WINDOW, ptr_addr, order, 0, 0);
            return;
        }

        // Check if order exceeds MAX_ORDER
        if order > MAX_ORDER {
            crate::debug::memwatch::DEALLOC_BIGORDER.fetch_add(1, Ordering::Relaxed);
            refused_free_note(FR_ORDER_TOO_BIG, ptr_addr, order, 0, 0);
            return;
        }

        // R21-3: block-alignment validation — a free of an interior or
        // offset pointer (off-by-slack / partial-unwind bugs) used to
        // pass the leader-only tripwire after R17-A2 made interior pages
        // carry consistent metadata, splicing bogus blocks into the
        // doubly-linked freelist.
        if self.addr_to_page_idx_checked(ptr as usize).map(|idx| idx % (1usize << order) != 0).unwrap_or(true) {
            crate::debug::memwatch::DEALLOC_MISALIGNED.fetch_add(1, Ordering::Relaxed);
            refused_free_note(FR_UNALIGNED, ptr_addr, order, 0, 0);
            return;
        }

        let _guard = self.lock.lock_irqsave();
        // rux:allocwatch (retired dfx=allocwatch): cross-CPU holder stamp (see debug/allocwatch.rs).
        let _aw = crate::debug::allocwatch::guard(
            crate::debug::allocwatch::SITE_BUDDY,
            0,
        );
        self.free_blocks(ptr, order);
        drop(_guard);
        crate::debug::memwatch::note_free(
            ptr,
            self.heap_start.load(Ordering::Relaxed),
            size,
        );
    }
}

/// Global allocator (Buddy System)
/// Note: This is the only allocator instance, used for kernel heap allocation and #[global_allocator]
pub static GLOBAL_ALLOCATOR: BuddyAllocator = BuddyAllocator::new();

/// rux:allocwatch (retired dfx=allocwatch) probe: main buddy lock word state at sample time;
/// see debug/allocwatch.rs (STUCK detection).
pub fn audit_lock_held() -> bool {
    GLOBAL_ALLOCATOR.lock.is_locked()
}


/// Compatibility alias
pub use GLOBAL_ALLOCATOR as HEAP_ALLOCATOR;

/// The actual #[global_allocator]: small (<=4KB, <=8-aligned) allocations
/// pack into slab pages (16-byte header + 8-multiple object grids); larger
/// or stricter layouts go to the page-granular buddy. Previously the raw
/// buddy served everything and a 9-byte Box pinned a whole 4KB page —
/// small-object-heavy workloads (LTP inode02/ftest family) exhausted the
/// 128MB kernel heap in tens of seconds.
#[global_allocator]
pub static GLOBAL_COMBINED: CombinedAllocator = CombinedAllocator;

pub fn init_heap() {
    GLOBAL_ALLOCATOR.init();
}

/// init_heap with a RAM-clamped window size (see BuddyAllocator::init_sized;
/// the -m 512M panic family). The early boot block computes the effective
/// size from the discovered memory map.
pub fn init_heap_sized(size: usize) {
    GLOBAL_ALLOCATOR.init_sized(size);
}

/// init_heap_sized with the effective window base (the small-RAM
/// relocation — see BuddyAllocator::init_sized_at).
pub fn init_heap_sized_at(base_va: usize, size: usize) {
    GLOBAL_ALLOCATOR.init_sized_at(base_va, size);
}

/// Buddy allocator statistics
#[derive(Debug, Clone, Copy, Default)]
pub struct BuddyStats {
    /// Heap start address
    pub heap_start: usize,
    /// Heap end address
    pub heap_end: usize,
    /// Heap total size (bytes)
    pub heap_size: usize,
    /// Used size (bytes)
    pub used_bytes: usize,
    /// Free size (bytes)
    pub free_bytes: usize,
    /// Number of free blocks per order
    pub free_blocks: [usize; MAX_ORDER + 1],
    /// Total allocation count
    pub alloc_count: usize,
    /// Total free count
    pub free_count: usize,
}

/// LOCK-FREE rough heap census for the alloc-failure (ALLOCTHROW) print.
///
/// `buddy_stats()` takes the allocator irqsave lock, which is exactly
/// what the OOM-moment print must not rely on (the failure can arrive
/// with the caller holding unrelated locks; a wedged print would lose
/// the panic). This walks the free lists through the atomics only and
/// tolerates concurrent mutation: bounds-check every index, cap the
/// per-order walk, and let a torn read terminate the chain. The numbers
/// are a watermark, not an audit.
///
/// Returns (heap_size, free_bytes, blocks_at_order_0..=BUDDY_MAX_ORDER
/// truncated to u32 counts) — kept as a plain tuple to avoid any
/// formatting on the hot path.
pub fn buddy_free_census_lockfree() -> (usize, usize, [u32; MAX_ORDER + 1]) {
    let mut blocks = [0u32; MAX_ORDER + 1];
    if HEAP_ALLOCATOR.initialized.load(Ordering::Acquire) == 0 {
        return (0, 0, blocks);
    }
    let start = HEAP_ALLOCATOR.heap_start.load(Ordering::Acquire);
    let end = HEAP_ALLOCATOR.heap_end.load(Ordering::Acquire);
    let heap_size = end.saturating_sub(start);
    let mut free_pages = 0usize;
    for order in 0..=MAX_ORDER {
        let mut page_idx = HEAP_ALLOCATOR.free_lists[order].load(Ordering::Acquire);
        let mut hops = 0usize;
        while page_idx != EMPTY_LIST && page_idx < MAX_PAGES && hops < MAX_PAGES {
            blocks[order] = blocks[order].saturating_add(1);
            free_pages += 1usize << order;
            let next = HEAP_ALLOCATOR.meta.get(page_idx).next as usize;
            if next == u32::MAX as usize || next >= MAX_PAGES {
                break;
            }
            page_idx = next;
            hops += 1;
        }
    }
    (heap_size, free_pages * PAGE_SIZE, blocks)
}

/// Get Buddy allocator statistics
pub fn buddy_stats() -> BuddyStats {    let mut stats = BuddyStats::default();

    if HEAP_ALLOCATOR.initialized.load(Ordering::Acquire) == 0 {
        return stats;
    }

    let _guard = HEAP_ALLOCATOR.lock.lock_irqsave();

    stats.heap_start = HEAP_ALLOCATOR.heap_start.load(Ordering::Acquire);
    stats.heap_end = HEAP_ALLOCATOR.heap_end.load(Ordering::Acquire);
    stats.heap_size = stats.heap_end - stats.heap_start;

    // Count free blocks per order
    let mut total_free_pages = 0usize;
    for order in 0..=MAX_ORDER {
        let mut count = 0usize;
        let mut page_idx = HEAP_ALLOCATOR.free_lists[order].load(Ordering::Acquire);

        while page_idx != EMPTY_LIST && page_idx < MAX_PAGES {
            count += 1;
            total_free_pages += 1usize << order;
            let next = HEAP_ALLOCATOR.meta.get(page_idx).next as usize;
            if next == u32::MAX as usize || next >= MAX_PAGES {
                break;
            }
            page_idx = next;
        }
        stats.free_blocks[order] = count;
    }

    stats.free_bytes = total_free_pages * PAGE_SIZE;
    stats.used_bytes = stats.heap_size - stats.free_bytes;

    stats
}

// ============================================================================
// Meta shadow audit (rux:metawatch (retired dfx=metawatch), wildwrite-hunt line session 13)
//
// The unified-engine hypothesis says the wild writer's second downstream
// face is buddy-meta corruption (the ww-v2 order-18 grind: an impossible
// coalescing scale with only ~229 MB in use). The gdb watchpoint chain
// can only cover kernel STATIC victims; the buddy metadata (free-list
// links, per-page free bitmap) is megabytes of heap-adjacent BSS and
// cannot be watchpointed. This audit derives a shadow free bitmap from
// the free lists and cross-checks the linkage invariants:
//   - free_lists[order] heads are EMPTY_LIST or a valid, 2^order-aligned
//     page index whose leader meta says (order, free=1)     (INV-HEAP-1/2)
//   - prev/next links mirror each other along each list
//   - the derived per-page free set equals `free_bits` exactly
//     (INV-HEAP-3), with no page listed twice.
//
// Pass 1 runs LOCK-FREE from the timer cadence (racy per-field reads are
// tolerated, same discipline as buddy_free_census_lockfree), so it can
// observe transient mid-mutation states; any dirty pass 1 is re-audited
// UNDER the heap irqsave lock before being reported — only a persistent
// mismatch is corruption. Callers never print on pass-1 evidence alone.
// ============================================================================

/// One shadow-audit mismatch. `kind` classifies it; `idx`/`prev`/`next`
/// carry the offending block's leader meta, `word`/`bits`/`derived` the
/// offending free_bits word and the audit-derived shadow value for the
/// bitmap kinds.
#[derive(Clone, Copy, PartialEq)]
pub struct MetaFinding {
    pub kind: MetaFindKind,
    pub order: usize,
    pub idx: usize,
    pub prev: u32,
    pub next: u32,
    pub word: usize,
    pub bits: u64,
    pub derived: u64,
}

/// The audit's empty finding (const constructor for stack buffers).
pub const EMPTY_FINDING: MetaFinding = MetaFinding {
    kind: MetaFindKind::LinkOob,
    order: 0,
    idx: 0,
    prev: 0,
    next: 0,
    word: 0,
    bits: 0,
    derived: 0,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MetaFindKind {
    /// A list head or next-link escaped [0, MAX_PAGES), or a block's
    /// span ran past the end of the page array.
    LinkOob,
    /// Listed block's leader order byte disagrees with the list order.
    OrderMismatch,
    /// Listed block's leader free byte is not 1.
    FreeByteClear,
    /// Listed block leader is not 2^order-aligned.
    Unaligned,
    /// prev link does not mirror the walk position.
    PrevBroken,
    /// free_bits has set bits where the lists say nothing is free.
    BitmapSetUnlisted,
    /// A listed free block's span has clear bits in free_bits.
    BitmapClearListed,
    /// The same page is reachable from two list positions.
    DoubleListed,
    /// Walk exceeded the page-count budget (list cycle / mega-list).
    HopOverflow,
}

/// Scratch shadow bitmap for the audit, plus the single-CPU claim that
/// makes it safe: pass 1 and its under-lock confirmation run inside one
/// claim, so the scratch is never shared by two concurrent audits.
static META_AUDIT_BUSY: AtomicU64 = AtomicU64::new(0);

/// MetaArray-style interior-mutable scratch (see MetaArray's SAFETY
/// comments): only touched by `meta_audit_inner`, which every caller
/// reaches while holding the META_AUDIT_BUSY claim. `pub(super)` +
/// named field: the audited unsafe file's INV-MM-14 audit edge reads
/// the cell.
pub(super) struct AuditScratch {
    pub(super) data: UnsafeCell<[u64; FREE_BITMAP_WORDS]>,
}

// (AuditScratch Send/Sync commitments moved to crate::mm::edges with the
// INV-MM-14 family — same SAFETY contract.)

pub(super) static META_AUDIT_SCRATCH: AuditScratch = AuditScratch {
    data: UnsafeCell::new([0; FREE_BITMAP_WORDS]),
};

fn record(
    findings: &mut [MetaFinding],
    total: &mut usize,
    f: MetaFinding,
) {
    if *total < findings.len() {
        findings[*total] = f;
    }
    *total = (*total).saturating_add(1);
}

/// The audit walk itself. Caller provides exclusivity over the scratch
/// (the META_AUDIT_BUSY claim) — see buddy_meta_shadow_scan.
///
/// SAFETY-of-use note: reads `meta` fields without the allocator lock
/// (census precedent — aligned u8/u32 field loads; a torn combination
/// surfaces as a transient pass-1 finding that the under-lock pass
/// clears). Returns the TOTAL number of findings; at most
/// `findings.len()` are stored.
fn meta_audit_inner(findings: &mut [MetaFinding]) -> usize {
    let mut total = 0usize;
    // INV-MM-14 audit arm (audited edge): the caller holds the
    // META_AUDIT_BUSY claim (single audit at a time across CPUs); the
    // borrow lives only inside this function.
    let scratch = super::edges::buddy_audit_scratch_mut();
    for w in scratch.iter_mut() {
        *w = 0;
    }

    let mut hop_budget = MAX_PAGES + MAX_ORDER + 1;
    'orders: for order in 0..=MAX_ORDER {
        let npages = 1usize << order;
        let mut idx = HEAP_ALLOCATOR.free_lists[order].load(Ordering::Acquire);
        let mut prev_link = u32::MAX as usize; // head's prev must be null
        loop {
            if idx == EMPTY_LIST {
                break;
            }
            if idx >= MAX_PAGES || idx + npages > MAX_PAGES {
                record(
                    findings,
                    &mut total,
                    MetaFinding {
                        kind: MetaFindKind::LinkOob,
                        order,
                        idx,
                        prev: 0,
                        next: 0,
                        word: 0,
                        bits: 0,
                        derived: 0,
                    },
                );
                break;
            }
            if hop_budget == 0 {
                record(
                    findings,
                    &mut total,
                    MetaFinding {
                        kind: MetaFindKind::HopOverflow,
                        order,
                        idx,
                        prev: 0,
                        next: 0,
                        word: 0,
                        bits: 0,
                        derived: 0,
                    },
                );
                break 'orders;
            }
            hop_budget -= 1;

            // Racy leader-meta snapshot (tolerated; see function doc).
            let m = HEAP_ALLOCATOR.meta.get(idx);
            let (m_order, m_free, m_prev, m_next) = (m.order, m.free, m.prev, m.next);

            if m_order as usize != order {
                record(
                    findings,
                    &mut total,
                    MetaFinding {
                        kind: MetaFindKind::OrderMismatch,
                        order,
                        idx,
                        prev: m_prev,
                        next: m_next,
                        word: 0,
                        bits: m_order as u64,
                        derived: order as u64,
                    },
                );
            }
            if m_free != 1 {
                record(
                    findings,
                    &mut total,
                    MetaFinding {
                        kind: MetaFindKind::FreeByteClear,
                        order,
                        idx,
                        prev: m_prev,
                        next: m_next,
                        word: 0,
                        bits: m_free as u64,
                        derived: 1,
                    },
                );
            }
            if idx & (npages - 1) != 0 {
                record(
                    findings,
                    &mut total,
                    MetaFinding {
                        kind: MetaFindKind::Unaligned,
                        order,
                        idx,
                        prev: m_prev,
                        next: m_next,
                        word: 0,
                        bits: 0,
                        derived: 0,
                    },
                );
            }
            if m_prev as usize != prev_link {
                record(
                    findings,
                    &mut total,
                    MetaFinding {
                        kind: MetaFindKind::PrevBroken,
                        order,
                        idx,
                        prev: m_prev,
                        next: m_next,
                        word: 0,
                        bits: m_prev as u64,
                        derived: prev_link as u64,
                    },
                );
            }

            // Set the span's shadow bits; overlap = double listing.
            let w0 = idx / 64;
            let w1 = (idx + npages - 1) / 64;
            let mut double = false;
            for w in w0..=w1 {
                let lo = if w == w0 { idx % 64 } else { 0 };
                let hi = if w == w1 { (idx + npages - 1) % 64 } else { 63 };
                let mask = if lo == 0 && hi == 63 {
                    !0u64
                } else {
                    ((1u64 << (hi - lo + 1)) - 1) << lo
                };
                let old = scratch[w];
                if old & mask != 0 {
                    double = true;
                }
                scratch[w] = old | mask;
            }
            if double {
                record(
                    findings,
                    &mut total,
                    MetaFinding {
                        kind: MetaFindKind::DoubleListed,
                        order,
                        idx,
                        prev: m_prev,
                        next: m_next,
                        word: 0,
                        bits: 0,
                        derived: 0,
                    },
                );
            }

            prev_link = idx;
            let next = m_next as usize;
            if next == u32::MAX as usize {
                break;
            }
            idx = next;
        }
    }

    // Cross-check the shadow against the per-page bitmap (INV-HEAP-3).
    for w in 0..FREE_BITMAP_WORDS {
        let d = scratch[w];
        let b = HEAP_ALLOCATOR.free_bits[w].load(Ordering::Relaxed);
        if b & !d != 0 {
            record(
                findings,
                &mut total,
                MetaFinding {
                    kind: MetaFindKind::BitmapSetUnlisted,
                    order: MAX_ORDER + 1,
                    idx: 0,
                    prev: 0,
                    next: 0,
                    word: w,
                    bits: b,
                    derived: d,
                },
            );
        }
        if d & !b != 0 {
            record(
                findings,
                &mut total,
                MetaFinding {
                    kind: MetaFindKind::BitmapClearListed,
                    order: MAX_ORDER + 1,
                    idx: 0,
                    prev: 0,
                    next: 0,
                    word: w,
                    bits: b,
                    derived: d,
                },
            );
        }
    }

    total
}

/// Outcome of one shadow scan: what pass 1 (lock-free) saw and what the
/// under-lock confirmation made of it. `confirmed > 0` is corruption.
#[derive(Clone, Copy)]
pub struct MetaScanOutcome {
    pub lockfree_findings: usize,
    pub confirmed_findings: usize,
}

/// One shadow scan: lock-free pass, then — only if pass 1 was dirty —
/// an under-lock re-audit. Returns None if another CPU's scan is in
/// flight (the claim serializes audits; the next cadence will run).
pub fn buddy_meta_shadow_scan(findings: &mut [MetaFinding]) -> Option<MetaScanOutcome> {
    if HEAP_ALLOCATOR.initialized.load(Ordering::Acquire) == 0 {
        return Some(MetaScanOutcome { lockfree_findings: 0, confirmed_findings: 0 });
    }
    if META_AUDIT_BUSY
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return None;
    }
    let n_free = meta_audit_inner(findings);
    let n_conf = if n_free > 0 {
        // Re-audit under the heap lock, overwriting the findings buffer
        // with the authoritative (persistent) set.
        let _g = HEAP_ALLOCATOR.lock.lock_irqsave();
        meta_audit_inner(findings)
    } else {
        0
    };
    META_AUDIT_BUSY.store(0, Ordering::Release);
    Some(MetaScanOutcome {
        lockfree_findings: n_free,
        confirmed_findings: n_conf,
    })
}

/// Selftest (`metawatch-selftest=1`): under claim + heap lock, clear one
/// free_bits bit of a listed block, expect the audit to flag it, restore,
/// and expect a clean re-audit. Proves the detector end-to-end without
/// leaving damage (all under one irqsave section — no allocator traffic
/// can interleave).
pub fn buddy_meta_selftest() -> bool {
    if HEAP_ALLOCATOR.initialized.load(Ordering::Acquire) == 0 {
        return false;
    }
    if META_AUDIT_BUSY
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    let mut findings = [EMPTY_FINDING; 4];
    let _g = HEAP_ALLOCATOR.lock.lock_irqsave();

    // Pre-audit must be clean.
    if meta_audit_inner(&mut findings) != 0 {
        META_AUDIT_BUSY.store(0, Ordering::Release);
        return false;
    }

    // Find any listed block to corrupt.
    let mut victim: Option<(usize, usize)> = None; // (order, idx)
    for order in 0..=MAX_ORDER {
        let head = HEAP_ALLOCATOR.free_lists[order].load(Ordering::Acquire);
        if head != EMPTY_LIST && head < MAX_PAGES {
            victim = Some((order, head));
            break;
        }
    }
    let (order, idx) = match victim {
        Some(v) => v,
        None => {
            META_AUDIT_BUSY.store(0, Ordering::Release);
            return false;
        }
    };

    let w = idx / 64;
    let mask = 1u64 << (idx % 64);
    let saved = HEAP_ALLOCATOR.free_bits[w].load(Ordering::Relaxed);
    HEAP_ALLOCATOR.free_bits[w].fetch_and(!mask, Ordering::Relaxed);

    let flagged = meta_audit_inner(&mut findings);
    let saw_kind = flagged > 0
        && findings[..flagged.min(findings.len())]
            .iter()
            .any(|f| f.kind == MetaFindKind::BitmapClearListed && f.word == w);

    // Restore and require a clean re-audit.
    HEAP_ALLOCATOR.free_bits[w].fetch_or(mask, Ordering::Relaxed);
    let clean = meta_audit_inner(&mut findings) == 0;

    META_AUDIT_BUSY.store(0, Ordering::Release);
    saw_kind && clean
}

/// Combined allocator - prioritizes Slab for small objects, falls back to Buddy for large objects
///
/// This design can reduce memory fragmentation and improve small object allocation efficiency
pub struct CombinedAllocator;

/// The real (unintercepted) free path: slab-region or buddy-heap by
/// pointer range. `CombinedAllocator`'s dealloc seam (the trait impl in
/// crate::mm::edges) routes here after the deferred-free check
/// declines; the deferred-free drainer calls this directly so
/// re-deferring is impossible. The in-heap route goes through the
/// BuddyAllocator's safe inherent dealloc (INV-MM-15). A pointer in
/// none of the two regions may be a block the page allocator gave
/// (mm/page_block.rs); it goes back there, and any other is ignored.
pub fn dealloc_direct(ptr: *mut u8, layout: Layout) {
    if ptr.is_null() {
        return;
    }

    let ptr_addr = ptr as usize;
    let heap_start = HEAP_ALLOCATOR.heap_start.load(Ordering::Acquire);
    let heap_end = HEAP_ALLOCATOR.heap_end.load(Ordering::Acquire);

    // Slab-region membership uses the TRUE bounds registered by
    // init_slab() (review 4.8) — the old `heap_end + hardcoded 4MB`
    // duplicated the layout and silently diverged whenever the slab
    // region moved or resized.
    let in_slab = crate::mm::slab::slab_region()
        .map(|(s, e)| ptr_addr >= s && ptr_addr < e)
        .unwrap_or(false);

    if in_slab {
        // In Slab area, use kfree
        crate::mm::kfree(ptr);
    } else if ptr_addr >= heap_start && ptr_addr < heap_end {
        // In Buddy heap area
        HEAP_ALLOCATOR.dealloc(ptr, layout);
    } else if crate::mm::page_block::free(
        ptr,
        HEAP_ALLOCATOR.size_to_order(layout.size().max(layout.align())),
    ) {
        trace_kfree_at(ptr as u64);
    }
    // Pointers in other regions are ignored
}

// The CombinedAllocator GlobalAlloc trait seam lives in the subsystem's
// audited unsafe file (crate::mm::edges, INV-MM-15); these are the safe
// free-fn twins the trait delegates to.

// ==================== Kernel-heap watermarks and reclaim ====================
//
// The fast paths above hand memory out until the heap is full. The
// reference keeps its allocators short of that point with watermarks:
// kswapd wakes when free memory drops below the low watermark and
// reclaims until it is back above the high one (so an allocation made
// under a spinlock, which must not reclaim itself, still finds memory);
// an allocation that fails anyway frees what nobody uses and retries
// (__alloc_pages_slowpath -> __alloc_pages_direct_reclaim ->
// try_to_free_pages -> shrink_slab -> super_cache_scan: the dentries and
// inodes nothing references). The kernel heap here gets the same two
// triggers, over the same objects (fs/dentry.rs,
// shrink_unused_dentries; the inode goes with its dentry).
//
// Until 2026-12-12 nothing freed a dentry: every dentry a lookup made
// stayed in its parent's child map for the life of the boot and kept
// its inode in the inode cache. A walk over a large tree grew the heap
// until it was full and the next allocation failed (the stock OH boot:
// init's recursive restorecon walk, about 150k files in, heap free=0K,
// pid 1 killed by the allocation-failure path).

/// Jiffy in which the heap watermark was last checked (0 = never: the
/// first jiffy of the boot is not 0 by the time the heap is up).
static HEAP_WMARK_CHECKED: AtomicU64 = AtomicU64::new(u64::MAX);

/// The heap's watermarks in bytes, indexed by zone::WMARK_*.
static HEAP_WMARK: [AtomicUsize; super::zone::NR_WMARK] =
    [const { AtomicUsize::new(0) }; super::zone::NR_WMARK];

/// Set the heap's watermarks for a heap of `size` bytes
/// (`init_sized`). The reference scales its zone watermarks with the
/// square root of the memory size (min 4 MiB, low 5 MiB, high 6 MiB at
/// 1 GiB) and checks them on every allocation; the heap is checked once
/// a jiffy (heap_watermark_check), so its band is one sixty-fourth of
/// the heap (16 / 20 / 24 MiB at 1 GiB) to ride out a jiffy of
/// allocations between two checks.
fn heap_watermarks_set(size: usize) {
    let min = (size / PAGE_SIZE / 64) * PAGE_SIZE;
    HEAP_WMARK[super::zone::WMARK_MIN].store(min, Ordering::Relaxed);
    HEAP_WMARK[super::zone::WMARK_LOW].store(min + min / 4, Ordering::Relaxed);
    HEAP_WMARK[super::zone::WMARK_HIGH].store(min + min / 2, Ordering::Relaxed);
}

/// The kernel heap's free bytes: the free-page count the allocator
/// keeps with its bitmap (INV-HEAP-3; exact for every page of the
/// window). The zone allocator's nr_free() counterpart, one relaxed
/// load, so every allocation can hold it against a watermark.
/// (NET_PAGES is not it: that counter is a forensic tally and drifts.)
pub fn heap_free_bytes() -> usize {
    if HEAP_ALLOCATOR.initialized.load(Ordering::Acquire) == 0 {
        return 0;
    }
    HEAP_ALLOCATOR.free_pages().saturating_mul(PAGE_SIZE)
}

/// The free pages counted off the bitmap itself, for tests that check
/// `heap_free_bytes` against it.
pub fn heap_free_pages_of_bitmap() -> usize {
    HEAP_ALLOCATOR
        .free_bits
        .iter()
        .fold(0usize, |n, w| n + w.load(Ordering::Relaxed).count_ones() as usize)
}

/// One of the kernel heap's watermarks in bytes
/// (zone::WMARK_MIN / WMARK_LOW / WMARK_HIGH).
pub fn heap_watermark(level: usize) -> usize {
    HEAP_WMARK[level].load(Ordering::Relaxed)
}

/// (unit tests) Set the min watermark in bytes: a test puts the heap in
/// its band whatever its free bytes, and puts the watermark back.
#[cfg(feature = "unit-test")]
pub fn heap_min_watermark_set(bytes: usize) {
    HEAP_WMARK[super::zone::WMARK_MIN].store(bytes, Ordering::Relaxed);
}

/// Whether the kernel heap's free bytes are below one of its
/// watermarks (zone::WMARK_MIN / WMARK_LOW / WMARK_HIGH).
pub fn heap_below_watermark(level: usize) -> bool {
    HEAP_ALLOCATOR.initialized.load(Ordering::Acquire) != 0
        && heap_free_bytes() < HEAP_WMARK[level].load(Ordering::Relaxed)
}

/// kswapd's wake for the kernel heap, at most once a jiffy on the whole
/// machine: the first allocation of a jiffy reads the heap's free bytes
/// (the same wakeup_kswapd the page allocator's fast path does when a
/// zone drops below its low watermark). Everything else is two relaxed
/// loads.
#[inline]
fn heap_watermark_check() {
    let now = crate::drivers::timer::get_jiffies();
    let checked = HEAP_WMARK_CHECKED.load(Ordering::Relaxed);
    if now == checked {
        return;
    }
    if HEAP_WMARK_CHECKED
        .compare_exchange(checked, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    HEAP_WMARK_CHECKS.fetch_add(1, Ordering::Relaxed);
    if heap_below_watermark(super::zone::WMARK_LOW) {
        HEAP_WMARK_WAKES.fetch_add(1, Ordering::Relaxed);
        super::kswapd::wakeup_kswapd(0);
    }
}

/// Dentries one pass sets out to remove.
const HEAP_RECLAIM_WANT: usize = 1024;
/// How long a pass waits for the readers that hold the parks (a path
/// walk preempted mid-claim keeps its park until it runs again).
const HEAP_RECLAIM_DRAIN_NS: u64 = 20_000_000;
/// Reclaim-list entries one pass looks at at most. The list holds what
/// is in use too, at its front what has been in use since the boot, so
/// a pass gets to the unused entries only past them.
const HEAP_RECLAIM_MAX_VISIT: usize = 65536;
/// Rounds a direct reclaim runs while it keeps freeing (the reference's
/// MAX_RECLAIM_RETRIES).
const HEAP_RECLAIM_MAX_ROUNDS: u32 = 16;
/// Rounds one kswapd pass over the heap runs.
const HEAP_BALANCE_MAX_ROUNDS: u32 = 256;
/// Rounds a direct reclaim may run for an allocation of more than one
/// page. Such an allocation needs one free block of its order: pages
/// freed here and there do not make it, and the heap has no compaction,
/// so the pass goes on while rounds remove something and the block has
/// not formed. 256 rounds are at most 256,000 dentries, about 700 MiB.
const HEAP_RECLAIM_HIGH_ORDER_ROUNDS: u32 = 256;
/// Jiffies a task waits for the direct-reclaim gate without seeing the
/// holder free anything before it gives up.
const HEAP_RECLAIM_GATE_WAIT_JIFFIES: u64 = 2 * crate::drivers::timer::HZ;

/// Dentry objects freed by kernel-heap reclaim so far, by kswapd and by
/// direct reclaimers alike: a waiter's progress witness (the reference's
/// should_reclaim_retry reads pgsteal the same way).
pub static HEAP_RECLAIM_FREED: AtomicU64 = AtomicU64::new(0);
/// Direct reclaim passes entered.
pub static HEAP_RECLAIM_PASSES: AtomicU64 = AtomicU64::new(0);
/// Rounds those passes ran.
pub static HEAP_RECLAIM_ROUNDS: AtomicU64 = AtomicU64::new(0);
/// Passes that ended without the allocation.
pub static HEAP_RECLAIM_FAILED: AtomicU64 = AtomicU64::new(0);
/// Tasks that gave up waiting for the gate.
pub static HEAP_RECLAIM_GATE_GIVEUP: AtomicU64 = AtomicU64::new(0);
/// Rounds that removed nothing.
pub static HEAP_RECLAIM_BARREN_ROUNDS: AtomicU64 = AtomicU64::new(0);
/// Heap free bytes read by the once-a-jiffy watermark check.
pub static HEAP_WMARK_CHECKS: AtomicU64 = AtomicU64::new(0);
/// kswapd wakes asked for by that check.
pub static HEAP_WMARK_WAKES: AtomicU64 = AtomicU64::new(0);
/// kswapd passes over the heap (heap_balance), and the rounds they ran.
pub static HEAP_BALANCE_PASSES: AtomicU64 = AtomicU64::new(0);
pub static HEAP_BALANCE_ROUNDS: AtomicU64 = AtomicU64::new(0);

/// The jiffy in which a pass last removed nothing (u64::MAX = never).
/// A heap that sits in its band with nothing to free would otherwise
/// be scanned by every task that allocates there.
static HEAP_RECLAIM_BARREN_JIFFY: AtomicU64 = AtomicU64::new(u64::MAX);

/// Holder's pid of the kernel-heap direct-reclaim gate (0 = free). One
/// direct reclaimer at a time: a second failing task retries its
/// allocation while the holder frees and takes the gate once it is
/// released. It is the holder's pid and not a flag because do_exit
/// clears it by identity (heap_reclaim_gate_exit_release).
static IN_HEAP_RECLAIM: AtomicUsize = AtomicUsize::new(0);

/// do_exit: clear the heap's direct-reclaim gate if the dying task still
/// holds it (a task killed inside the pass never runs the release).
pub fn heap_reclaim_gate_exit_release(pid: u32) {
    let holder = if pid == 0 { usize::MAX } else { pid as usize };
    let _ = IN_HEAP_RECLAIM.compare_exchange(holder, 0, Ordering::AcqRel, Ordering::Acquire);
}

/// One pass over the dentry reclaim list: every dentry nothing holds
/// is removed from its parent until HEAP_RECLAIM_WANT are gone or
/// HEAP_RECLAIM_MAX_VISIT entries were looked at, then the parks are
/// drained so the objects are really freed (each takes its inode unless
/// something else holds the inode). Returns the number of dentries
/// removed: they are on their way out, and a pass that removed some
/// found the cache not empty even when a reader still held the parks at
/// the end of its wait. No allocation on the way: the pass runs to
/// satisfy one.
fn dentry_reclaim_round() -> usize {
    if !crate::fs::dentry::dentry_reclaim_ready() {
        return 0;
    }
    let (shr, shrink) = crate::fs::dentry::dentry_shrinker_ids();
    let gfp = super::page_alloc::gfp_reference_mask(super::zone::GfpFlags::GFP_KERNEL);
    let live_before = crate::fs::dentry::dentry_live_count();
    crate::trace::trace_mm_shrink_slab_start(
        shr,
        shrink,
        0,
        HEAP_RECLAIM_WANT as i64,
        gfp,
        live_before as u64,
        0,
        HEAP_RECLAIM_WANT as u64,
        12,
    );
    let (removed, visited) =
        crate::fs::dentry::shrink_unused_dentries(HEAP_RECLAIM_WANT, HEAP_RECLAIM_MAX_VISIT);
    // A removal whose drain waited for a reader left its object parked.
    crate::fs::dentry::dentry_drain_all(HEAP_RECLAIM_DRAIN_NS);
    let freed = live_before.saturating_sub(crate::fs::dentry::dentry_live_count());
    crate::trace::trace_mm_shrink_slab_end(
        shr,
        0,
        shrink,
        0,
        0,
        freed as i32,
        visited as i64,
    );
    removed
}

/// kswapd's pass over the kernel heap (balance_pgdat's loop for the
/// heap; the shrinker work is shrink_slab's super_cache_scan): free the
/// dentries nothing uses until the heap is back above its high watermark
/// or a round frees nothing. Returns the dentry objects freed.
pub fn heap_balance() -> usize {
    let mut freed = 0usize;
    HEAP_BALANCE_PASSES.fetch_add(1, Ordering::Relaxed);
    for _ in 0..HEAP_BALANCE_MAX_ROUNDS {
        if !heap_below_watermark(super::zone::WMARK_HIGH) {
            break;
        }
        if crate::process::kthread::kthread_should_stop() {
            break;
        }
        HEAP_BALANCE_ROUNDS.fetch_add(1, Ordering::Relaxed);
        let round = dentry_reclaim_round();
        freed += round;
        if round == 0 {
            break;
        }
    }
    if freed > 0 {
        HEAP_RECLAIM_FREED.fetch_add(freed as u64, Ordering::Relaxed);
    }
    freed
}

/// Whether this context may reclaim for its own allocation: task
/// context with no lock held and interrupts on (the pass runs
/// destructors, which neither allocate nor touch a disk), the scheduler
/// up, the reclaim list ready. The reference reclaims for
/// __GFP_DIRECT_RECLAIM allocations only; a dying task stops here too
/// (fatal_signal_pending).
pub(crate) fn heap_reclaim_allowed() -> bool {
    crate::sched::current().is_some()
        && crate::interrupt::preempt::preemptible()
        && crate::arch::cpu::get_interrupts_state()
        && !crate::sched::current_is_dying()
        && crate::fs::dentry::dentry_reclaim_ready()
}

/// Whether the heap is in the band a task that can reclaim does not
/// take from: at or below the min watermark plus `bytes`. The band is
/// what the allocations made under a lock (which cannot reclaim) have
/// to live on; the reference's zone_watermark_fast with mark = min.
#[inline]
pub(crate) fn heap_in_band(bytes: usize) -> bool {
    let min = HEAP_WMARK[super::zone::WMARK_MIN].load(Ordering::Relaxed);
    HEAP_ALLOCATOR.free_pages() * PAGE_SIZE <= min.saturating_add(bytes)
}

/// The allocation after the fast paths: free what nobody uses, retry
/// while that frees something. Same gate shape as the page allocator's
/// slowpath: one direct reclaimer, the others wait while it frees (and
/// give up after a bounded wait), and an allocation made by the holder
/// itself does not reclaim again (PF_MEMALLOC).
///
/// `taken` is what the fast path could take: null when the heap is
/// empty; otherwise memory out of the band when the heap is in it. The
/// pass runs until the heap is out of its band (it may be nothing to
/// do: the heap was never in it) or a round removes nothing.
fn combined_alloc_slow(layout: Layout, taken: *mut u8) -> *mut u8 {
    if !heap_reclaim_allowed() {
        // Under a lock, in an interrupt, or before the reclaim list is
        // up: the band is what such a caller has.
        return taken;
    }
    let pid = crate::process::current_pid();
    let holder = if pid == 0 { usize::MAX } else { pid as usize };
    if IN_HEAP_RECLAIM.load(Ordering::Relaxed) == holder {
        return taken;
    }
    let mut freed_last = HEAP_RECLAIM_FREED.load(Ordering::Relaxed);
    let mut progress_at = crate::drivers::timer::get_jiffies();
    while !IN_HEAP_RECLAIM
        .compare_exchange(0, holder, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        if crate::sched::current_is_dying() {
            return taken;
        }
        // The holder's frees may already cover this allocation.
        if !heap_in_band(layout.size()) {
            let ptr = combined_alloc_fast(layout);
            if !ptr.is_null() {
                return ptr;
            }
        }
        // Reclaim is freeing (the holder publishes each round): keep
        // waiting. No round for a while: the holder is stuck or dying.
        let freed = HEAP_RECLAIM_FREED.load(Ordering::Relaxed);
        if freed != freed_last {
            freed_last = freed;
            progress_at = crate::drivers::timer::get_jiffies();
        } else if crate::drivers::timer::get_jiffies() - progress_at > HEAP_RECLAIM_GATE_WAIT_JIFFIES {
            HEAP_RECLAIM_GATE_GIVEUP.fetch_add(1, Ordering::Relaxed);
            return taken;
        }
        crate::sched::yield_cpu();
    }

    HEAP_RECLAIM_PASSES.fetch_add(1, Ordering::Relaxed);
    let pages = layout.size().div_ceil(PAGE_SIZE).max(1);
    let order = usize::BITS - pages.next_power_of_two().leading_zeros() - 1;
    let max_rounds = if order == 0 { HEAP_RECLAIM_MAX_ROUNDS } else { HEAP_RECLAIM_HIGH_ORDER_ROUNDS };
    let gfp = super::page_alloc::gfp_reference_mask(super::zone::GfpFlags::GFP_KERNEL);
    crate::trace::trace_mm_vmscan_direct_reclaim_begin(order as i32, gfp);
    let mut taken = taken;
    let mut freed = 0usize;
    let mut rounds = 0u32;
    loop {
        if taken.is_null() {
            // Once enough pages are free for this allocation to leave
            // the heap above its band: take them. They are free and not
            // adjacent (a multi-page allocation needs one block): go on
            // freeing.
            if !heap_in_band(layout.size()) {
                let ptr = combined_alloc_fast(layout);
                if !ptr.is_null() {
                    taken = ptr;
                    if !heap_in_band(0) {
                        break;
                    }
                }
            }
        } else if !heap_in_band(0) {
            break;
        }
        if rounds >= max_rounds || crate::sched::current_is_dying() {
            break;
        }
        // One pass that removes nothing per jiffy: the entries a pass
        // finds in use come back at the end of the list, so the next
        // one gets past them.
        if crate::drivers::timer::get_jiffies() == HEAP_RECLAIM_BARREN_JIFFY.load(Ordering::Relaxed)
            && !taken.is_null()
        {
            break;
        }
        let round = dentry_reclaim_round();
        if round == 0 {
            HEAP_RECLAIM_BARREN_ROUNDS.fetch_add(1, Ordering::Relaxed);
            HEAP_RECLAIM_BARREN_JIFFY.store(crate::drivers::timer::get_jiffies(), Ordering::Relaxed);
            break;
        }
        rounds += 1;
        HEAP_RECLAIM_ROUNDS.fetch_add(1, Ordering::Relaxed);
        freed += round;
        // Published as it happens: a task waiting for the gate reads it.
        HEAP_RECLAIM_FREED.fetch_add(round as u64, Ordering::Relaxed);
    }
    // Nothing left to free: the allocation takes what there is.
    let ptr = if taken.is_null() { combined_alloc_fast(layout) } else { taken };
    if ptr.is_null() {
        HEAP_RECLAIM_FAILED.fetch_add(1, Ordering::Relaxed);
    }
    crate::trace::trace_mm_vmscan_direct_reclaim_end(freed as u64);
    IN_HEAP_RECLAIM.store(0, Ordering::Release);
    ptr
}

/// Safe twin of `CombinedAllocator`'s `GlobalAlloc::alloc` (INV-MM-15).
pub(crate) fn combined_alloc(layout: Layout) -> *mut u8 {
    let ptr = combined_alloc_fast(layout);
    if !ptr.is_null() && !heap_in_band(layout.size()) {
        return ptr;
    }
    let mut ptr = ptr;
    // A block (a layout the slab does not take) and no contiguous room
    // left in the heap: the page allocator gives it (mm/page_block.rs),
    // as the reference's kmalloc above the slab's largest object is a
    // page allocation. Before the heap's reclaim: that frees page-sized
    // pieces, which do not join into the block this layout needs.
    if ptr.is_null() && !crate::mm::page_block::slab_first(&layout) {
        ptr = page_block_alloc(layout);
        if !ptr.is_null() {
            return ptr;
        }
    }
    // The fast paths are out of memory, or this allocation came out of
    // the band above the min watermark: direct reclaim puts the heap
    // back above it before the task goes on (the reference's
    // __alloc_pages_slowpath, entered below the mark).
    combined_alloc_slow(layout, ptr)
}

/// A block from the page allocator, in the trace like any other.
fn page_block_alloc(layout: Layout) -> *mut u8 {
    let order = HEAP_ALLOCATOR.size_to_order(layout.size().max(layout.align()));
    let ptr = crate::mm::page_block::alloc(layout, order);
    if !ptr.is_null() {
        trace_kmalloc_at(
            crate::debug::backtrace::current_frame_pointer(),
            ptr as u64,
            layout.size(),
            PAGE_SIZE << order,
        );
    }
    ptr
}

/// `combined_alloc` without the slow path: slab region, then the buddy
/// heap.
fn combined_alloc_fast(layout: Layout) -> *mut u8 {
    let size = layout.size();

    // Opportunistic reclamation of time-deferred frees (see
    // mm/deferred_free.rs): one relaxed load on the fast path; the
    // same allocation churn that fills the pool drains it.
    crate::mm::deferred_free::drain_if_due();
    // Kernel-heap watermark (kswapd's wake), one check a jiffy.
    heap_watermark_check();

    // Small objects (<= 4096 bytes) try Slab allocator. The align <= 8
    // guard is load-bearing: slab objects are at least 8-aligned (16-byte
    // header + 8-multiple object sizes) but NOT 16-aligned in general, so
    // higher alignments must fall through to the buddy, which hands out
    // naturally aligned power-of-two blocks. Routing an align-16 layout
    // through the slab would hand back a misaligned pointer.
    // Without the slab, EVERY small Rust allocation (Box/Arc/String/Vec)
    // pinned a whole 4KB buddy page — a 30K-object workload exhausted the
    // 128MB heap (LTP inode02 ALLOCTHROW storm).
    if crate::mm::page_block::slab_first(&layout)
        && crate::mm::slab::is_slab_initialized()
    {
        let ptr = crate::mm::kmalloc(size);
        if !ptr.is_null() {
            return ptr;
        }
        // Slab allocation failed, fall back to Buddy
    }

    // Large objects or Slab failure uses Buddy allocator (the safe
    // inherent alloc twin — resolution: inherent, not the trait seam).
    HEAP_ALLOCATOR.alloc(layout)
}

/// Safe twin of `CombinedAllocator`'s `GlobalAlloc::dealloc` (INV-MM-15).
pub(crate) fn combined_dealloc(ptr: *mut u8, layout: Layout) {
    if ptr.is_null() {
        return;
    }

    // Teardown-race guard (mm/deferred_free.rs): frees of the
    // registered size class (MmStruct) are held back briefly so
    // unaccounted &MmStruct borrowers (procfs generators) that were
    // preempted mid-syscall resume against coherent post-teardown
    // memory instead of heap-reused garbage (the #GP-in-btree
    // family).
    if crate::mm::deferred_free::try_defer(ptr, &layout) {
        return;
    }

    dealloc_direct(ptr, layout);
}
