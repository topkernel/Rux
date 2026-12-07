//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Heap-leak hunting instrumentation (rux:memwatch (token dfx=memwatch)).
//!
//! Two near-zero-cost layers, both fed from the `#[global_allocator]`:
//!
//! 1. Per-size-class alloc/free counters (always on while memwatch is
//!    enabled) — the DELTA between dumps gives the net growth per power-
//!    of-two size class, which pins the leaked object size.
//! 2. Call-site histogram for the "big object" class (2048 < size <=
//!    4096): the first 4 frame-pointer return addresses are hashed into a
//!    fixed table. Every 2560-byte-ish allocation leaves a count at its
//!    allocation site; the periodic DFX dump prints the hottest entries
//!    with raw PCs for offline addr2line.
//!
//! Output rides the taskdump raw-UART path (no printk, no allocation) so
//! it is safe from the timer softirq context that hosts the periodic dump.

#![forbid(unsafe_code)]

use super::forensics_edges::diag_read_qword;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

use super::taskdump::{taskdump_dec, taskdump_raw_line};

// dfx-migrate: the runtime switch state now lives in the unified
// trace framework — `rux:memwatch` IS the switch (armed via
// trace_event=, tracefs set_event, or the retired rux:memwatch (token dfx=memwatch) boot
// alias). No local static: armed() reads the event directly.

/// Dealloc-refusal diagnostics (buddy_allocator.rs dealloc early-returns).
/// Every refused free permanently leaks the block's pages — a nonzero,
/// growing counter is a direct heap-exhaustion contributor.
pub static DEALLOC_OUTSIDE: AtomicUsize = AtomicUsize::new(0);
pub static DEALLOC_BIGORDER: AtomicUsize = AtomicUsize::new(0);
pub static DEALLOC_MISALIGNED: AtomicUsize = AtomicUsize::new(0);

/// Number of size-class buckets: sizes 1..=2^(NUM_BINS-1), plus overflow.
pub const NUM_BINS: usize = 13; // buckets: 1,2,4,...,4096 (>4096 clamps to last)

pub static ALLOC_BINS: [AtomicUsize; NUM_BINS] =
    [const { AtomicUsize::new(0) }; NUM_BINS];
pub static FREE_BINS: [AtomicUsize; NUM_BINS] =
    [const { AtomicUsize::new(0) }; NUM_BINS];

/// Histogram slots for allocation call sites.
pub const SITE_SLOTS: usize = 192;
/// Frames recorded per site: the raw_vec/alloc growth machinery at -O0 is
/// deeper than the kernel code (realloc: this method <- __rust_realloc <-
/// realloc_nonnull <- grow_impl <- Allocator::grow <- finish_grow <-
/// grow_amortized <- do_reserve <- reserve <- append_elements <- THE
/// KERNEL CODE), so 12 slots are needed before the kernel frame appears.
pub const SITE_FRAMES: usize = 12;

struct Site {
    key: AtomicUsize,
    count: AtomicUsize,
    bucket: AtomicUsize,
    /// First-seen exact byte size at this site (disambiguates within a
    /// power-of-two bucket — 129..256 vs exactly 256 matters).
    size: AtomicUsize,
    frames: [AtomicUsize; SITE_FRAMES],
}

static SITES: [Site; SITE_SLOTS] = [const {
    Site {
        key: AtomicUsize::new(0),
        count: AtomicUsize::new(0),
        bucket: AtomicUsize::new(0),
        size: AtomicUsize::new(0),
        frames: [const { AtomicUsize::new(0) }; SITE_FRAMES],
    }
}; SITE_SLOTS];

/// Bucket index for an allocation size (floor(log2(size)), clamped).
#[inline]
fn bucket(size: usize) -> usize {
    if size <= 1 {
        return 0;
    }
    let log2 = usize::BITS - 1 - size.leading_zeros();
    (log2 as usize).min(NUM_BINS - 1)
}

/// Whether memwatch is armed (cheaper than a Relaxed load? same — but keeps
/// the allocator prologue short and single-sourced).
#[inline]
pub fn armed() -> bool {
    crate::trace::EVENT_MEMWATCH.armed()
}/// Realloc call-site histogram: (new_size bucket, frame chain) -> count.
/// Captured in the allocator's explicit realloc() via an 8-deep frame
/// walk (see buddy_allocator.rs) — deep enough to clear the whole
/// raw_vec/alloc growth machinery and land in the kernel caller.
static RSITES: [Site; 64] = [const {
    Site {
        key: AtomicUsize::new(0),
        count: AtomicUsize::new(0),
        bucket: AtomicUsize::new(0),
        size: AtomicUsize::new(0),
        frames: [const { AtomicUsize::new(0) }; SITE_FRAMES],
    }
}; 64];

/// Ascend the -O0 frame-pointer chain starting at `fp` (s0 of the frame to
/// record first), storing each frame's saved return address into `out`:
/// out[0] = return address of the frame at `fp`, out[1] = its caller's,
/// etc. Stops at the first fp that is not a plausible kernel stack frame
/// (canonical kernel address, 8-aligned, strictly ascending). Only live
/// frames are touched, so validated reads cannot fault.
///
/// MUST be called with the frame at `fp` live on the current call stack
/// (it is: callers pass their own s0 before doing anything else).
/// Is `fp` a frame pointer the walk may dereference? It must point at
/// READABLE kernel memory: the linear map (kernel stacks are heap
/// allocations there) or the kernel image window (boot-time static
/// stacks in .bss).
///
/// The old check (any canonical kernel address, `fp >= 0x8000...`) also
/// accepted the very top of the canonical space — 0xffffffffffffff80 is
/// canonical but sits in the unmapped guard region. A stale slot with
/// that value made the diagnostic walk itself page-fault with no fixup
/// (alloc-crash a1: kernel fault addr=0xffffffffffffff78, rip inside
/// walk_fp_chain, from the alloc_page_table memwatch hook).
/// Bounded linear-map predicate for DFX diagnostic walkers: the direct
/// map only covers DISCOVERED RAM (e820 descriptors, config fallback
/// before parsing). The architectural `is_linear_mapping` window is
/// 1<<46 (64 TB) on x86_64 / KERN_VIRT_SIZE on riscv64 — every byte
/// above phys_end inside that window is UNMAPPED, and a stale or
/// scribbled frame pointer landing there passed the old range-only
/// gate and page-faulted the diagnostic walk itself. The speed lane
/// double-confirmed the shape on OH: rux:memwatch (token dfx=memwatch) panicked with
/// "Fatal exception in interrupt" at t=7.9s — the allocator hook runs
/// from softirq, and the fault arrives with IRQ context set. Shared
/// by memwatch's fp walk and taskdump's kernel-stack word walks so
/// every DFX reader agrees on what is actually dereferenceable.
pub fn kernel_va_readable(va: usize) -> bool {
    #[cfg(feature = "x86_64")]
    {
        // kernel image window first (static .bss boot stacks live here)
        if (0xffff_ffff_8000_0000..0xffff_ffff_8200_0000).contains(&va) {
            return true;
        }
        let po = crate::arch::x86_64::mm::PAGE_OFFSET;
        if va >= po {
            let phys = va - po;
            return phys < crate::mm::page_desc::max_pfn() * 4096;
        }
        false
    }
    #[cfg(feature = "riscv64")]
    {
        // The kernel image is linked inside the linear region on
        // riscv64 (PAGE_OFFSET + phys), so the RAM-bounded leg covers
        // both the image and the direct map — nothing above phys_end.
        let po = crate::arch::mm::PAGE_OFFSET;
        if va >= po {
            let phys = va.wrapping_sub(po);
            return phys < crate::mm::page_desc::max_pfn() * 4096;
        }
        false
    }
    #[cfg(not(any(feature = "x86_64", feature = "riscv64")))]
    {
        let _ = va;
        false
    }
}

