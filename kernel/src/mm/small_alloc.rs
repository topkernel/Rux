//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Small-object packing layer over the kernel heap buddy (SLUB-style).
//!
//! alloc-crash r12-16 root cause: the kernel heap's minimum block is one
//! page, and an OpenHarmony first-frame boot holds ~213,000 net-live
//! objects in the 1-byte..1-KB classes (measured live on a4 via the
//! CR3-walked counters: 23.2M allocs / 23.0M frees; nets b4=23K, b5=37K,
//! b6=26K, b7=62K, b8=38K, b9=6.5K). Each object pinned a whole 4 KiB
//! buddy block — 852 MB of the 992 MB window — and the allocator died
//! (a2/a3/a4: census `free=0K`, ALLOCTHROW -> panic) exactly when
//! first-frame composition started. Linux answers this with kmalloc
//! slabs; this module gives the buddy heap the same packing.
//!
//! # Design
//!
//! - Eight power-of-two classes, S = 8..1024. A layout is served here
//!   when `size <= SMALL_MAX && align <= SMALL_MAX`; class S is the
//!   power of two >= max(size, align). Objects sit at
//!   page + FIRST_OFF(S) + i*S where FIRST_OFF(S) = max(16, S) — a
//!   multiple of S — so every object is S-aligned, and S % align == 0
//!   makes it `align`-aligned. The 16-byte header occupies the gap.
//! - A slab page is an order-0 block drawn from the buddy RAW (under the
//!   buddy lock, never through GlobalAlloc::alloc — no recursion).
//!   16-byte in-page header; objects from offset 16.
//! - Free routing: one static bit per heap page (`SLAB_PAGE_BITMAP`)
//!   marks slab pages. `GlobalAlloc::dealloc` checks the bit first;
//!   slab frees never reach the buddy free path. The bit is cleared
//!   BEFORE an empty page returns to the buddy, so a stale pointer into
//!   a reclaimed page falls through to the buddy tripwires (loud)
//!   instead of corrupting the slab.
//! - Per-class spinlock (irqsave). Active-page lists are singly linked
//! through the page headers (page-index linkage, 0 = end). A page that
//! fills up is unlinked immediately (the scan carries its prev); an
//! EMPTY page is physically unlinked (walk from head) and returned to
//! the buddy while still under the class lock — no other CPU can be
//! scanning it at that moment, so there is no use-after-reclaim race.
//! - Per-CPU magazines (pa16) front the class locks: alloc pops / free
//! pushes run under LOCAL preempt-off only (106th: irq-off became
//! preempt-off — interrupt context is routed away from the rows, so
//! the fast paths keep IRQs enabled); the class lock is taken once
//! per batch refill/flush (see the magazine block comment below).
//!
//! Lock order: class lock -> buddy lock (page create/reclaim). The
//! reverse nesting never occurs (the buddy knows nothing of classes).

// (INV-SMALLALLOC-1: the small allocator family — the magazine
// discipline's raw spans (class pages, freelist links inside free
// blocks) are owned by the class lock; the arena base words are
// installed once at init.)

#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use crate::sync::spinlock::Spinlock;

const PAGE_SIZE: usize = 4096;
const HEAP_MAX_PAGES: usize = 262144; // 1 GiB window / 4 KiB

/// Maximum layout served by this layer (both size and align).
pub const SMALL_MAX: usize = 1024;

/// Classes: 8, 16, 32, 64, 128, 256, 512, 1024.
const CLASSES: [usize; 8] = [8, 16, 32, 64, 128, 256, 512, 1024];

const STATE_ACTIVE: u8 = 1; // has free objects, linked into the active list
const STATE_FULL: u8 = 2; // no free objects (or being reclaimed), unlinked

const HDR_MAGIC: u16 = 0x5142;

// ---------------------------------------------------------------------------
// Lying-slot guard (heapaudit lane, 2026-11-29): one IN-USE bit per small
// object, out-of-band. The page freelist could not tell a live slot from a
// free one, so a double free of a valid slot on a partially-free page was
// accepted silently (documented: "corrupt the page freelist exactly as
// they did before ... the magazine only defers the moment") — the double
// link cycles the freelist and two allocations get THE SAME SLOT (the
// overlapping-allocation face of the OH btree-node corruption family).
// The bit closes both transitions under the class lock that already
// serializes them:
//   alloc_locked: bit must be CLEAR, then set (set = freelist handed out
//     a live slot -> retire the page like the corrupt-freelist arm);
//   flush_batch: bit must be SET, then clear (clear = double/foreign free
//     -> refuse, consume, taint, count).
// Magazine fast paths NEVER touch the bits (the deferred free keeps the
// bit set until its flush — which is exactly what makes the deferred
// double free refuse at flush time). Bounded: pages are capped at
// GUARD_MAX_PAGES (64 MiB of slab pages — the OH boot's live small-object
// set is ~21 MiB); a heap page index beyond the cap degrades to the
// old behavior, counted by GUARD_SKIPPED. 1 MiB of .bss.
// ---------------------------------------------------------------------------
const GUARD_MAX_PAGES: usize = 16384;
const GUARD_WORDS: usize = 8; // ceil(510/64)
static IN_USE_BITS: [AtomicU64; GUARD_MAX_PAGES * GUARD_WORDS] =
    [const { AtomicU64::new(0) }; GUARD_MAX_PAGES * GUARD_WORDS];
/// Double/foreign-free refuses (the lying-slot producer count).
pub static GUARD_REFUSED: AtomicUsize = AtomicUsize::new(0);
/// Freelist-handed-out-a-live-slot events at alloc (page retired).
pub static GUARD_ALLOC_COLLIDE: AtomicUsize = AtomicUsize::new(0);
/// Ops on pages beyond the guard cap (guard inactive for them).
pub static GUARD_SKIPPED: AtomicUsize = AtomicUsize::new(0);

/// (word, mask) for (heap page index, object slot index); None when the
/// page lies beyond the guard table.
#[inline]
fn guard_word_bit(pi: usize, obj_idx: usize) -> Option<(usize, u64)> {
    if pi >= GUARD_MAX_PAGES || obj_idx >= GUARD_WORDS * 64 {
        return None;
    }
    Some((pi * GUARD_WORDS + obj_idx / 64, 1u64 << (obj_idx % 64)))
}

/// Clear one page's in-use bits (page create, under the class lock; the
/// page may be recycled from a previous slab life).
#[inline]
fn guard_clear_page(pi: usize) {
    if pi >= GUARD_MAX_PAGES {
        return;
    }
    let mut k = 0;
    while k < GUARD_WORDS {
        IN_USE_BITS[pi * GUARD_WORDS + k].store(0, Ordering::Relaxed);
        k += 1;
    }
}

/// In-page header (16 bytes) at the start of every slab page.
#[repr(C)]
pub(super) struct PageHdr {
    magic: u16,
    cls: u8,
    state: u8,
    free_head: u16, // first free object index, 0xFFFF = none
    free_count: u16,
    next_page: u32, // page INDEX of the next active page, 0 = end
    _pad: u32,
}

#[inline]
fn hdr_of(page: usize) -> &'static mut PageHdr {
    // Callers hold the class lock (or are initializing a page no other
    // CPU can reach yet — still under the class lock) — INV-MM-13.
    super::edges::sa_hdr_mut(page)
}