#[cfg(any(feature = "x86_64", feature = "riscv64"))]
pub fn plausible_fp(fp: u64) -> bool {
    kernel_va_readable(fp as usize)
}

#[cfg(feature = "aarch64")]
pub fn plausible_fp(fp: u64) -> bool {
    // aarch64: kernel stacks live in the TTBR1 half (linear map, vmemmap
    // or the image); both sit above 0xffff_8000_0000_0000.
    fp >= 0xffff_8000_0000_0000
        && crate::arch::mm::is_linear_mapping(fp as usize)
}

// The frame-pointer walk family (INV-FOR-7): the per-arch raw bodies
// (plausibility-gated volatile frame-word reads) live in the audited
// unsafe file (forensics_edges::walk_fp_chain_raw). Layout notes:
// riscv64 stores s0 at the TOP of the frame (saved ra at [fp-8], saved
// s0 at [fp-0x10]); SysV x86_64 stores the saved rbp AT [rbp] with the
// return address at [rbp+8] (running the riscv64 layout on x86_64
// dereferenced the frame's LOCAL VARIABLES — locals that happened to
// hold kernel pointers passed the plausibility gate, so nearly every
// allocation interned a UNIQUE garbage chain, exhausting PSITE_SLOTS
// within the first minutes of a boot and dropping every real call site
// from the MEMPSITES attribution; observed live on the pt4 audit boot);
// aarch64 AAPCS64 stores the saved x29 (caller fp) at [fp] and lr at
// [fp+8] — the x86_64 walk shape.
#[inline(never)]
pub fn walk_fp_chain(fp: u64, out: &mut [u64]) {
    walk_fp_chain_raw(fp, out)
}
/// x86_64 twin. The riscv64 walk above reads the RISC-V frame layout
/// (s0 at the TOP of the frame: saved ra at [fp-8], saved s0 at
/// [fp-0x10]); SysV x86_64 stores the saved rbp AT [rbp] with the return
/// address at [rbp+8]. Running the riscv64 layout on x86_64 dereferenced
/// the frame's LOCAL VARIABLES — locals that happened to hold kernel
/// pointers passed the plausibility gate, so nearly every allocation
/// interned a UNIQUE garbage chain, exhausting PSITE_SLOTS within the
/// first minutes of a boot and dropping every real call site from the
/// MEMPSITES attribution (observed live on the pt4 audit boot: f2 slots
/// full of ASCII data like 0x49657069505d737d, top net=198 against
/// 442k page frees).
fn chain_key(bucket: usize, frames: &[u64; SITE_FRAMES]) -> usize {
    // keep 0 as the "empty slot" sentinel
    let mut key = bucket.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    for (i, &f) in frames.iter().enumerate() {
        key ^= (sanitized_ra(f) as usize).rotate_left((i as u32) * 13 + 3);
    }
    key
}

/// Kernel-image return-address window for chain keying (x86_64).
///
/// The fp walk stores the ra of every frame UNCHECKED — only the frame
/// pointer chain is validated (plausible_fp). The LAST ra of a chain
/// routinely reads the entry frame's saved junk (interrupt entry, syscall
/// entry, or simply the frame above the last real one), and that junk
/// VALUE varies call to call at the same site: pt6's dump showed one
/// caller (the anon-demand-fault family) interned as FOUR distinct psite
/// slots whose f1..f7 were byte-identical and only f8 differed
/// (0x00000011f63d4e2e / 0x00000023901eae73 / ...). At 64 slots this
/// fragmentation saturated the psite table with boot-time chains, so the
/// runtime allocators (the fake-OOM drainer among them) never got a slot
/// and MEMPSITES showed nothing for them. Keying on the sanitized chain
/// (non-kernel-text ras -> 0) makes a site's key stable across calls.
#[cfg(feature = "x86_64")]
fn sanitized_ra(ra: u64) -> u64 {
    if (0xffff_ffff_8000_0000..0xffff_ffff_8200_0000).contains(&ra) {
        ra
    } else {
        0
    }
}

/// riscv64: no sanitizer yet (kernel text lives inside the linear map, so
/// the x86_64 image-window test does not transfer). The audit boots that
/// need this are x86_64; keep the riscv64 twin's keying unchanged.
#[cfg(feature = "riscv64")]
fn sanitized_ra(ra: u64) -> u64 {
    ra
}

/// aarch64: kernel text lives in the image window (not the linear map),
/// so the x86_64-style image-window test transfers directly.
#[cfg(feature = "aarch64")]
fn sanitized_ra(ra: u64) -> u64 {
    if (0xffff_ffff_8000_0000..0xffff_ffff_8200_0000).contains(&ra) {
        ra
    } else {
        0
    }
}