/// Class index for a layout already known to fit (size,align <= 1024).
/// First object offset in a class-S page: a multiple of S that also
/// clears the 16-byte header.
#[inline]
fn first_off(s: usize) -> usize {
    if s < 16 { 16 } else { s }
}

/// Distance between two served object addresses of class S. Under
/// slub_debug the object carries an 8-byte red zone before and after,
/// so neighbors never share a byte with the object's own overflow.
#[inline]
fn stride_of(s: usize) -> usize {
    if slub_on() { s + 2 * REDZONE_SIZE } else { s }
}

#[inline]
fn class_of(size: usize, align: usize) -> usize {
    let need = if size > align { size } else { align };
    let mut idx = 0usize;
    while CLASSES[idx] < need {
        idx += 1;
    }
    idx
}

/// The effective allocated size of a layout this layer would serve:
/// its size class (kmalloc-8 .. kmalloc-1024 — the same bin family the
/// reference's kmalloc caches use). The kmem:kmalloc tracepoint's
/// bytes_alloc column; read-only arithmetic over the same table
/// class_of uses.
pub fn effective_size(size: usize, align: usize) -> usize {
    if size == 0 || size > SMALL_MAX || align > SMALL_MAX {
        return size.max(align);
    }
    CLASSES[class_of(size, align)]
}

// ---------------------------------------------------------------------------
// Per-heap-page "is a slab page" bitmap: 1 bit per page of the max 1 GiB
// heap window = 32 KiB of .bss. Indexed by (addr - heap_start) / 4096.
// ---------------------------------------------------------------------------
const BMP_WORDS: usize = HEAP_MAX_PAGES / 64;
static SLAB_PAGE_BITMAP: [AtomicU64; BMP_WORDS] = [const { AtomicU64::new(0) }; BMP_WORDS];

#[inline]
fn bmp_set(page: usize, heap_start: usize) {
    let idx = (page - heap_start) / PAGE_SIZE;
    SLAB_PAGE_BITMAP[idx / 64].fetch_or(1u64 << (idx % 64), Ordering::AcqRel);
}

#[inline]
fn bmp_clear(page: usize, heap_start: usize) {
    let idx = (page - heap_start) / PAGE_SIZE;
    SLAB_PAGE_BITMAP[idx / 64].fetch_and(!(1u64 << (idx % 64)), Ordering::AcqRel);
}

/// Fast routing check used by the dealloc path — no locks taken.
#[inline]
pub fn is_slab_ptr(addr: usize, heap_start: usize) -> bool {
    let idx = (addr - heap_start) / PAGE_SIZE;
    if idx >= HEAP_MAX_PAGES {
        return false;
    }
    (SLAB_PAGE_BITMAP[idx / 64].load(Ordering::Acquire) >> (idx % 64)) & 1 == 1
}

/// oh-crash 91st (holder hunt): map an arbitrary kernel-heap address to
/// its containing small-object allocation, if any. Returns
/// `(object_base, class_size)` when `addr` lies inside a live slab page
/// (the in-page header names the class; the object base follows from the
/// page's geometry). Read-only over the page header and the slab bitmap,
/// no locks, safe from any context — built for forensic prints (the
/// page may be concurrently mutating; a torn read prints a torn span,
/// acceptable for a diagnostic).
pub fn object_span(addr: usize) -> Option<(usize, usize)> {
    let (heap_start, _heap_end) = crate::mm::buddy_allocator::GLOBAL_ALLOCATOR.heap_bounds();
    if heap_start == 0 || addr < heap_start {
        return None;
    }
    if !is_slab_ptr(addr, heap_start) {
        return None;
    }
    let page = addr & !(PAGE_SIZE - 1);
    // SAFETY: read-only access to a slab page's in-page header; the
    // page lies inside the kernel heap direct map (bitmap bit set) so
    // the mapping is valid. Fields are plain u8/u16 loads — worst case
    // a torn value, filtered by the magic check below.
    let hdr = super::edges::sa_hdr_ref(page);
    if hdr.magic != HDR_MAGIC {
        return None;
    }
    let cls = (hdr.cls as usize).min(CLASSES.len() - 1);
    let s = CLASSES[cls];
    let off = addr - page;
    if off < first_off(s) {
        return None; // inside the header gap, not an object
    }
    let st = stride_of(s);
    if off < first_off(s) + REDZONE_SIZE {
        return None; // inside the header gap / left red zone
    }
    let obj_idx = (off - first_off(s) - REDZONE_SIZE) / st;
    let base = page + first_off(s) + obj_idx * st + REDZONE_SIZE;
    Some((base, s))
}

struct SmallCache {
    lock: Spinlock<()>,
    /// Page INDEX of the first ACTIVE page (0 = none). Under lock.
    head: AtomicUsize,
    /// Forensics.
    pages_created: AtomicUsize,
    pages_reclaimed: AtomicUsize,
    obj_allocs: AtomicUsize,
    obj_frees: AtomicUsize,
    /// Class-lock acquisitions (slow paths only — one per magazine
    /// refill/flush batch, pre-magazine one per operation). Printed by
    /// the census so a boot's lock-traffic win is directly readable
    /// against obj_allocs+obj_frees on the same line.
    lock_holds: AtomicUsize,
    /// Page-list walks that hit the corruption cap (cycle defense,
    /// lb260/lb261 OH allocator-freeze) — nonzero means the wild-write
    /// producer struck this class's list.
    walk_cycles: AtomicUsize,
    /// rux:allocwatch (retired dfx=allocwatch) section meter: max slow-path section duration
    /// (TSC cycles) and count of sections >10 ms (25M cycles @2.5GHz).
    slow_max_cyc: AtomicU64,
    slow_over_10ms: AtomicU64,
}

impl SmallCache {
    const fn new() -> Self {
        SmallCache {
            lock: Spinlock::new(()),
            head: AtomicUsize::new(0),
            pages_created: AtomicUsize::new(0),
            pages_reclaimed: AtomicUsize::new(0),
            obj_allocs: AtomicUsize::new(0),
            obj_frees: AtomicUsize::new(0),
            lock_holds: AtomicUsize::new(0),
            walk_cycles: AtomicUsize::new(0),
            slow_max_cyc: AtomicU64::new(0),
            slow_over_10ms: AtomicU64::new(0),
        }
    }
}

static CACHES: [SmallCache; 8] = [
    SmallCache::new(), SmallCache::new(), SmallCache::new(), SmallCache::new(),
    SmallCache::new(), SmallCache::new(), SmallCache::new(), SmallCache::new(),
];

// ---------------------------------------------------------------------------
// Per-CPU magazines (pa16, 2026-10-24: the perf line measured the class
// locks at 12.6% of the whole machine — 732M irqsave sections/boot at
// ~250 ns each, the single biggest IF=0 contributor). Fast paths pop /
// push a per-CPU, per-class array of free object pointers under LOCAL
// irq-off only — no lock, no cross-CPU contention, no preempt-count
// traffic; the class lock is taken once per magazine refill/flush, i.e.
// amortized over ~MAG_DEPTH objects.
//
// CPU affinity: cpu_id() is read INSIDE each irq-off window (or inside
// the class irqsave hold, which also disables preemption). With IF=0
// neither an IRQ nor a preempting tick can migrate the task between the
// read and the row access; no pointer to a row is ever held across two
// windows. The flush path snapshots the whole row out under ONE window
// and then works on the local copy.
//
// Correctness of deferred frees (a magazine-resident object is NOT yet
// reflected in its page header's free_count):
// - Reclaim needs free_count == objs_per_page UNDER the class lock; a
//   magazine entry for page P holds one of P's slots un-accounted, so
//   free_count can never reach objs_per_page while such an entry
//   exists — reclaim is blocked by construction and the slab bitmap
//   stays set. This also holds inside a batch flush: a later entry on
//   the same page keeps that page's free_count short of full, so no
//   entry's page is reclaimed mid-batch while a same-page entry is
//   still pending.
// - Push-time screening: the fast push accepts an address only after
//   re-reading the page header inside the irq-off window (live magic,
//   matching class, in-range aligned slot). Anything doubtful —
//   misaligned/foreign pointers, full-looking pages, header garbage —
//   is routed to the locked body, which consumes and taints it exactly
//   as the pre-magazine allocator did. A bad pointer therefore NEVER
//   parks in a magazine (a later alloc pop would hand it out; the
//   consume-and-taint hardening is load-bearing for the wild-write
//   hunt line).
// - Double frees of a VALID slot corrupt the page freelist exactly as
//   they did before (silently for partially-free pages, taint at the
//   full-page boundary); the magazine only defers the moment, it adds
//   no new failure mode.
// - Touching a magazine from IRQ context (106th restructure): rows
//   are ONLY ever touched in task context inside preempt-off windows
//   (IRQs enabled). Interrupt-context allocs/frees are ROUTED to the
//   class-lock bodies before any row access, so an IRQ can interrupt
//   a row access but never race one; the preempt window forbids the
//   migration that would touch a foreign row.
// - Counters (obj_allocs/obj_frees) are bumped ONLY in the locked
//   bodies — at page-freelist removal/insertion — so every object is
//   counted exactly once per lifecycle; magazine-resident objects skew
//   the live estimate by at most MAX_CPUS*8*MAG_DEPTH (bounded).
// ---------------------------------------------------------------------------
const MAG_DEPTH: usize = 16;

#[derive(Clone, Copy)]
struct Magazine {
    buf: [usize; MAG_DEPTH],
    len: usize,
}

// D-7 (rust-design-headroom §3): the magazine bank is the first
// CpuLocal conversion. The raw `static mut` + review-enforced "caller
// must have IF=0" discipline (the r8final and 7a6e1bf4 incident
// family) is now type-enforced: rows are reachable only through
// CpuLocal::with, whose guard exists exactly inside the closure and
// restores the saved IRQ state at drop. The r8final len/MAG_DEPTH
// guards stay — they defend against row CORRUPTION, which the type
// cannot prevent — but the aliasing-by-construction hazard is gone.
static MAGAZINES: crate::sync::percpu::CpuLocal<[Magazine; 8], { crate::config::MAX_CPUS }> =
    crate::sync::percpu::CpuLocal::new([Magazine { buf: [0; MAG_DEPTH], len: 0 }; 8]);

/// A per-CPU magazine row found with len past MAG_DEPTH: another CPU
/// ran this row's fast path at the same time, or a wild write hit the
/// row. The row's entries are unknown from that point on — the
/// reference kernel panics on a corrupted per-CPU freelist instead of
/// draining it. Reports the class and the length, then BUGs.
fn bug_magazine_depth(ci: usize, len: usize) -> ! {
    use core::fmt::Write;
    let mut w = crate::debug::backtrace::ConsoleWriter::new();
    let _ = write!(
        w,
        "BUG: small_alloc magazine past its depth: class={} len={} depth={}\n",
        ci, len, MAG_DEPTH
    );
    crate::bug!()
}

/// Allocate a small object. Returns null when the layout does not fit
/// this layer OR the backing page could not be created — the caller
/// falls through to the buddy either way.
// slub_debug (reference boot-param shape, kernel/mm/slub.c
// slab_debug): freed small objects are filled with the POISON_FREE
// byte and every handout verifies the fill — a nonzero read at handout
// names a write-after-free with the object address and the observed
// word. Runtime-gated by the `slub_debug` boot parameter (not a
// compile feature), exactly like the reference.
static SLUB_ON: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
pub(crate) const POISON_FREE: u8 = 0x6b;
/// slub_debug red zone (the reference's SLAB_RED_ZONE): 8 sentinel
/// bytes before and after every served object. A write that crosses the
/// object's own size smashes the fill and the next alloc/free of that
/// slot names the crossing — the missing detection the 12-10 wedge
/// probe needed (the object-side guard family above only catches
/// double handoffs, not one-sided overflows).
pub(crate) const REDZONE_MAGIC: u64 = 0xB5_1D_D1E_5_0000_00B5;
pub(crate) const REDZONE_SIZE: usize = 8;

#[inline]
pub(crate) fn slub_on() -> bool {
    match SLUB_ON.load(core::sync::atomic::Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = crate::cmdline::get_param("slub_debug").is_some();
            SLUB_ON.store(if on { 1 } else { 2 }, core::sync::atomic::Ordering::Relaxed);
            on
        }
    }
}

#[inline]
fn poison_fill(addr: usize, len: usize) {
    if slub_on() {
        super::edges::sa_fill(addr, len, POISON_FREE);
    }
}

#[inline]
fn poison_check(addr: usize, len: usize) {
    if !slub_on() {
        return;
    }
    let mut i = 0usize;
    while i + 4 <= len {
        let w = super::edges::sa_read_u32(addr + i);
        if w != u32::from_ne_bytes([POISON_FREE; 4]) {
            static BAD_N: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
            let n = BAD_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            if n < 8 {
                crate::pr_err!(
                    "slub_debug: write-after-free obj={:#x}+{:#x} word={:#x} (expected fill) — the freed block was written before reuse",
                    addr,
                    i,
                    w
                );
            }
            return;
        }
        i += 4;
    }
}