/// Record one realloc observation. `frames[0]` is the return address out
/// of GlobalAlloc::realloc (into __rust_realloc); deeper entries climb
/// the growth machinery into the kernel caller.
pub fn note_realloc(new_size: usize, frames: &[u64; SITE_FRAMES]) {
    if !armed() {
        return;
    }
    let b = bucket(new_size);
    let key = chain_key(b, frames);
    let s = &RSITES[key % 64];
    if s.key.load(Ordering::Relaxed) == key {
        s.count.fetch_add(1, Ordering::Relaxed);
    } else if s.key.load(Ordering::Relaxed) == 0 {
        if s.key
            .compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            s.bucket.store(b, Ordering::Relaxed);
            s.size.store(new_size, Ordering::Relaxed);
            for i in 0..SITE_FRAMES {
                s.frames[i].store(frames[i] as usize, Ordering::Relaxed);
            }
            s.count.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Record one successful alloc observation. `frames[0]` is the caller's
/// return address captured from `ra` in the allocator prologue (before
/// any helper call can clobber it); `frames[1..]` come from the s0 chain.
/// `ptr`/`heap_start` feed the page->site table so the matching free can
/// be attributed back to THIS site (live counting).
pub fn note_alloc(ptr: *mut u8, heap_start: usize, size: usize, frames: &[u64; SITE_FRAMES]) {
    if !armed() {
        return;
    }
    let b = bucket(size);
    ALLOC_BINS[b].fetch_add(1, Ordering::Relaxed);

    // alloc-crash r12-16: ring of the most recent BIG allocations. The
    // live-site table saturates its 250 slots within the first minutes of
    // an OH boot, so the >2KB class (b12, everything clamped) can hold
    // hundreds of MB invisibly — net=2631 live objects at the a3 death
    // while livebins showed 14. The ring is append-only and never
    // saturates: the last 32 allocations > 64KB are always nameable.
    if size > 65536 {
        let pos = BIG_RING_POS.fetch_add(1, Ordering::Relaxed) % 32;
        BIG_RING[pos].size.store(size, Ordering::Relaxed);
        BIG_RING[pos].ptr.store(ptr as usize, Ordering::Relaxed);
        BIG_RING[pos].pid.store(crate::sched::get_current_pid() as usize, Ordering::Relaxed);
        for i in 0..4.min(frames.len()) {
            BIG_RING[pos].frames[i].store(frames[i] as usize, Ordering::Relaxed);
        }
    }

    if b >= 7 {
        let key = chain_key(b, frames);
        let s = &SITES[key % SITE_SLOTS];
        if s.key.load(Ordering::Relaxed) == key {
            s.count.fetch_add(1, Ordering::Relaxed);
        } else if s.key.load(Ordering::Relaxed) == 0 {
            // claim the empty slot; a lost race only mis-files a count
            if s.key
                .compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                s.bucket.store(b, Ordering::Relaxed);
                s.size.store(size, Ordering::Relaxed);
                for i in 0..SITE_FRAMES {
                    s.frames[i].store(frames[i] as usize, Ordering::Relaxed);
                }
                s.count.fetch_add(1, Ordering::Relaxed);
            }
        }
        // else: hash collision — count is dropped (diagnostic only)
    }

    // Live accounting: mark every heap page of this block with the site id
    // so the later free() of the block decrements the RIGHT site. Hunt-v3:
    // threshold lowered from b>=7 to b>=3. The buddy heap is PAGE-granular
    // (a 9-byte Box<[u8]> pins a whole 4096B block), so SMALL-object leaks
    // dominate real heap growth — the per-exec exe_path leak was a b3
    // (8..15-byte) site invisible under the old >=128B tracking. b0..b2
    // (1..4-byte) churn stays excluded to keep the 250-slot table from
    // saturating at boot (see LIVE_SLOTS comment).
    if b >= 3 {
        let sid = live_intern(b, size, frames);
        if sid != 0 {
            LIVE_SITES[sid - 1].allocs.fetch_add(1, Ordering::Relaxed);
            LIVE_BINS[b].fetch_add(1, Ordering::Relaxed);
            mark_pages(ptr as usize, heap_start, size, sid, true);
        }
    }
}

/// Live count per size class (tracked b>=7 blocks only).
pub static LIVE_BINS: [AtomicUsize; NUM_BINS] =
    [const { AtomicUsize::new(0) }; NUM_BINS];

// ---------------------------------------------------------------------------
// Big-allocation ring (alloc-crash r12-16): the last 32 allocations
// larger than 64 KiB, with the first 4 frame-chain entries. See the
// note_alloc comment for why the live-site table alone cannot see them.
// ---------------------------------------------------------------------------
pub struct BigRingSlot {
    pub size: AtomicUsize,
    pub ptr: AtomicUsize,
    pub pid: AtomicUsize,
    pub frames: [AtomicUsize; 4],
}
pub static BIG_RING: [BigRingSlot; 32] = [const {
    BigRingSlot {
        size: AtomicUsize::new(0),
        ptr: AtomicUsize::new(0),
        pid: AtomicUsize::new(0),
        frames: [const { AtomicUsize::new(0) }; 4],
    }
}; 32];
static BIG_RING_POS: AtomicUsize = AtomicUsize::new(0);

// ---------------------------------------------------------------------------
// Live-object accounting (page -> site-id table)
//
// The histograms above count EVENTS, which cannot distinguish a 5246x/s
// alloc/free churn site from a 4.6x/s never-freed leak. Here every heap
// page carries the id of the site that allocated its block; on free the
// site's live counter drops. The dump then prints `live=` per site —
// a monotonic `live` growth IS the leak, regardless of churn.
// ---------------------------------------------------------------------------

/// Heap pages tracked by the page->site live table. Sized for the FULL
/// kernel heap window (Kernel.toml kernel_heap_size=1024 → 1 GiB / 4 KiB
/// = 262144 pages); the early-boot image mapping covers KERNEL_SIZE=64MB
/// and .bss ends well under it, so the 256 KiB static array boots fine.
/// out-of-range indices are simply not tracked.
///
/// alloc-crash r12-16: with the old 128MB table (32768 pages) every
/// allocation landing past the 128MB mark interned a site and bumped
/// allocs while its free could never be attributed back (PAGE_SITE had
/// no entry) — the MEMLIVE dump showed the entire late boot as
/// "leaking" and the table was useless exactly when the heap fills.
pub const TRACKED_PAGES: usize = 262144;
pub static PAGE_SITE: [AtomicU8; TRACKED_PAGES] = [const { AtomicU8::new(0) }; TRACKED_PAGES];

/// Extended per-site live counters. Index+1 is the site id stored in
/// PAGE_SITE (0 = untracked). LIVE_SLOTS <= 255.
///
/// Only classes >= 128B are interned: tiny-class churn interns thousands
/// of distinct chains within seconds and saturates the table before the
/// leak class ever gets a slot (observed: live table frozen at boot-time
/// entries while b8 leaked unnoticed).
pub const LIVE_SLOTS: usize = 250;
pub struct LiveSite {
    pub key: AtomicUsize,
    pub allocs: AtomicUsize,
    pub frees: AtomicUsize,
    pub size: AtomicUsize,
    pub bucket: AtomicUsize,
    pub frames: [AtomicUsize; SITE_FRAMES],
}
pub static LIVE_SITES: [LiveSite; LIVE_SLOTS] = [const {
    LiveSite {
        key: AtomicUsize::new(0),
        allocs: AtomicUsize::new(0),
        frees: AtomicUsize::new(0),
        size: AtomicUsize::new(0),
        bucket: AtomicUsize::new(0),
        frames: [const { AtomicUsize::new(0) }; SITE_FRAMES],
    }
}; LIVE_SLOTS];

/// Map a chain to a stable live-site id (1..=LIVE_SLOTS), or 0 if the
/// table is full / disabled. Same relaxed-races-are-fine discipline as
/// the histogram tables above.
fn live_intern(bucket: usize, size: usize, frames: &[u64; SITE_FRAMES]) -> usize {
    let key = chain_key(bucket, frames);
    let h = key % LIVE_SLOTS;
    // Check the home slot and one neighbor: linear probing keeps distinct
    // chains distinct without a full scan.
    for off in 0..2 {
        let s = &LIVE_SITES[(h + off) % LIVE_SLOTS];
        let k = s.key.load(Ordering::Relaxed);
        if k == key {
            s.size.store(size, Ordering::Relaxed);
            return (h + off) % LIVE_SLOTS + 1;
        }
        if k == 0 {
            if s.key
                .compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                s.bucket.store(bucket, Ordering::Relaxed);
                s.size.store(size, Ordering::Relaxed);
                for i in 0..SITE_FRAMES {
                    s.frames[i].store(frames[i] as usize, Ordering::Relaxed);
                }
                return (h + off) % LIVE_SLOTS + 1;
            }
            // lost the race: re-read below
            if s.key.load(Ordering::Relaxed) == key {
                return (h + off) % LIVE_SLOTS + 1;
            }
        }
    }
    0
}

/// Set/clear the site id on every page covered by [ptr, ptr+size).
fn mark_pages(ptr: usize, heap_start: usize, size: usize, sid: usize, set: bool) {
    if heap_start == 0 || ptr < heap_start {
        return;
    }
    let first = (ptr - heap_start) / 4096;
    if first >= TRACKED_PAGES {
        return;
    }
    // span the whole order-rounded block: the buddy allocator hands out
    // 2^order pages; without rounding, a 2560B alloc marks 1 page but the
    // free below would try to clear by size again — consistent either way,
    // so plain page-count from size rounded up is enough.
    let pages = (size + 4095) / 4096;
    let mut i = first;
    while i < first + pages && i < TRACKED_PAGES {
        if set {
            PAGE_SITE[i].store(sid as u8, Ordering::Relaxed);
        } else {
            PAGE_SITE[i].store(0, Ordering::Relaxed);
        }
        i += 1;
    }
}

/// Attribute one free to the site that allocated the block.
pub fn note_free(ptr: *mut u8, heap_start: usize, size: usize) {
    if !armed() {
        return;
    }
    FREE_BINS[bucket(size)].fetch_add(1, Ordering::Relaxed);
    if heap_start == 0 || (ptr as usize) < heap_start {
        return;
    }
    let first = (ptr as usize - heap_start) / 4096;
    if first >= TRACKED_PAGES {
        return;
    }
    let sid = PAGE_SITE[first].load(Ordering::Relaxed);
    if sid != 0 && sid as usize <= LIVE_SLOTS {
        mark_pages(ptr as usize, heap_start, size, sid as usize, false);
        let s = &LIVE_SITES[sid as usize - 1];
        s.frees.fetch_add(1, Ordering::Relaxed);
        let b = s.bucket.load(Ordering::Relaxed);
        if b < NUM_BINS {
            LIVE_BINS[b].fetch_sub(1, Ordering::Relaxed);
        }
    }
}

// ---------------------------------------------------------------------------
// Physical-page accounting (alloc_pages/free_pages funnel + alloc_page_table)
//
// The exec-leak signature (heap flat, page_desc used_pages +2.3MB/s) lives
// BELOW the GlobalAlloc heap: whole 4K pages. Same discipline as the heap
// live table: intern the allocation call-site chain, stamp every PFN of the
// block with the site id, un-stamp + count on free. A monotonic net growth
// per site in the dump IS the page leak.
//
// The PFN->site table is 512KB and CANNOT be static: the early-boot page
// tables map the kernel image only up to the 8MB mark and .bss sits within
// ~23KB of it (a static table panics the boot with a pfault at
// 0xffffffff80800000). It is lazily carved out of the kernel heap on first
// use instead.
// ---------------------------------------------------------------------------

/// 6GB / 4KB pages (x86_64 q35 DRAM spans 0x0-0x7ffcd000 plus the
/// above-4G half 0x100000000-0x180000000; a 2 GiB window left every
/// high-RAM free unattributed — leaks measured right, churn sites'
/// nets inflated by exactly their high-RAM half). PFNs outside are
/// untracked. On riscv64 (qemu virt, DRAM at 0x80000000, 2 GiB max)
/// the extra tail is simply never indexed.
pub const PPAGE_TABLE_ENTRIES: usize = 786432;

static PPAGE_SITE_PTR: AtomicUsize = AtomicUsize::new(0); // 0=none, 1=failed, else ptr

fn ppage_site_table() -> *mut [AtomicU8; PPAGE_TABLE_ENTRIES] {
    let p = PPAGE_SITE_PTR.load(Ordering::Acquire);
    if p == 1 {
        return core::ptr::null_mut();
    }
    if p != 0 {
        return p as *mut [AtomicU8; PPAGE_TABLE_ENTRIES];
    }
    // First use: carve the table out of the kernel heap (the GlobalAlloc
    // heap is a pre-reserved region — this never re-enters alloc_pages).
    let mut v: alloc::vec::Vec<u8> = alloc::vec![0u8; PPAGE_TABLE_ENTRIES];
    let ptr = v.as_mut_ptr();
    match PPAGE_SITE_PTR.compare_exchange(0, ptr as usize, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => {
            core::mem::forget(v);
            ptr as *mut [AtomicU8; PPAGE_TABLE_ENTRIES]
        }
        Err(cur) => {
            if cur == 1 {
                core::ptr::null_mut()
            } else {
                cur as *mut [AtomicU8; PPAGE_TABLE_ENTRIES]
            }
        }
    }
}

/// 256 slots (fake-OOM audit, session 22): at 64 slots the table
/// saturated with boot-time chains before the runtime allocators — the
/// services that drain the zone never interned, and MEMPSITES showed
/// nothing for them (pt6: top-10 nets summed to ~96k against a 558k-page
/// other_used census). Combined with chain sanitization (see
/// sanitized_ra) 256 covers the real site population of an OH boot.
pub const PSITE_SLOTS: usize = 256;