pub fn alloc(size: usize, align: usize) -> *mut u8 {
    if size == 0 || size > SMALL_MAX || align > SMALL_MAX {
        return core::ptr::null_mut();
    }
    let (heap_start, _heap_end) = crate::mm::buddy_allocator::GLOBAL_ALLOCATOR.heap_bounds();
    if heap_start == 0 {
        return core::ptr::null_mut(); // heap not up yet
    }
    let ci = class_of(size, align);

    // Interrupt context NEVER touches a magazine row (106th
    // restructure): rows are only ever mutated inside task-context
    // preempt-off windows whose IRQs stay ENABLED, so an IRQ-context
    // alloc that popped a row would race an interrupted task-context
    // access on the same cpu. The class lock (irqsave) serializes
    // everything the locked body touches, and the refill below only
    // fills the CURRENT cpu's row — an irq-context refill would write
    // the interrupted task's row concurrently with its own pop. So the
    // irq-context arm serves ONE object under the lock and returns,
    // no row interaction at all.
    if crate::interrupt::preempt::in_interrupt() {
        let cache = &CACHES[ci];
        let _g = cache.lock.lock_irqsave();
        let _aw = crate::debug::allocwatch::guard(
            crate::debug::allocwatch::SITE_SMALL_ALLOC,
            ci as u8,
        );
        let p = alloc_locked(ci, heap_start);
        drop(_aw);
        drop(_g);
        cache.lock_holds.fetch_add(1, Ordering::Relaxed);
        return p;
    }

    // Fast path: pop from THIS CPU's magazine. The preempt guard (106th)
    // disables preemption for exactly the closure body and reads cpu_id
    // inside the window — the task cannot be migrated between the read
    // and the row access, while IRQs stay enabled (interrupt-context
    // allocs are routed above, so an IRQ can interrupt but never race
    // the row access). Before the 106th this was a CpuLocal::with
    // irq-off window: ~46M cli/sti pairs per boot on the fast paths
    // alone, a top deferred-PMI (`enable_irq+0x1d`) sample producer.
    //
    if let Some(ptr) = MAGAZINES
        .with_preempt(|mut row| {
            let mag = &mut row[ci];
            if mag.len > MAG_DEPTH {
                bug_magazine_depth(ci, mag.len);
            }
            (mag.len > 0).then(|| {
                mag.len -= 1;
                mag.buf[mag.len]
            })
        })
        .flatten()
    {
        poison_check(ptr as usize, CLASSES[ci]);
        redzone_check(ptr as usize, ci);
        return ptr as *mut u8;
    }

    // Slow path: ONE class-lock hold refills the magazine in batch and
    // returns the first object. The irqsave guard has IF=0 + preemption
    // disabled; the nested magazine access below uses the preempt form
    // (preempt_count nesting is plain arithmetic under the already-IF=0
    // section) and its re-entry tripwire is vacuous here — no outer
    // window is live (the fast-path guard closed before we locked).
    let cache = &CACHES[ci];
    let mut first: *mut u8 = core::ptr::null_mut();
    let _g = cache.lock.lock_irqsave();
    // rux:allocwatch (retired dfx=allocwatch): cross-CPU holder stamp (frozen-holder naming; the
    // holder's own tick is dead at IF=0 — see debug/allocwatch.rs) + the
    // section-duration meter (lb268: one bounded section held 300 ms of
    // real KVM execution — name the cost class).
    let _aw = crate::debug::allocwatch::guard(
        crate::debug::allocwatch::SITE_SMALL_ALLOC,
        ci as u8,
    );
    let _t0 = crate::arch::cpu::read_time();
    let mut refill = |mag: &mut Magazine| -> bool {
        while mag.len < MAG_DEPTH {
            let p = alloc_locked(ci, heap_start);
            if p.is_null() {
                break;
            }
            if first.is_null() {
                first = p;
            } else {
                mag.buf[mag.len] = p as usize;
                mag.len += 1;
            }
        }
        true
    };
    if MAGAZINES.with_preempt(|mut row| refill(&mut row[ci])).is_none() {
        // Interrupt context (routed here by the entry check's race
        // window — an IRQ hit between the check and the lock) or cpu id
        // out of bank range (divergence family): serve one object
        // directly under the lock, no row touched.
        first = alloc_locked(ci, heap_start);
    }
    // rux:allocwatch (retired dfx=allocwatch) section meter (see _t0 above). lock_holds is
    // counted AFTER the guard drops (106th): it is a shared-line RMW —
    // inside the irqsave window it also extended every section's IF=0
    // span; the count itself only needs the section to have happened.
    drop(_aw);
    drop(_g);
    cache.lock_holds.fetch_add(1, Ordering::Relaxed);
    if crate::debug::allocwatch::armed() {
        let d = crate::arch::cpu::read_time().wrapping_sub(_t0);
        let prev = cache.slow_max_cyc.load(Ordering::Relaxed);
        if d > prev {
            cache.slow_max_cyc.store(d, Ordering::Relaxed);
        }
        if d > 25_000_000 {
            cache.slow_over_10ms.fetch_add(1, Ordering::Relaxed);
        }
    }
    first
}