/// Raw free_pages() funnel count while armed — 0 means the page free side
/// is entirely dead (no page ever returns to the zone allocator).
pub static PGFREE_TOTAL: AtomicUsize = AtomicUsize::new(0);
/// MmStruct::drop invocations (user address spaces fully released).
pub static MM_DROPS: AtomicUsize = AtomicUsize::new(0);
/// MmStruct user-space creations — the creation-side twin of MM_DROPS
/// so a census can state live_mm = MM_NEWS - MM_DROPS directly
/// (leg-17 spawn-residue leak test on the c1024 population).
pub static MM_NEWS: AtomicUsize = AtomicUsize::new(0);
/// free_user_page_tables entries (teardown walks started).
pub static FUT_CALLS: AtomicUsize = AtomicUsize::new(0);
/// page-table pages actually returned by free_page_table_checked.
pub static FUT_TABLES: AtomicUsize = AtomicUsize::new(0);
/// data pages actually returned by the teardown walk (put_page -> 0).
pub static FUT_PAGES: AtomicUsize = AtomicUsize::new(0);
pub struct PageSite {
    pub key: AtomicUsize,
    pub allocs: AtomicUsize,
    pub frees: AtomicUsize,
    pub order: AtomicUsize,
    pub frames: [AtomicUsize; SITE_FRAMES],
}
pub static PSITES: [PageSite; PSITE_SLOTS] = [const {
    PageSite {
        key: AtomicUsize::new(0),
        allocs: AtomicUsize::new(0),
        frees: AtomicUsize::new(0),
        order: AtomicUsize::new(0),
        frames: [const { AtomicUsize::new(0) }; SITE_FRAMES],
    }
}; PSITE_SLOTS];

fn psite_intern(frames: &[u64; SITE_FRAMES]) -> usize {
    let key = chain_key(0, frames);
    let h = key % PSITE_SLOTS;
    for off in 0..2 {
        let s = &PSITES[(h + off) % PSITE_SLOTS];
        let k = s.key.load(Ordering::Relaxed);
        if k == key {
            return (h + off) % PSITE_SLOTS + 1;
        }
        if k == 0 {
            if s.key
                .compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                for i in 0..SITE_FRAMES {
                    s.frames[i].store(frames[i] as usize, Ordering::Relaxed);
                }
                return (h + off) % PSITE_SLOTS + 1;
            }
            if s.key.load(Ordering::Relaxed) == key {
                return (h + off) % PSITE_SLOTS + 1;
            }
        }
    }
    0
}

/// Record one physical-page allocation (order-sized block).
pub fn note_page_alloc(phys: usize, order: usize, frames: &[u64; SITE_FRAMES]) {
    if !armed() || phys == 0 {
        return;
    }
    let table = ppage_site_table();
    if table.is_null() {
        return;
    }
    let sid = psite_intern(frames);
    if sid == 0 {
        return;
    }
    PSITES[sid - 1].allocs.fetch_add(1, Ordering::Relaxed);
    PSITES[sid - 1].order.store(order, Ordering::Relaxed);
    let first = tracked_index(phys);
    if first == usize::MAX {
        return;
    }
    let pages = 1usize << order;
    let mut i = first;
    while i < first + pages && i < PPAGE_TABLE_ENTRIES {
        // INV-FOR-2 ppage edge (memwatch's own table, in-bounds idx).
        crate::debug::forensics_edges::ppage_site_store(table, i, sid as u8);
        i += 1;
    }
}

/// Record one physical-page free: attribute it back to the site that
/// stamped the block's first PFN.
pub fn note_page_free(phys: usize, order: usize) {
    if !armed() || phys == 0 {
        return;
    }
    PGFREE_TOTAL.fetch_add(1, Ordering::Relaxed);
    let first = tracked_index(phys);
    if first == usize::MAX {
        return;
    }
    let table = ppage_site_table();
    if table.is_null() {
        return;
    }
    // INV-FOR-2 ppage edge (memwatch's own table, in-bounds idx).
    let sid = crate::debug::forensics_edges::ppage_site_load(table, first);
    if sid == 0 || sid as usize > PSITE_SLOTS {
        return;
    }
    let pages = 1usize << order;
    let mut i = first;
    while i < first + pages && i < PPAGE_TABLE_ENTRIES {
        // INV-FOR-2 ppage edge (memwatch's own table, in-bounds idx).
        crate::debug::forensics_edges::ppage_site_store(table, i, 0);
        i += 1;
    }
    PSITES[sid as usize - 1].frees.fetch_add(1, Ordering::Relaxed);
}

/// DRAM-relative page index for the PFN->site table. Physical addresses
/// are absolute (0x800000000+ on qemu virt); the table indexes from the
/// DRAM base. usize::MAX = outside tracked DRAM.
fn tracked_index(phys: usize) -> usize {
    let base = if crate::mm::layout::is_kernel_layout_initialized() {
        crate::mm::layout::kernel_layout().phys_base
    } else {
        0x8000_0000
    };
    if phys < base {
        return usize::MAX;
    }
    let idx = (phys - base) / 4096;
    // The PFN->site table is a fixed 2 GiB window (PPAGE_TABLE_ENTRIES).
    // On x86_64 q35 DRAM spans 0x0-0x7ffcd000 + 0x100000000-0x180000000,
    // so a PFN past 2 GiB (high RAM) is outside the tracked range; an
    // unguarded return made note_page_free's `table[first]` load panic
    // ("index out of bounds: len 524288, index 1572173", boot u5) the
    // moment a high-RAM page was freed (rux:memwatch (token dfx=memwatch) boots died ~180
    // log lines in).
    if idx >= PPAGE_TABLE_ENTRIES {
        return usize::MAX;
    }
    idx
}

fn put_dec(v: u64) {
    taskdump_dec(v);
}

/// Print the kernel root's low-half (vpn2[0..1]) non-leaf population:
/// `l1` non-leaf PGD entries and `l0` non-leaf L1 entries beneath them.
/// Read-only walk; diagnostic noise under concurrency is acceptable.
fn kroot_pollution() {
    taskdump_raw_line(b"MEMKROOT l1=");
    // INV-FOR-2 pgtable-walk edge: the read-only root/sub-table walk
    // lives in the audited unsafe file; this fn only formats.
    let (l1n, l0n, user_leaves, min_va, max_va) =
        crate::debug::forensics_edges::kroot_pollution_scan();
    put_dec(l1n);
    taskdump_raw_line(b" l0=");
    put_dec(l0n);
    taskdump_raw_line(b" uleaf=");
    put_dec(user_leaves);
    if min_va != u64::MAX {
        taskdump_raw_line(b" va=0x");
        put_hex(min_va);
        taskdump_raw_line(b"-0x");
        put_hex(max_va);
    }
    taskdump_raw_line(b"\n");
}

fn put_hex(v: u64) {
    taskdump_raw_line(b"0x");
    let mut shift = 64;
    while shift > 0 {
        shift -= 4;
        let nib = (v >> shift) & 0xF;
        let c = if nib < 10 {
            b'0' + nib as u8
        } else {
            b'a' + (nib - 10) as u8
        };
        taskdump_raw_line(&[c]);
    }
}

/// One MEM line + the bin/site tables for the periodic DFX dump.
/// Raw UART, allocation-free, safe from softirq context.
pub fn dump_mem() {
    taskdump_raw_line(b"\nMEM heap ");
        // r-bwslow census (bw_tcp zero-window deadlock hunt): every tcp
        // slot's state / recv_buffer len / advertised window, so a stuck
        // boot names the deadlock side (data-at-client-unread vs
        // data-never-arrived) in one line.
        {
            let _g = crate::net::tcp::TCP_TABLE_LOCK.lock_irqsave();
            let tbl = crate::net::tcp::get_tcp_socket_table();
            taskdump_raw_line(b"\nTCPCEN ");
            let mut n = 0;
            for fd in 0..crate::net::tcp::TCP_SOCKET_TABLE_SIZE {
                if let Some(ts) = crate::net::tcp::tcp_socket_get(fd as i32) {
                    taskdump_raw_line(b"[");
                    taskdump_dec(fd as u64);
                    taskdump_raw_line(b":st=");
                    taskdump_dec(ts.state as u64);
                    taskdump_raw_line(b",rx=");
                    taskdump_dec(ts.recv_buffer.len() as u64);
                    taskdump_raw_line(b",wnd=");
                    taskdump_dec(ts.rcv_wnd as u64);
                    taskdump_raw_line(b",lp=");
                    taskdump_dec(ts.local_port.to_be() as u64);
                    taskdump_raw_line(b"] ");
                    n += 1;
                    if n >= 8 { break; }
                }
            }
        }
        // r-strand instrument (lat_fs conviction round): the sync-wait
        // phase counts on this proven raw path (pr_warn in the timer
        // softirq was dropped by printk on loaded boots).
        taskdump_raw_line(b"\nVWWAIT enter=");
        taskdump_dec(crate::drivers::virtio::queue::VW_WAIT_ENTER.load(core::sync::atomic::Ordering::Relaxed));
        taskdump_raw_line(b" sched=");
        taskdump_dec(crate::drivers::virtio::queue::VW_WAIT_SCHED.load(core::sync::atomic::Ordering::Relaxed));
        taskdump_raw_line(b" resp=");
        taskdump_dec(crate::drivers::virtio::queue::VW_WAIT_RESP.load(core::sync::atomic::Ordering::Relaxed));
        taskdump_raw_line(b" timeout=");
        taskdump_dec(crate::drivers::virtio::queue::VW_WAIT_TIMEOUT.load(core::sync::atomic::Ordering::Relaxed));
    let st = crate::mm::buddy_allocator::buddy_stats();
    put_dec((st.used_bytes / 1024) as u64);
    taskdump_raw_line(b"K/");
    put_dec((st.heap_size / 1024) as u64);
    // buddy_stats() does not maintain counters; use memwatch totals when
    // the switch is on (they started at dfx init, close enough for rates)
    let (mut at, mut ft) = (0u64, 0u64);
    if armed() {
        for i in 0..NUM_BINS {
            at += ALLOC_BINS[i].load(Ordering::Relaxed) as u64;
            ft += FREE_BINS[i].load(Ordering::Relaxed) as u64;
        }
    }
    taskdump_raw_line(b"K a=");
    put_dec(at);
    taskdump_raw_line(b" f=");
    put_dec(ft);
    let sl = crate::mm::slab::slab_stats();
    let mut sa = 0usize;
    let mut sf = 0usize;
    for c in sl.cache_stats.iter() {
        sa += c.alloc_count;
        sf += c.free_count;
    }
    taskdump_raw_line(b" | slab ");
    put_dec(sl.total_pages as u64);
    taskdump_raw_line(b"pg a=");
    put_dec(sa as u64);
    taskdump_raw_line(b" f=");
    put_dec(sf as u64);
    let pg = crate::mm::page_desc::page_desc_stats();
    taskdump_raw_line(b" | pages u=");
    put_dec(pg.used_pages as u64);
    taskdump_raw_line(b" r=");
    put_dec(pg.reserved_pages as u64);
    // Dealloc-refusal diagnostics: each is a silent page leak.
    taskdump_raw_line(b" | dref out=");
    put_dec(DEALLOC_OUTSIDE.load(Ordering::Relaxed) as u64);
    taskdump_raw_line(b" big=");
    put_dec(DEALLOC_BIGORDER.load(Ordering::Relaxed) as u64);
    taskdump_raw_line(b" mis=");
    put_dec(DEALLOC_MISALIGNED.load(Ordering::Relaxed) as u64);
    taskdump_raw_line(b"\n");

    if !armed() {
        return;
    }
    // dfx-migrate: the report totals also record into the unified
    // framework (rux:memwatch — the event is also the family's arm
    // switch). record() is atomics-only, safe from this raw-UART
    // context; the render happens at read time.
    crate::trace::trace_memwatch(
        (st.used_bytes / 1024) as u64,
        at / 1024,
        ft / 1024,
        (DEALLOC_OUTSIDE.load(Ordering::Relaxed)
            + DEALLOC_BIGORDER.load(Ordering::Relaxed)
            + DEALLOC_MISALIGNED.load(Ordering::Relaxed)) as u64,
    );
    dump_heap_ledger();
    dump_page_ledger();
}