/// The pre-magazine allocation body. Caller holds the class lock.
fn alloc_locked(ci: usize, heap_start: usize) -> *mut u8 {
    let cache = &CACHES[ci];
    let s = CLASSES[ci];
    let fo = first_off(s);
    let st = stride_of(s);
    let objs_per_page: u16 = ((PAGE_SIZE - fo) / st) as u16;

    // 1. Serve from an active page; lazy-skip dead heads.
    //
    // WALK BOUND (the OH allocator-freeze, lb260/lb261): the unlink-skip
    // below re-links around dead pages, but a page-list CYCLE (wild-write
    // corruption: A->B->A with both dead) revisits forever — head=B,
    // then head=B.next=A, then head=A.next=B ... every iteration under
    // the class lock at IF=0, so the holder's own tick dies and the
    // whole machine freezes (os_ds_service t548 held small_alloc class
    // locks for the rest of the boot on both boots; ALLOC-HOLD named
    // it). A legit class list is bounded by the heap's page count — cap
    // the walk at 8192 pages (no legitimate single-class list approaches
    // that); on cap, taint loudly and fall through to a FRESH page
    // (path 2): the corrupt cycle is leaked like every other corrupt
    // page here — "loud beats corrupt", and a leaked cycle beats a
    // frozen machine.
    let mut walked: u32 = 0;
    let mut prev: u32 = 0; // page index of the previous live link point (0 = head)
    let mut cur = cache.head.load(Ordering::Relaxed) as u32;
    while cur != 0 {
        walked += 1;
        if walked > 8192 {
            crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
            cache.walk_cycles.fetch_add(1, Ordering::Relaxed);
            break;
        }
        let page_addr = heap_start + cur as usize * PAGE_SIZE;
        let hdr = hdr_of(page_addr);
        if hdr.magic != HDR_MAGIC || hdr.state != STATE_ACTIVE || hdr.free_count == 0 {
            let next = hdr.next_page;
            if prev == 0 {
                cache.head.store(next as usize, Ordering::Relaxed);
            } else {
                hdr_of(heap_start + prev as usize * PAGE_SIZE).next_page = next;
            }
            cur = next;
            continue;
        }
        let obj = hdr.free_head as usize;
        if obj >= objs_per_page as usize {
            // Corrupt freelist: retire the page (leak it — loud beats corrupt).
            hdr.state = STATE_FULL;
            let next = hdr.next_page;
            if prev == 0 {
                cache.head.store(next as usize, Ordering::Relaxed);
            } else {
                hdr_of(heap_start + prev as usize * PAGE_SIZE).next_page = next;
            }
            cur = next;
            continue;
        }
        // Lying-slot guard, alloc arm: the slot must have been FREE (bit
        // clear). A set bit = the freelist handed out a LIVE slot (cycle —
        // the overlap producer): retire the page like the corrupt arm.
        let pi_cur = cur as usize;
        if let Some((w, m)) = guard_word_bit(pi_cur, obj) {
            if IN_USE_BITS[w].fetch_or(m, Ordering::Relaxed) & m != 0 {
                GUARD_ALLOC_COLLIDE.fetch_add(1, Ordering::Relaxed);
                crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
                hdr.state = STATE_FULL;
                let next = hdr.next_page;
                if prev == 0 {
                    cache.head.store(next as usize, Ordering::Relaxed);
                } else {
                    hdr_of(heap_start + prev as usize * PAGE_SIZE).next_page = next;
                }
                cur = next;
                continue;
            }
        } else {
            GUARD_SKIPPED.fetch_add(1, Ordering::Relaxed);
        }
        let ptr = page_addr + fo + obj * st + REDZONE_SIZE;
        let next_free = super::edges::sa_read_u16(ptr) as usize;
        hdr.free_head = if next_free >= objs_per_page as usize { 0xFFFF } else { next_free as u16 };
        hdr.free_count -= 1;
        if hdr.free_count == 0 {
            hdr.state = STATE_FULL;
            let next = hdr.next_page;
            if prev == 0 {
                cache.head.store(next as usize, Ordering::Relaxed);
            } else {
                hdr_of(heap_start + prev as usize * PAGE_SIZE).next_page = next;
            }
        }
        cache.obj_allocs.fetch_add(1, Ordering::Relaxed);
        return ptr as *mut u8;
    }

    // 2. Create a fresh page from the buddy (raw — no GlobalAlloc recursion).
    let page = crate::mm::buddy_allocator::GLOBAL_ALLOCATOR.alloc_page_raw() as usize;
    if page == 0 {
        return core::ptr::null_mut();
    }
    bmp_set(page, heap_start);
    let pi = ((page - heap_start) / PAGE_SIZE) as u32;
    // Lying-slot guard: fresh page — every slot starts FREE.
    guard_clear_page(pi as usize);
    let hdr = hdr_of(page);
    hdr.magic = HDR_MAGIC;
    hdr.cls = ci as u8;
    hdr.state = STATE_ACTIVE;
    hdr.free_head = 0;
    hdr.free_count = objs_per_page;
    hdr.next_page = cache.head.load(Ordering::Relaxed) as u32;
    cache.head.store(pi as usize, Ordering::Relaxed);
    cache.pages_created.fetch_add(1, Ordering::Relaxed);
    // Freelist chain through the free objects' first u16.
    let mut i = 0usize;
    while i < objs_per_page as usize {
        let val: u16 = if i + 1 >= objs_per_page as usize { 0xFFFF } else { (i + 1) as u16 };
        super::edges::sa_write_u16(page + fo + i * st + REDZONE_SIZE - 2, val);
        i += 1;
    }
    // Serve object 0.
    let ptr = page + fo;
    // Lying-slot guard, alloc arm (object 0 of the fresh page).
    if let Some((w, m)) = guard_word_bit(pi as usize, 0) {
        IN_USE_BITS[w].fetch_or(m, Ordering::Relaxed);
    } else {
        GUARD_SKIPPED.fetch_add(1, Ordering::Relaxed);
    }
    let hdr = hdr_of(page);
    let next_free = super::edges::sa_read_u16(ptr) as usize;
    hdr.free_head = if next_free >= objs_per_page as usize { 0xFFFF } else { next_free as u16 };
    hdr.free_count -= 1;
    if hdr.free_count == 0 {
        hdr.state = STATE_FULL;
        cache.head.store(hdr.next_page as usize, Ordering::Relaxed);
    }
    cache.obj_allocs.fetch_add(1, Ordering::Relaxed);
    poison_check(ptr as usize, s);
    redzone_check(ptr as usize, ci);
    ptr as *mut u8
}

/// Free a small object. Returns false ONLY when the page is not a slab
/// page (the caller then falls through to the buddy free path). Once
/// the bitmap says "slab page", the free is CONSUMED here no matter what:
/// the page holds up to 510 other objects, so a foreign or stale pointer
/// must never reach the buddy (whose page-granular free would hand the
/// live slab page to a second owner). Invalid frees taint and count.