/// The heap-side ledger tables ONLY: size-class net growth (MEMBINS),
/// hottest realloc sites, and the live-per-call-site table (MEMLIVE).
///
/// Pure atomics — no allocator locks, no allocation, no page-table walks,
/// no lazily-carved tables — so it is safe to call from the exhausted
/// heap path itself (alloc_error_handler / ALLOCTHROW), where taking the
/// buddy lock or allocating a single byte would wedge the very print we
/// die on.
pub fn dump_heap_ledger() {
    if !armed() {
        return;
    }

    // net growth per size class since boot (allocs - frees)
    taskdump_raw_line(b"MEMBINS class:net\n");
    for i in 0..NUM_BINS {
        let a = ALLOC_BINS[i].load(Ordering::Relaxed);
        let f = FREE_BINS[i].load(Ordering::Relaxed);
        if a == 0 && f == 0 {
            continue;
        }
        let net = a.wrapping_sub(f) as i128;
        taskdump_raw_line(b" b");
        put_dec(i as u64);
        taskdump_raw_line(b"(size>");
        put_dec(if i == 0 { 0 } else { 1 << (i - 1) } as u64);
        taskdump_raw_line(b"):a=");
        put_dec(a as u64);
        taskdump_raw_line(b":f=");
        put_dec(f as u64);
        taskdump_raw_line(b":net=");
        if net < 0 {
            taskdump_raw_line(b"-");
            put_dec((-net) as u64);
        } else {
            put_dec(net as u64);
        }
        taskdump_raw_line(b"\n");
    }

    // hottest realloc sites (top 6): b=<new size bucket> sz=<first-seen
    // exact size> + the 8-deep return-address chain (deepest kernel frames
    // are the leaking code; frames inside __rust_* / alloc::* / raw_vec
    // machinery come first)
    taskdump_raw_line(b"MEMRSITES cnt bucket sz f1..f8\n");
    let mut rtaken = [false; 64];
    for _ in 0..6 {
        let mut best: isize = -1;
        let mut best_cnt = 0usize;
        for i in 0..64 {
            if rtaken[i] {
                continue;
            }
            let c = RSITES[i].count.load(Ordering::Relaxed);
            let k = RSITES[i].key.load(Ordering::Relaxed);
            if k != 0 && c > best_cnt {
                best_cnt = c;
                best = i as isize;
            }
        }
        if best < 0 {
            break;
        }
        let i = best as usize;
        rtaken[i] = true;
        taskdump_raw_line(b" rsite cnt=");
        put_dec(best_cnt as u64);
        taskdump_raw_line(b" b=");
        put_dec(RSITES[i].bucket.load(Ordering::Relaxed) as u64);
        taskdump_raw_line(b" sz=");
        put_dec(RSITES[i].size.load(Ordering::Relaxed) as u64);
        for fr in RSITES[i].frames.iter() {
            taskdump_raw_line(b" ");
            put_hex(fr.load(Ordering::Relaxed) as u64);
        }
        taskdump_raw_line(b"\n");
    }

    // LIVE sites, sorted by live count (top 12): live=allocs-frees per
    // call-site chain. A monotonically growing live value IS the leak;
    // churn-heavy sites show live ~0 despite huge alloc counts.
    taskdump_raw_line(b"MEMLIVE live allocs frees bucket sz f1..f12\n");
    taskdump_raw_line(b" livebins");
    for i in 0..NUM_BINS {
        if LIVE_BINS[i].load(Ordering::Relaxed) == 0 {
            continue;
        }
        taskdump_raw_line(b" b");
        put_dec(i as u64);
        taskdump_raw_line(b"=");
        put_dec(LIVE_BINS[i].load(Ordering::Relaxed) as u64);
    }
    taskdump_raw_line(b"\n");
    let mut ltaken = [false; LIVE_SLOTS];
    for _ in 0..12 {
        let mut best: isize = -1;
        let mut best_live: i64 = -1;
        for i in 0..LIVE_SLOTS {
            if ltaken[i] {
                continue;
            }
            let k = LIVE_SITES[i].key.load(Ordering::Relaxed);
            if k == 0 {
                continue;
            }
            let live = LIVE_SITES[i].allocs.load(Ordering::Relaxed) as i64
                - LIVE_SITES[i].frees.load(Ordering::Relaxed) as i64;
            if live > best_live {
                best_live = live;
                best = i as isize;
            }
        }
        if best < 0 {
            break;
        }
        let i = best as usize;
        ltaken[i] = true;
        taskdump_raw_line(b" lsite live=");
        put_dec(best_live as u64);
        taskdump_raw_line(b" a=");
        put_dec(LIVE_SITES[i].allocs.load(Ordering::Relaxed) as u64);
        taskdump_raw_line(b" f=");
        put_dec(LIVE_SITES[i].frees.load(Ordering::Relaxed) as u64);
        taskdump_raw_line(b" b=");
        put_dec(LIVE_SITES[i].bucket.load(Ordering::Relaxed) as u64);
        taskdump_raw_line(b" sz=");
        put_dec(LIVE_SITES[i].size.load(Ordering::Relaxed) as u64);
        for fr in LIVE_SITES[i].frames.iter() {
            taskdump_raw_line(b" ");
            put_hex(fr.load(Ordering::Relaxed) as u64);
        }
        taskdump_raw_line(b"\n");
    }

    // alloc-crash r12-16: allocator page-flow + refused frees + the big-alloc
    // ring. All plain atomics — safe on the exhausted-heap path.
    taskdump_raw_line(b"MEMFLOW net pages per order (alloc - free)\n");
    let mut net_total = 0usize;
    for o in 0..=crate::config::BUDDY_MAX_ORDER {
        let n = crate::mm::buddy_allocator::NET_PAGES[o].load(Ordering::Relaxed);
        if n != 0 {
            taskdump_raw_line(b" o");
            put_dec(o as u64);
            taskdump_raw_line(b"=");
            put_dec(n as u64);
            taskdump_raw_line(b"pages(");
            put_dec((n * 4096 / 1024) as u64);
            taskdump_raw_line(b"K) ");
            net_total += n * 4096;
        }
    }
    taskdump_raw_line(b"\n netpages=");
    put_dec((net_total / 1024) as u64);
    taskdump_raw_line(b"K\n");
    taskdump_raw_line(b"MEMREFUSE out_of_win dblfree ordmis tasklive ordbig unaligned\n ");
    for i in 0..6 {
        put_dec(crate::mm::buddy_allocator::FREE_REFUSED[i].load(Ordering::Relaxed) as u64);
        taskdump_raw_line(b" ");
    }
    taskdump_raw_line(b"\n refused-ring (addr order metaord metafree):\n");
    for i in 0..16 {
        let slot = i * 4;
        let a = crate::mm::buddy_allocator::REFUSED_RING[slot].load(Ordering::Relaxed);
        if a == 0 {
            continue;
        }
        put_hex(a as u64);
        taskdump_raw_line(b" o");
        put_dec(crate::mm::buddy_allocator::REFUSED_RING[slot + 1].load(Ordering::Relaxed) as u64);
        taskdump_raw_line(b" mo");
        put_dec(crate::mm::buddy_allocator::REFUSED_RING[slot + 2].load(Ordering::Relaxed) as u64);
        taskdump_raw_line(b" mf");
        put_dec(crate::mm::buddy_allocator::REFUSED_RING[slot + 3].load(Ordering::Relaxed) as u64);
        taskdump_raw_line(b"\n");
    }
    taskdump_raw_line(b"MEMBIG last-32 big allocs (size pid f1..f4):\n");
    for i in 0..32 {
        let sz = BIG_RING[i].size.load(Ordering::Relaxed);
        if sz == 0 {
            continue;
        }
        taskdump_raw_line(b" big sz=");
        put_dec(sz as u64);
        taskdump_raw_line(b" pid=");
        put_dec(BIG_RING[i].pid.load(Ordering::Relaxed) as u64);
        taskdump_raw_line(b" ptr=");
        put_hex(BIG_RING[i].ptr.load(Ordering::Relaxed) as u64);
        for f in 0..4 {
            taskdump_raw_line(b" ");
            put_hex(BIG_RING[i].frames[f].load(Ordering::Relaxed) as u64);
        }
        taskdump_raw_line(b"\n");
    }
}