/// slub_debug red-zone validation for the slot that serves `addr` of
/// class `ci`. Called at every handout (alloc_locked + magazine pop):
/// the two 8-byte guards around the object must hold the REDZONE fill;
/// a smashed guard names a live-time write that crossed the object's
/// own size (the over-run face the 12-10 wedge probe lacked).
fn redzone_check(addr: usize, ci: usize) {
    if !slub_on() {
        return;
    }
    let s = CLASSES[ci];
    let rz = REDZONE_MAGIC.to_le_bytes();
    let left = addr - REDZONE_SIZE;
    let right = addr + s;
    let mut bad: Option<(&'static str, u64)> = None;
    for (which, a, len) in [("left", left, REDZONE_SIZE - 2), ("right", right, REDZONE_SIZE)] {
        let w = super::edges::sa_read_u64(a) & ((1u64 << (len * 8)) - 1);
        if w != REDZONE_MAGIC & ((1u64 << (len * 8)) - 1) {
            bad = Some((which, w));
            break;
        }
    }
    if let Some((which, w)) = bad {
        static RZ_N: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        let n = RZ_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if n < 8 {
            crate::pr_err!(
                "slub_debug: red-zone smash ({}) obj={:#x} guard={:#x} (expected {:#x}) — a live write crossed the object's size",
                which,
                addr,
                w,
                REDZONE_MAGIC
            );
            crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
        }
    }
}

/// Repaint both red zones of the slot serving `addr` of class `ci`
/// (free path: the guards start the next tenancy fresh).
fn redzone_fill(addr: usize, ci: usize) {
    if !slub_on() {
        return;
    }
    let s = CLASSES[ci];
    let bytes = REDZONE_MAGIC.to_le_bytes();
    let left = addr - REDZONE_SIZE;
    let right = addr + s;
    {
        let mut i = 0usize;
        while i < REDZONE_SIZE - 2 {
            super::edges::sa_write_u16(left + i, u16::from_le_bytes([bytes[i], bytes[i + 1]]));
            i += 2;
        }
    }
    {
        let mut i = 0usize;
        while i < REDZONE_SIZE {
            super::edges::sa_write_u16(right + i, u16::from_le_bytes([bytes[i], bytes[i + 1]]));
            i += 2;
        }
    }
}

pub fn free(addr: usize) -> bool {
    let (heap_start, heap_end) = crate::mm::buddy_allocator::GLOBAL_ALLOCATOR.heap_bounds();
    if heap_start == 0 || addr < heap_start || addr >= heap_end {
        return false;
    }
    if !is_slab_ptr(addr, heap_start) {
        return false;
    }
    let page = addr & !(PAGE_SIZE - 1);
    // Pre-lock peek only to pick the class/magazine bin; everything is
    // re-validated under the lock at flush time (the page may have been
    // emptied, reclaimed and re-created as a different class between
    // the reads — the re-check catches that).
    let peek = hdr_of(page);
    let ci_guess = peek.cls as usize;
    if ci_guess >= CLASSES.len() {
        // Header garbage (transient or corrupt): consume, taint.
        crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
        return true;
    }
    // slub_debug: fill the freed object with POISON_FREE before it
    // parks in a magazine or freelist — the handout-time check then
    // names any write that touched the dead object. The red zones of
    // the slot are REPAINTED too: a crossing that smashed them while
    // the object was live is erased here, but the crossing that happens
    // AFTER this free is caught at the handout check (write-after-free
    // report) — both faces of the overflow family are covered.
    poison_fill(addr, CLASSES[ci_guess]);
    redzone_fill(addr, ci_guess);

    // Interrupt context never touches a row (106th restructure — see
    // alloc()'s routing comment): the screen-then-push below runs in a
    // preempt-off window with IRQs ENABLED, so an irq-context push
    // would race an interrupted task-context access on the same cpu.
    // Flush this one entry directly through the locked body.
    if crate::interrupt::preempt::in_interrupt() {
        flush_batch(core::slice::from_ref(&addr), ci_guess, heap_start);
        return true;
    }

    // Fast path: screen the pointer against the page header INSIDE the
    // CpuLocal preempt window (106th: preempt-off, IRQs enabled — the
    // fresh magic/cls read, alignment and free_count head room are the
    // same advisory screen as before; the flush re-validates under the
    // class lock), then push into THIS CPU's magazine. Anything the
    // locked body would consume-and-taint is routed there instead — a
    // bad pointer must never park in a magazine, because a later alloc
    // pop on this CPU would hand it out as a live object.
    enum Step {
        Pushed,
        SnapFlush { snap: [usize; MAG_DEPTH], n: usize },
        Locked,
    }
    let step = MAGAZINES
        .with_preempt(|mut row| {
            let s = CLASSES[ci_guess];
            let fo = first_off(s);
            let objs_per_page = (PAGE_SIZE - fo) / s;
            let off = addr - page - fo;
            let h = hdr_of(page); // re-read under IF=0: another CPU may have
            // changed the header since the peek; the flush re-validates
            // under the class lock regardless.
            let screen = h.magic == HDR_MAGIC
                && h.cls as usize == ci_guess
                && addr != page
                && off % s == 0
                && off / s < objs_per_page
                && (h.free_count as usize) < objs_per_page;
            if !screen {
                return Step::Locked;
            }
            let mag = &mut row[ci_guess];
            if mag.len < MAG_DEPTH {
                mag.buf[mag.len] = addr;
                mag.len += 1;
                return Step::Pushed;
            }
            // Magazine full: snapshot the whole row out under THIS
            // window (the guard ends with the closure — no row pointer
            // survives it), then flush the snapshot and push addr
            // after — the batch flush below empties the row, so the
            // push always has room. A length past the depth is a
            // corrupted row, not a full one.
            if mag.len > MAG_DEPTH {
                bug_magazine_depth(ci_guess, mag.len);
            }
            let mut snap: [usize; MAG_DEPTH] = [0; MAG_DEPTH];
            let mut n = 0usize;
            while mag.len > 0 {
                mag.len -= 1;
                snap[n] = mag.buf[mag.len];
                n += 1;
            }
            Step::SnapFlush { snap, n }
        })
        .unwrap_or(Step::Locked); // cpu id out of bank range or refused re-entry
    match step {
        Step::Pushed => return true,
        Step::SnapFlush { snap, n } => {
            flush_batch(&snap[..n], ci_guess, heap_start);
            // Push addr into the (now empty) row. A FRESH preempt
            // window reads cpu_id again: the task may have been
            // preempted and migrated during the flush, and must not
            // touch a stale row. An interrupt-context free that ran
            // meanwhile is routed to flush_batch (never a row), so the
            // row can only hold FEWER than MAG_DEPTH entries — the
            // check still guards; the locked fallback covers the
            // impossible rest.
            let pushed = MAGAZINES
                .with_preempt(|mut row| {
                    let mag = &mut row[ci_guess];
                    (mag.len < MAG_DEPTH).then(|| {
                        mag.buf[mag.len] = addr;
                        mag.len += 1;
                    })
                })
                .unwrap_or(None);
            if pushed.is_none() {
                flush_batch(core::slice::from_ref(&addr), ci_guess, heap_start);
            }
            return true;
        }
        Step::Locked => {}
    }
    // Screen failed or cpu id out of range: the pre-magazine locked
    // body (consume-and-taint semantics preserved exactly).
    flush_batch(core::slice::from_ref(&addr), ci_guess, heap_start);
    true
}

/// The pre-magazine free body (validation + push to page freelist +
/// empty-page reclaim), run for a BATCH of same-class entries under ONE
/// class-lock hold (the snapshot's per-entry locking made the flush as
/// lock-heavy as the pre-magazine path; the batch is the actual
/// amortization). Empty pages are unlinked and marked reclaimed under
/// the lock, then returned to the buddy AFTER the guard drops — the
/// buddy free never runs inside the class lock (pre-magazine behavior).
/// Every entry is CONSUMED by the slab layer no matter what (returns
/// nothing, always accounted); invalid entries taint.
fn flush_batch(entries: &[usize], ci: usize, heap_start: usize) {
    let cache = &CACHES[ci];
    let s = CLASSES[ci];
    let fo = first_off(s);
    let objs_per_page = (PAGE_SIZE - fo) / s;
    let mut ret: [usize; MAG_DEPTH + 1] = [0; MAG_DEPTH + 1]; // pages to buddy-free after unlock
    let mut nret = 0usize;
    let _g = cache.lock.lock_irqsave();
    // rux:allocwatch (retired dfx=allocwatch): cross-CPU holder stamp (see debug/allocwatch.rs).
    let _aw = crate::debug::allocwatch::guard(
        crate::debug::allocwatch::SITE_SMALL_ALLOC,
        ci as u8,
    );
    for &addr in entries {
        let page = addr & !(PAGE_SIZE - 1);
        let hdr = hdr_of(page);
        if hdr.magic != HDR_MAGIC || hdr.cls as usize != ci {
            // Reclaimed/re-created under us — no valid object can exist.
            crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
            continue;
        }
        let off = addr - page - fo;
        if addr == page || off % s != 0 || off / s >= objs_per_page {
            // Foreign/misaligned pointer into a live slab page: consume
            // it — the buddy free would destroy the page's 500-odd
            // neighbours.
            crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
            continue;
        }
        if hdr.free_count as usize >= objs_per_page {
            // Double free — refuse, but consume it (do not also
            // buddy-free).
            crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
            continue;
        }
        // Lying-slot guard, free arm: the slot must currently be LIVE
        // (bit set — a magazine-resident deferred free keeps its bit set
        // until this flush). A clear bit = double/foreign free of a slot
        // already on the freelist: linking it again would cycle the
        // freelist and hand the slot to a second owner. Refuse, consume,
        // taint, count.
        let pi_f = ((page - heap_start) / PAGE_SIZE) as usize;
        let obj_f = off / s;
        if let Some((w, m)) = guard_word_bit(pi_f, obj_f) {
            if IN_USE_BITS[w].fetch_and(!m, Ordering::Relaxed) & m == 0 {
                GUARD_REFUSED.fetch_add(1, Ordering::Relaxed);
                crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
                continue;
            }
        } else {
            GUARD_SKIPPED.fetch_add(1, Ordering::Relaxed);
        }
        super::edges::sa_write_u16(addr, hdr.free_head);
        hdr.free_head = (off / s) as u16;
        hdr.free_count += 1;
        cache.obj_frees.fetch_add(1, Ordering::Relaxed);

        if hdr.free_count as usize == objs_per_page {
            // Page empty: physically unlink (walk from head) and mark it
            // reclaimed under the class lock, so no other CPU can be
            // mid-scan on this page; the buddy free itself runs after
            // the unlock below. A later batch entry on this page cannot
            // exist here — its slot would be un-accounted, so the page
            // could not have reached free_count == objs_per_page.
            let pi = ((page - heap_start) / PAGE_SIZE) as u32;
            let mut prev: u32 = 0;
            let mut cur = cache.head.load(Ordering::Relaxed) as u32;
            // Cycle cap (see alloc_locked's WALK BOUND — a corrupted
            // list must never loop under the class lock at IF=0).
            let mut steps: u32 = 0;
            while cur != 0 {
                steps += 1;
                if steps > 8192 {
                    crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
                    cache.walk_cycles.fetch_add(1, Ordering::Relaxed);
                    break;
                }
                let a = heap_start + cur as usize * PAGE_SIZE;
                if cur == pi {
                    let next = hdr_of(a).next_page;
                    if prev == 0 {
                        cache.head.store(next as usize, Ordering::Relaxed);
                    } else {
                        hdr_of(heap_start + prev as usize * PAGE_SIZE).next_page = next;
                    }
                    break;
                }
                prev = cur;
                cur = hdr_of(a).next_page;
            }
            hdr.state = STATE_FULL;
            hdr.magic = 0;
            bmp_clear(page, heap_start);
            cache.pages_reclaimed.fetch_add(1, Ordering::Relaxed);
            if nret < ret.len() {
                ret[nret] = page;
                nret += 1;
            }
            continue;
        }
        if hdr.state == STATE_FULL {
            // Became partially free again: relink at the list head.
            hdr.state = STATE_ACTIVE;
            let pi = ((page - heap_start) / PAGE_SIZE) as u32;
            hdr.next_page = cache.head.load(Ordering::Relaxed) as u32;
            cache.head.store(pi as usize, Ordering::Relaxed);
        }
    }
    drop(_aw);
    drop(_g);
    // lock_holds AFTER the window (106th): shared-line RMW out of the
    // IF=0 section — see alloc()'s slow path.
    cache.lock_holds.fetch_add(1, Ordering::Relaxed);
    let mut i = 0usize;
    while i < nret {
        crate::mm::buddy_allocator::GLOBAL_ALLOCATOR.free_page_raw(ret[i] as *mut u8);
        i += 1;
    }
}

/// Leg-16 kernel-heap anatomy: (live small-object bytes, slab pages
/// actually held) in KiB, from the forensic counters — the difference
/// between the two is the packing slack. Object bytes round every live
/// object up to its class size and ignore magazine residency (bounded
/// skew of MAX_CPUS*8*MAG_DEPTH entries); page bytes are exact.
pub fn live_stats_kib() -> (u64, u64) {
    let mut obj_bytes: u64 = 0;
    let mut pages: u64 = 0;
    for ci in 0..8 {
        let c = &CACHES[ci];
        let a = c.obj_allocs.load(Ordering::Relaxed) as i64;
        let f = c.obj_frees.load(Ordering::Relaxed) as i64;
        let live = (a - f).max(0) as u64;
        obj_bytes += live * CLASSES[ci] as u64;
        pages += c
            .pages_created
            .load(Ordering::Relaxed)
            .saturating_sub(c.pages_reclaimed.load(Ordering::Relaxed)) as u64;
    }
    (obj_bytes / 1024, pages * 4)
}

/// Leg-16 census peek: dump the first two qwords of up to `per_page`
/// objects from each active page of class `ci` (raw UART, allocation-
/// free). Object headers carry vtables/magic/locks that identify the
/// owning type — the census counts say WHICH CLASS holds the heap, this
/// says WHICH TYPE fills the class. Caller must not hold the class lock.
/// rux:allocwatch (retired dfx=allocwatch) probe: per-class slow-path section durations (max ms
/// and count of sections >10 ms) — separates a genuinely long section
/// from a stale stamp. Reset on read.
pub fn audit_section_peek() -> [(u64, u64); 8] {
    let mut out = [(0u64, 0u64); 8];
    for (i, c) in CACHES.iter().enumerate() {
        out[i] = (
            c.slow_max_cyc.load(Ordering::Relaxed),
            c.slow_over_10ms.load(Ordering::Relaxed),
        );
    }
    out
}

/// rux:allocwatch (retired dfx=allocwatch) probe: live lock-word state of every class lock
/// (bit i = CACHES[i] held at sample time). A sample is not a snapshot;
/// the caller filters transients (see debug/allocwatch.rs STUCK detection
/// — a bit set at every tick for >1 s with no matching holder stamp is
/// a stuck/corrupt lock word, the wild-write producer's freeze face).
pub fn audit_class_locks() -> u8 {
    let mut m = 0u8;
    for (i, c) in CACHES.iter().enumerate() {
        if c.lock.is_locked() {
            m |= 1 << i;
        }
    }
    m
}

pub fn census_peek(ci: usize, per_page: usize) {
    use crate::debug::taskdump::{taskdump_dec, taskdump_raw_line};
    if ci >= CLASSES.len() {
        return;
    }
    let (heap_start, _heap_end) =
        crate::mm::buddy_allocator::GLOBAL_ALLOCATOR.heap_bounds();
    if heap_start == 0 {
        return;
    }
    let cache = &CACHES[ci];
    let s = CLASSES[ci];
    let fo = first_off(s);
    let objs = (PAGE_SIZE - fo) / s;
    // Header HISTOGRAM over up to 32 active pages (the first run's
    // 8x8 sample hit mostly-free head pages): count DISTINCT first-qword
    // values — a handful of dominant values = the type population.
    // Buffer-then-print (leg rule: no UART under locks).
    let mut vals: [u64; 24] = [0; 24];
    let mut counts: [u64; 24] = [0; 24];
    let mut nvals = 0usize;
    let mut seen_total: u64 = 0;
    let _g = cache.lock.lock_irqsave();
    // rux:allocwatch (retired dfx=allocwatch): cross-CPU holder stamp (see debug/allocwatch.rs).
    let _aw = crate::debug::allocwatch::guard(
        crate::debug::allocwatch::SITE_SMALL_ALLOC,
        ci as u8,
    );
    let mut page = cache.head.load(Ordering::Relaxed) as u32;
    let mut pages = 0usize;
    while page != 0 && pages < 32 {
        let page_addr = heap_start + page as usize * PAGE_SIZE;
        let hdr = hdr_of(page_addr);
        if hdr.magic != HDR_MAGIC || hdr.state != STATE_ACTIVE {
            break;
        }
        // Sample from the TOP of the page (most recently allocated
        // slots sit past the freelist churn) and only slots that look
        // populated.
        let mut i = 0usize;
        while i < objs && i < per_page.max(16) {
            // SAFETY: live slab page of this class; slot in bounds.
            let p = page_addr + fo + i * stride_of(s) + REDZONE_SIZE;
            let a0 = super::edges::sa_read_u64(p);
            if a0 != 0 {
                let mut k = 0usize;
                while k < nvals {
                    if vals[k] == a0 {
                        counts[k] += 1;
                        break;
                    }
                    k += 1;
                }
                if k == nvals && nvals < vals.len() {
                    vals[nvals] = a0;
                    counts[nvals] = 1;
                    nvals += 1;
                }
                seen_total += 1;
            }
            i += 1;
        }
        page = hdr.next_page;
        pages += 1;
    }
    drop(_g);
    taskdump_raw_line(b"PEEK c");
    taskdump_dec(s as u64);
    taskdump_raw_line(b" sampled=");
    taskdump_dec(seen_total);
    taskdump_raw_line(b" distinct=");
    taskdump_dec(nvals as u64);
    taskdump_raw_line(b"\n");
    let mut k = 0usize;
    while k < nvals {
        taskdump_raw_line(b"  hdr ");
        taskdump_dec(vals[k]);
        taskdump_raw_line(b" x");
        taskdump_dec(counts[k]);
        taskdump_raw_line(b"\n");
        k += 1;
    }
}

/// Leg-17 census peek v3: STRUCTURAL classification of class `ci`
/// slots. The v2 histogram showed the c1024 population is pointer-first
/// heterogeneous (every first qword unique), so value histograms cannot
/// name it — this buckets slots by layout signatures instead (raw UART,
/// allocation-free, count-under-lock then print):
///   mm-arc    : a0<=4096 (strong) && a1<=4096 (weak) && a2<2^24 (pgd)
///               — ArcInner<MmStruct> { strong, weak, MmStruct{pgd..} }
///   vma-node  : (a0==0 || kheap) && u16 len@+10 in 1..=11 && userva
///               at +16 — BTree node { parent, parent_idx, len, keys }
///               with VirtAddr keys (VmaManager tree)
///   work-tag  : high-32 of a1 == 0x4b524f57 ("WORK" — the dominant
///               c256 record family from the sc238 census)
///   userva/kheap/small-first : first-qword range buckets
pub fn census_peek3(ci: usize) {
    use crate::debug::taskdump::{taskdump_dec, taskdump_raw_line};
    if ci >= CLASSES.len() {
        return;
    }
    let (heap_start, _heap_end) =
        crate::mm::buddy_allocator::GLOBAL_ALLOCATOR.heap_bounds();
    if heap_start == 0 {
        return;
    }
    let cache = &CACHES[ci];
    let s = CLASSES[ci];
    let fo = first_off(s);
    let objs = (PAGE_SIZE - fo) / s;

    #[inline]
    fn is_kheap(a: u64) -> bool {
        // x86_64 linear map (PAGE_OFFSET 0xffff8880_00000000). The
        // constants hold for the launcher-line target; other arches
        // simply classify fewer slots.
        a >= 0xffff_8880_0000_0000
    }
    #[inline]
    fn is_userva(a: u64) -> bool {
        (0x0000_7f00_0000_0000..0x0000_8000_0000_0000).contains(&a)
    }

    let (mut n_arc, mut n_vma, mut n_work) = (0u64, 0u64, 0u64);
    let (mut n_uv, mut n_kh, mut n_sm, mut n_ot) = (0u64, 0u64, 0u64, 0u64);
    let mut total: u64 = 0;
    let _g = cache.lock.lock_irqsave();
    // rux:allocwatch (retired dfx=allocwatch): cross-CPU holder stamp (see debug/allocwatch.rs).
    let _aw = crate::debug::allocwatch::guard(
        crate::debug::allocwatch::SITE_SMALL_ALLOC,
        ci as u8,
    );
    let mut page = cache.head.load(Ordering::Relaxed) as u32;
    let mut pages = 0usize;
    while page != 0 && pages < 32 {
        let page_addr = heap_start + page as usize * PAGE_SIZE;
        let hdr = hdr_of(page_addr);
        if hdr.magic != HDR_MAGIC || hdr.state != STATE_ACTIVE {
            break;
        }
        let mut i = 0usize;
        while i < objs {
            // SAFETY: live slab page of this class; slot in bounds.
            let p = page_addr + fo + i * stride_of(s) + REDZONE_SIZE;
            let a0 = super::edges::sa_read_u64(p);
            let a1 = super::edges::sa_read_u64(p + 8);
            let a2 = super::edges::sa_read_u64(p + 16);
            if a0 == 0 && a1 == 0 && a2 == 0 {
                i += 1;
                continue;
            }
            total += 1;
            // BTree node length: u16 at +10 (parent 8B, parent_idx u16).
            let blen = super::edges::sa_read_u16(p + 10) as u64;
            if a0 <= 4096 && a1 <= 4096 && a2 != 0 && a2 < (1 << 24) {
                n_arc += 1;
            } else if (a0 == 0 || is_kheap(a0)) && (1..=11).contains(&blen) && is_userva(a2) {
                n_vma += 1;
            } else if (a1 >> 32) == 0x4b52_4f57 {
                n_work += 1;
            } else if is_userva(a0) {
                n_uv += 1;
            } else if is_kheap(a0) {
                n_kh += 1;
            } else if a0 <= 64 {
                n_sm += 1;
            } else {
                n_ot += 1;
            }
            i += 1;
        }
        page = hdr.next_page;
        pages += 1;
    }
    drop(_g);
    taskdump_raw_line(b"PEEK3 c");
    taskdump_dec(s as u64);
    taskdump_raw_line(b": n=");
    taskdump_dec(total);
    taskdump_raw_line(b" mmArc=");
    taskdump_dec(n_arc);
    taskdump_raw_line(b" vmaNode=");
    taskdump_dec(n_vma);
    taskdump_raw_line(b" work=");
    taskdump_dec(n_work);
    taskdump_raw_line(b" uv=");
    taskdump_dec(n_uv);
    taskdump_raw_line(b" kh=");
    taskdump_dec(n_kh);
    taskdump_raw_line(b" small=");
    taskdump_dec(n_sm);
    taskdump_raw_line(b" other=");
    taskdump_dec(n_ot);
    taskdump_raw_line(b"\n");
}

/// One-line census for the ALLOCTHROW dump (raw UART, allocation-free).
pub fn census_line() {
    use crate::debug::taskdump::{taskdump_dec, taskdump_raw_line};
    taskdump_raw_line(b"SMALLALLOC cls objs-alloc objs-free pages-made pages-reclaimed\n");
    for ci in 0..8 {
        let c = &CACHES[ci];
        let a = c.obj_allocs.load(Ordering::Relaxed);
        let f = c.obj_frees.load(Ordering::Relaxed);
        if a == 0 && f == 0 {
            continue;
        }
        taskdump_raw_line(b" c");
        taskdump_dec(CLASSES[ci] as u64);
        taskdump_raw_line(b" a=");
        taskdump_dec(a as u64);
        taskdump_raw_line(b" f=");
        taskdump_dec(f as u64);
        taskdump_raw_line(b" made=");
        taskdump_dec(c.pages_created.load(Ordering::Relaxed) as u64);
        taskdump_raw_line(b" recl=");
        taskdump_dec(c.pages_reclaimed.load(Ordering::Relaxed) as u64);
        taskdump_raw_line(b" locks=");
        taskdump_dec(c.lock_holds.load(Ordering::Relaxed) as u64);
        taskdump_raw_line(b"\n");
    }
}