/// Physical-page accounting half of the periodic dump (MEMPSITES +
/// kroot pollution). Kept separate from dump_heap_ledger because it may
/// touch the lazily-carved PFN table (heap allocation) and walk page
/// tables — NOT safe on the exhausted-heap path.
fn dump_page_ledger() {
    // PHYSICAL-PAGE sites, sorted by net growth (top 10): net=allocs-frees
    // per allocation call-site chain. A monotonic net IS the page leak.
    taskdump_raw_line(b"MEMPSITES net allocs frees order f1..f12\n");
    taskdump_raw_line(b" pgfree_total=");
    put_dec(PGFREE_TOTAL.load(Ordering::Relaxed) as u64);
    taskdump_raw_line(b" mm_drops=");
    put_dec(MM_DROPS.load(Ordering::Relaxed) as u64);
    taskdump_raw_line(b" fut_calls=");
    put_dec(FUT_CALLS.load(Ordering::Relaxed) as u64);
    taskdump_raw_line(b" fut_tables=");
    put_dec(FUT_TABLES.load(Ordering::Relaxed) as u64);
    taskdump_raw_line(b" fut_pages=");
    put_dec(FUT_PAGES.load(Ordering::Relaxed) as u64);
    taskdump_raw_line(b"\n");
    // Kernel-root low-half hygiene: valid non-leaf entries under
    // ROOT_PAGE_TABLE vpn2[0..1]. Every non-leaf L1 entry here costs one
    // L0-table copy per exec (copy_kernel_mappings), so growth in these
    // counters is the exec-leak amplifier.
    kroot_pollution();
    let mut ptaken = [false; PSITE_SLOTS];
    for _ in 0..16 {
        let mut best: isize = -1;
        let mut best_net: i64 = -1;
        for i in 0..PSITE_SLOTS {
            if ptaken[i] {
                continue;
            }
            let k = PSITES[i].key.load(Ordering::Relaxed);
            if k == 0 {
                continue;
            }
            let net = PSITES[i].allocs.load(Ordering::Relaxed) as i64
                - PSITES[i].frees.load(Ordering::Relaxed) as i64;
            if net > best_net {
                best_net = net;
                best = i as isize;
            }
        }
        if best < 0 {
            break;
        }
        let i = best as usize;
        ptaken[i] = true;
        taskdump_raw_line(b" psite net=");
        put_dec(best_net as u64);
        taskdump_raw_line(b" a=");
        put_dec(PSITES[i].allocs.load(Ordering::Relaxed) as u64);
        taskdump_raw_line(b" f=");
        put_dec(PSITES[i].frees.load(Ordering::Relaxed) as u64);
        taskdump_raw_line(b" ord=");
        put_dec(PSITES[i].order.load(Ordering::Relaxed) as u64);
        for fr in PSITES[i].frames.iter() {
            taskdump_raw_line(b" ");
            put_hex(fr.load(Ordering::Relaxed) as u64);
        }
        taskdump_raw_line(b"\n");
    }
}

// Repatriated from the audited forensics_edges file (unsafe-home2): the
// three per-arch walk_fp_chain_raw bodies are fully safe (the plausibly-
// gated volatile frame-word reads went per-op unsafe inside during the
// narrowing; INV-FOR-7 layout notes carried with the bodies).

// ---------------------------------------------------------------------------
// INV-FOR-7: the memwatch frame-walk family (the walk_fp_chain bodies —
// plausibility-gated volatile frame-word reads on this CPU's own or a
// captured fp chain).
// ---------------------------------------------------------------------------

/// riscv64 frame walk (INV-FOR-7: fp passed the plausibility gate —
/// kernel-half, 8-aligned, readable; frame-word reads are volatile, the
/// walk is bounded by `out`'s length).
#[cfg(feature = "riscv64")]
pub(crate) fn walk_fp_chain_raw(mut fp: u64, out: &mut [u64]) {
    for slot in out.iter_mut() {
        *slot = 0;
        if !(fp >= 0x8000_0000_0000_0000 && fp & 7 == 0 && super::memwatch::plausible_fp(fp)) {
            return;
        }
        let ra = diag_read_qword((fp - 8) as usize);
        let next = diag_read_qword((fp - 0x10) as usize);
        *slot = ra;
        if !(next >= 0x8000_0000_0000_0000 && next & 7 == 0 && next > fp && super::memwatch::plausible_fp(next)) {
            return;
        }
        fp = next;
    }
}


/// aarch64 twin (INV-FOR-7: AAPCS64 layout — [fp] = caller's x29,
/// [fp+8] = this frame's return address).
#[cfg(feature = "aarch64")]
pub(crate) fn walk_fp_chain_raw(mut fp: u64, out: &mut [u64]) {
    for slot in out.iter_mut() {
        *slot = 0;
        if !(fp >= 0xffff_8000_0000_0000 && fp & 7 == 0 && super::memwatch::plausible_fp(fp)) {
            return;
        }
        let next = diag_read_qword(fp as usize);
        let ra = diag_read_qword((fp + 8) as usize);
        *slot = ra;
        if !(next >= 0xffff_8000_0000_0000 && next & 7 == 0 && next > fp && super::memwatch::plausible_fp(next)) {
            return;
        }
        fp = next;
    }
}


/// x86_64 twin (INV-FOR-7: SysV layout — [fp] = caller's rbp, [fp+8] =
/// this frame's return address; the ascending check mirrors riscv64).
#[cfg(feature = "x86_64")]
pub(crate) fn walk_fp_chain_raw(mut fp: u64, out: &mut [u64]) {
    for slot in out.iter_mut() {
        *slot = 0;
        if !(fp >= 0x8000_0000_0000_0000 && fp & 7 == 0 && super::memwatch::plausible_fp(fp)) {
            return;
        }
        let next = diag_read_qword(fp as usize);
        let ra = diag_read_qword((fp + 8) as usize);
        *slot = ra;
        if !(next >= 0x8000_0000_0000_0000 && next & 7 == 0 && next > fp && super::memwatch::plausible_fp(next)) {
            return;
        }
        fp = next;
    }
}
