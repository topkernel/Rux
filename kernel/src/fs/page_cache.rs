#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Page Cache — per-inode file data cache layering on top of bio block cache.
//!
//! Caches 4KB file data pages keyed by ((fs_id, inode_number), page_index).
//! The fs_id component (review 5.3: 页缓存键 ino:u32 截断/跨文件系统串页)
//! separates inodes of different filesystem instances that would otherwise
//! collide on the same small inode number.
//! Reduces disk I/O for repeated reads and enables read-ahead population.
//!
//! Pages are allocated from the zone allocator as physical page frames,
//! placed on LRU_INACTIVE_FILE for proper reclaim integration.  Eviction
//! walks the LRU list in access-recency order, not BTreeMap key order.
//!
//! Physical pages are accessed through the linear mapping (phys_to_virt),
//! not through identity mapping, since the kernel only identity-maps a
//! small region around the kernel image.
//!
//! LOCKING (pcache Option B stage 1, perf-report 8.10.27/8.10.28 — the
//! fdtable lever-B shape, 8.10.22, applied to the inode map). The old
//! shape was ONE global `Spinlock<BTreeMap<u64, InodePageCache>>`: every
//! fault paid the global lock acquire + two BTreeMap walks, and under the
//! cold-start load phase (100MB of libs faulted page-by-page on 4 CPUs,
//! thousands of distinct inodes) every fault serialized on that lock.
//! Now:
//!
//! - **Global lookup is lock-free.** The inode map is a fixed-capacity
//!   open-addressed slot table (`slots: [PcSlot; PC_TABLE_CAP]`, linear
//!   probing on the mixed cache_key). Readers take NO lock: with irqs off
//!   they claim their CPU's reader bank (SeqCst RMW), probe the slots
//!   (Acquire loads), claim a strong count on the found entry, and drop
//!   the bank. CPU ids outside the bank range serialize through
//!   `slow_read` (the r8final discipline).
//! - **Per-inode lock.** Each `InodePageCache` carries its own
//!   `Spinlock<BTreeMap<u64, CachedPage>>` — the guard is the &mut access
//!   to the map and every CachedPage field — so cross-INODE fault
//!   contention is zero (the load phase faults many files at once; within
//!   one inode the faults serialize on the VFS/mm side anyway). The
//!   leg-54 locked-plain state-op discipline (86a458f9) transfers
//!   verbatim to the per-inode lock: pin/unpin/count/release helpers are
//!   plain accesses valid only under the owning entry's lock; read-only
//!   scan sites keep atomic loads (`dirty` is always touched through
//!   atomic ops and never here).
//! - **Writers serialize on `wlock`** (entry insert/remove, eviction,
//!   table iteration — rare and unchanged in shape from the old global
//!   lock): `wlock → per-inode` nesting ONLY, never the reverse
//!   (put-style paths drop the per-inode lock before taking wlock to
//!   re-verify emptiness). No allocation ever runs under either lock
//!   (R-WRITESTORM-1: the reclaim slowpath reaches shrink → wlock).
//! - **Whole-entry removal parks and drains** exactly like
//!   FdTable.retired (8.10.22): the slot is tombstoned under wlock, the
//!   slot's reference is parked in `retired`, and the drop happens only
//!   after a drain observes every reader bank at zero (SeqCst fence +
//!   Acquire scans + slow_read held across the take). A reader that
//!   already claimed the entry keeps it alive via its strong count; a
//!   reader that loads the tombstone sees a miss and re-fills from disk
//!   (the pages map was empty — that is WHY the entry was removed).
//!   A false miss is always safe: the miss path re-reads the file and
//!   `insert` dedups against the live entry.

use crate::arch::mm::{phys_to_virt, PhysAddr};
use crate::mm::lru;
use crate::mm::page_alloc::{alloc_page, alloc_page_batch, free_page};
use crate::mm::page_desc::{page_desc, pfn_to_page_mut, Page, PageFlag, PageType};
use crate::mm::pglist::{first_online_node, LRU_INACTIVE_FILE};
use crate::mm::zone::{GfpFlags, ZoneType};
use crate::mm::{pfn_to_phys, PAGE_SIZE};
use crate::sync::spinlock::{Spinlock, SpinlockGuard};
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Minimum cached pages across all inodes (8192 x 4KB = 32MB).
///
/// Was the WHOLE cap (a fixed `MAX_CACHED_PAGES = 8192`): smaller than one
/// Ubuntu binary's text+data working set, so every exec/read cycle
/// re-fetched from disk and a 10MB sequential read thrashed the LRU 5x
/// over. It is now the FLOOR of the dynamic cap below.
const MIN_CACHED_PAGES: usize = 8192;

/// Fraction of managed RAM the page cache may occupy before inserts evict
/// (soft cap — see `max_cached_pages`).
///
/// The fixed 32MB cap was the OH `.so`-load thrash: the image's shared
/// libraries alone are gigabytes, so with ~580 tasks faulting libraries
/// EVERY fault was a cache miss + eviction + disk refetch + ext4 big-lock
/// round trip, and measured ~1.5 s per fault (`SA:3002 OpenSo 802166ms`).
/// Linux scales the page cache to reclaimable memory; Rux now caps it at
/// half of managed RAM (reclaim still shrinks it below watermark via
/// `shrink`, so user allocations keep headroom).
const PAGE_CACHE_CAP_RAM_DIVISOR: usize = 2;

/// Cached dynamic cap (0 = not computed yet). Computed lazily on first
/// use; falls back to `MIN_CACHED_PAGES` before zone init.
static PAGE_CACHE_CAP: AtomicUsize = AtomicUsize::new(0);

/// Soft cap on total cached pages: half of managed RAM, at least 32MB.
///
/// Computed once (atomic compare-exchange); before the zone system is up
/// the old fixed floor applies. Reads managed pages from all initialized
/// zones — no allocation, no locks, safe from any insert path.
#[inline]
fn max_cached_pages() -> usize {
    let cached = PAGE_CACHE_CAP.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    let mut total = 0usize;
    if let Some(node) = first_online_node() {
        for zt in [ZoneType::ZoneNormal, ZoneType::ZoneDma32, ZoneType::ZoneDma] {
            if let Some(zone) = node.zone(zt) {
                if zone.is_initialized() {
                    total += zone.managed_pages();
                }
            }
        }
    }
    if total == 0 {
        return MIN_CACHED_PAGES; // zones not up yet — old fixed cap
    }
    let cap = core::cmp::max(total / PAGE_CACHE_CAP_RAM_DIVISOR, MIN_CACHED_PAGES);
    let _ = PAGE_CACHE_CAP.compare_exchange(0, cap, Ordering::AcqRel, Ordering::Acquire);
    PAGE_CACHE_CAP.load(Ordering::Relaxed)
}

/// Page-cache observability counters (Rux extension, /proc/meminfo
/// `PageCacheOps:` line). Cheap relaxed atomics on the insert/evict paths;
/// the point is ratio visibility on OH boots (hits vs misses vs evictions
/// under the real service mixture).
static STAT_HITS: AtomicU64 = AtomicU64::new(0);
static STAT_MISSES: AtomicU64 = AtomicU64::new(0);
static STAT_EVICTIONS: AtomicU64 = AtomicU64::new(0);
static STAT_DEMOTIONS: AtomicU64 = AtomicU64::new(0);
/// Re-entrancy gate for shrink_reclaim's dirty-flush I/O (see there).
static WRITEBACK_GUARD: AtomicBool = AtomicBool::new(false);
/// Slot-table degradation counter: inserts refused because the probe
/// found no free slot. Correctness is never affected (the page is simply
/// not cached; the caller re-reads from disk next time); a non-zero count
/// on a standard boot names a workload with more live inodes than
/// PC_TABLE_CAP and is worth resizing the table for.
static PC_TABLE_FULL: AtomicUsize = AtomicUsize::new(0);
/// Drain give-up counter (fdtable parity, 8.10.22): a drain that could
/// not observe all reader banks at zero within its spin budget defers the
/// retired drop to the next writer. Correctness is never affected.
static PC_DRAIN_DEFERS: AtomicUsize = AtomicUsize::new(0);

// ==================== falloc-wedge census (2026-11-16) ====================
//
// The fallocate05/06 wedge census: under the mkfs/fill cache balloon the
// reclaim holder spun minutes in shrink_reclaim with 243k clean-looking
// LRU pages and zero evictions — the SP-7 pattern (count every skip
// reason so the log names the sticking filter, not "reclaim slow").
// Relaxed fetch_adds on the reclaim/evict paths only; standard boots
// accrue a handful of counts and the OOM-FORENSIC block prints them only
// on the doomed path. These are census counters on the existing forensic
// surfaces (SP-5/SP-7 shape), not a new dfx switch.
//
// shrink_reclaim faces:
pub(crate) static SR_CALLS: AtomicU64 = AtomicU64::new(0);
/// Pages freed by the clean-evict stage (`shrink`) of shrink_reclaim.
pub(crate) static SR_CLEAN_FREED: AtomicU64 = AtomicU64::new(0);
/// Dirty-inode flushes handed to ext4_flush_dirty_inode.
pub(crate) static SR_FLUSH_INODES: AtomicU64 = AtomicU64::new(0);
/// Rounds that found no flushable dirty inode (collect came back empty).
pub(crate) static SR_NO_DIRTY: AtomicU64 = AtomicU64::new(0);
/// WRITEBACK_GUARD re-entry degradations to clean-only.
pub(crate) static SR_GUARD_HITS: AtomicU64 = AtomicU64::new(0);
/// Loop io-claim degradations (reclaim inside loop I/O context defers
/// its writeback — see the re-entry discipline block in shrink_reclaim).
pub(crate) static SR_LOOP_DEFER: AtomicU64 = AtomicU64::new(0);

// ==================== GLOBAL DIRTY ACCOUNTING (falloc-wedge, 2026-11-16) ====
//
// The number of cache frames whose `dirty` bit is set — the
// dirty-balloon watermark's signal (ext4_buffered_write; the reference
// kernel's dirty-page accounting behind dirty_background_threshold).
// Every transition AND every map removal happens under the owning
// entry's per-inode lock, so a global relaxed counter adjusted at each
// of those points is exact: born-dirty inserts, mark_dirty sets, revive
// rewrites, flush_done clears, and the removal of a still-dirty entry
// (its bit dies with it). No new locking: the entry lock already
// serializes every site.
pub(crate) static DIRTY_PAGES: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn dirty_account_transition(page: &CachedPage, new: bool) {
    let old = page.dirty.swap(new, Ordering::AcqRel);
    if old != new {
        if new {
            DIRTY_PAGES.fetch_add(1, Ordering::Relaxed);
        } else {
            DIRTY_PAGES.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Adjust the global for a page REMOVED from its map (under the entry
/// lock): a still-dirty page's bit dies with the entry.
#[inline]
fn dirty_account_removed(page: &CachedPage) {
    if page.dirty.swap(false, Ordering::AcqRel) {
        DIRTY_PAGES.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A write-through path copied new bytes into `page`. A flush that took
/// the frame's dirty bit (see `CachedPage::writeback`) is writing an
/// OLDER copy of the page to the file; when that write lands after this
/// one, only a second write-back of the frame puts these bytes back on
/// disk, so the frame is dirty again (the reference's set_page_dirty on
/// every write into a page under write-back). Without it the frame
/// stayed clean with the new bytes while the file held the stale copy.
#[inline]
fn redirty_if_in_writeback(page: &CachedPage) {
    if page.writeback.load(Ordering::Acquire) {
        dirty_account_transition(page, true);
    }
}

/// Current dirty-frame count (the dirty-balloon watermark signal).
pub fn dirty_pages() -> usize {
    DIRTY_PAGES.load(Ordering::Relaxed)
}

/// Fill source for the batch inserters: a kernel slice (read-ahead fills,
/// staged writes) or USER memory (the buffered-write(2) fast path, BUFW-2X:
/// bytes are copied straight into the fresh frames — ONE copy per page —
/// and the syscall layer's staging buffer with its second copy is skipped).
enum BatchFill<'a> {
    Slice(&'a [u8]),
    /// access_ok-validated user pointer + total length.
    User { ptr: usize, len: usize },
}

impl<'a> BatchFill<'a> {
    #[inline]
    fn len(&self) -> usize {
        match self {
            BatchFill::Slice(b) => b.len(),
            BatchFill::User { len, .. } => *len,
        }
    }
}

/// Outcome of [`PageCache::insert_dirty_user`] — the verdict the per-page
/// buffered-write loop branches on. FAULT must be distinguishable from
/// CONTENTION: a fault ENDS the write (short-write/EFAULT semantics), a
/// contention just re-loops through pin-and-copy.
pub enum DirtyUserOutcome {
    /// Frame installed born-dirty (or a retired squatter revived with the
    /// user page's bytes) — the caller counts the page as copied.
    Installed,
    /// Duplicate fresh entry / table full / OOM — the caller re-loops
    /// through the pin-and-copy path, exactly like `insert_dirty`
    /// returning false.
    Contention,
    /// The user copy faulted before any byte could be counted — the
    /// write stops here.
    Fault,
}
// evict_one skip faces (both the LRU walk and the fallback scan):
/// Candidates skipped: cache pin (ref_count != 0).
pub(crate) static EV_SKIP_PINNED: AtomicU64 = AtomicU64::new(0);
/// Candidates skipped: cache dirty bit set (mmap unflushed stores).
pub(crate) static EV_SKIP_DIRTY: AtomicU64 = AtomicU64::new(0);
/// Candidates skipped: descriptor mapped (PCACHE_RO alias).
pub(crate) static EV_SKIP_MAPPED: AtomicU64 = AtomicU64::new(0);
/// Candidates given their Referenced second chance.
pub(crate) static EV_SECOND_CHANCE: AtomicU64 = AtomicU64::new(0);
/// Pages actually evicted (freed) via the evict paths.
pub(crate) static EV_FREED: AtomicU64 = AtomicU64::new(0);
/// LRU-walk exams that exhausted MAX_SCAN without a verdict.
pub(crate) static EV_SCAN_EXHAUST: AtomicU64 = AtomicU64::new(0);
/// flush_done outcomes: entries whose dirty bit was cleared (written
/// AND at pin 0). The two kept-* faces say why a flushed page stayed
/// dirty — the write failed (kept_fail: the page keeps its only copy)
/// or a mapping still holds the frame (kept_pin: conservative v1).
pub(crate) static FL_CLEARED: AtomicU64 = AtomicU64::new(0);
pub(crate) static FL_KEPT_PIN: AtomicU64 = AtomicU64::new(0);
pub(crate) static FL_KEPT_FAIL: AtomicU64 = AtomicU64::new(0);

/// One compact census line for the OOM-FORENSIC block (same shape as
/// vmscan's VSCAN-CENSUS line).
pub fn pcache_reclaim_census_line() -> alloc::string::String {
    use alloc::format;
    format!(
        "PCACHE-RECLAIM calls={} clean_freed={} flush_inodes={} no_dirty={} guard={} loop_defer={} evict(freed/2nd/pin/dirty/mapped/exhaust)={}/{}/{}/{}/{}/{} fl(clear/pin/fail)={}/{}/{}",
        SR_CALLS.load(Ordering::Relaxed),
        SR_CLEAN_FREED.load(Ordering::Relaxed),
        SR_FLUSH_INODES.load(Ordering::Relaxed),
        SR_NO_DIRTY.load(Ordering::Relaxed),
        SR_GUARD_HITS.load(Ordering::Relaxed),
        SR_LOOP_DEFER.load(Ordering::Relaxed),
        EV_FREED.load(Ordering::Relaxed),
        EV_SECOND_CHANCE.load(Ordering::Relaxed),
        EV_SKIP_PINNED.load(Ordering::Relaxed),
        EV_SKIP_DIRTY.load(Ordering::Relaxed),
        EV_SKIP_MAPPED.load(Ordering::Relaxed),
        EV_SCAN_EXHAUST.load(Ordering::Relaxed),
        FL_CLEARED.load(Ordering::Relaxed),
        FL_KEPT_PIN.load(Ordering::Relaxed),
        FL_KEPT_FAIL.load(Ordering::Relaxed),
    )
}

/// falloc-wedge diagnostic (2026-11-16, bounded — one-shot calls from
/// the WB-WATERMARK print budget only): the top dirty inodes by dirty
/// page count, `fs_id:ino dirty/total`. Identifies WHO owns the dirty
/// balloon when the recovery pass reports shrunk=0. Per-inode iteration
/// capped at 4096 steps (giant inodes report >=4096); full-table slot
/// walk under one wlock — acceptable for a bounded diagnostic, never on
/// a hot path.
pub fn pcache_dirty_histogram() -> alloc::string::String {
    use alloc::format;
    const MAX_INODE_SCAN: usize = 4096;
    const TOP_N: usize = 5;
    let cache = get_page_cache();
    let mut top: [(u64, u64, usize, usize); TOP_N] = [(0, 0, 0, 0); TOP_N];
    let _w = cache.wlock.lock();
    for si in 0..PC_TABLE_CAP {
        let p = cache.slots[si].0.load(Ordering::Acquire);
        if p.is_null() || p as usize == PC_TOMBSTONE_BITS {
            continue;
        }
        // SAFETY: wlock excludes removal; entry alive.
        let entry = crate::fs::edges::raw_ref(p);
        let g = entry.lock.lock();
        let mut dirty_n = 0usize;
        let mut total_n = 0usize;
        let mut stepped = 0usize;
        for (_idx, page) in g.iter() {
            stepped += 1;
            if stepped > MAX_INODE_SCAN {
                break;
            }
            total_n += 1;
            if page.dirty.load(Ordering::Acquire) {
                dirty_n += 1;
            }
        }
        drop(g);
        if dirty_n == 0 {
            continue;
        }
        // Insert into the top-N array (smallest first).
        for k in 0..TOP_N {
            if top[k].2 < dirty_n {
                // Shift the tail right and place.
                let mut m = TOP_N - 1;
                while m > k {
                    top[m] = top[m - 1];
                    m -= 1;
                }
                top[k] = (entry.fs_id, entry.ino, dirty_n, total_n);
                break;
            }
        }
    }
    let mut s = alloc::string::String::from("PCACHE-DIRTY-TOP");
    for t in top.iter() {
        if t.2 > 0 {
            s.push_str(&format!(" {:x}:{}={}/{}", t.0, t.1, t.2, t.3));
        }
    }
    s
}

/// A cached page of file data, backed by a zone-allocated physical page frame.
struct CachedPage {
    /// Physical frame number (allocated from zone allocator).
    pfn: usize,
    /// Reference count counting EXTERNAL pins (get..put windows). Pages are
    /// born at 0 — the cache's own ownership is not counted. (R7-C2: birth
    /// ref 1 with no matching put pinned every page forever, disabling
    /// eviction and making invalidate keep stale data.)
    ref_count: AtomicU32,
    /// Set when invalidate_inode found the page pinned: freed by the final
    /// put() instead of under the reader's feet.
    invalidated: bool,
    /// R14-17: one-shot release latch — put() and the evict/shrink paths
    /// can both reach the release for the same entry; the frame must be
    /// returned to the zone exactly once (the zone dblfree stream).
    released: core::sync::atomic::AtomicBool,
    /// Session 25 (MAP_SHARED writeback): the frame holds stores from a
    /// writable shared mapping that have NOT reached the file yet. Set
    /// conservatively at W-map install time (a writable mapping MAY write;
    /// flushing an unwritten page is harmless I/O), cleared by the
    /// msync/fsync flush. Dirty entries skip eviction — their content
    /// exists nowhere else but the frame.
    dirty: core::sync::atomic::AtomicBool,
    /// A flush took this frame's bytes and its dirty bit, and has not
    /// finished the write-back (the reference's PG_writeback). The frame
    /// is clean and pinned while the staged copy is in flight; a write
    /// that lands in it meanwhile sets the dirty bit again and the next
    /// flush writes the frame a second time. Set only for a frame no
    /// mapping pins: a mapped frame keeps its dirty bit (see
    /// `collect_dirty_range`).
    writeback: core::sync::atomic::AtomicBool,
}

impl CachedPage {
    /// Leg-54 item A (perf-report 8.10.24, sampler page 80473000 = 16.2%
    /// of launcher kernel time): every ref_count / released transition
    /// happens under a cache lock — the CAS-loop atomics were machinery
    /// the lock already subsumed. Since pcache Option B stage 1
    /// (8.10.27) that lock is the ENTRY's per-inode Spinlock (the old
    /// global inodes lock covered these same ops through leg-54). The
    /// STORAGE stays atomic for layout stability; these locked helpers
    /// do plain loads/stores through get_mut, which is sound ONLY while
    /// the owning entry's per-inode lock is held — new sites must keep
    /// that invariant (read-only scan sites elsewhere keep atomic loads;
    /// `dirty` is always touched through atomic ops and never here).
    #[inline]
    fn pin_locked(&mut self) {
        *self.ref_count.get_mut() += 1;
    }
    /// R14-16 floor discipline preserved: a put on an already-zero count
    /// (stale put) returns false and never underflows.
    #[inline]
    fn unpin_locked(&mut self) -> bool {
        let c = self.ref_count.get_mut();
        if *c == 0 {
            return false;
        }
        *c -= 1;
        true
    }
    #[inline]
    fn count_locked(&self) -> u32 {
        self.ref_count.load(Ordering::Relaxed)
    }
    /// Bytes of this frame that have not reached the file: dirty, or
    /// taken by a flush whose write-back is still in flight.
    #[inline]
    fn unwritten(&self) -> bool {
        self.dirty.load(Ordering::Acquire) || self.writeback.load(Ordering::Acquire)
    }
    /// Retired by an invalidate, and not in a flush's hands. A retired
    /// frame whose staged copy a flush is still writing back
    /// (`writeback`) stays retired until the flush is done with it: the
    /// flush's copy holds bytes of the file range the invalidate removed,
    /// and reviving the frame under it would let that write land in a
    /// live page (the stale write-back the ftest01 truncate shape saw).
    #[inline]
    fn retired_revivable(&self) -> bool {
        self.invalidated && !self.writeback.load(Ordering::Acquire)
    }
    /// R14-17 one-shot latch, locked form: true = this caller releases.
    #[inline]
    fn take_released_locked(&mut self) -> bool {
        let r = self.released.get_mut();
        if *r {
            return false;
        }
        *r = true;
        true
    }
}

/// Number of per-CPU reader banks (pcache Option B stage 1). Kernel.toml's
/// SMP ceiling is 4; 8 leaves headroom. A cpu id at or above this bound
/// falls back to the slow-path lock (the r8final discipline — bank
/// selection happens with interrupts off, so the id is stable). Same
/// shape as FdTable's banks (8.10.22).
const PC_READER_BANKS: usize = 8;

/// One per-CPU reader-nesting counter, padded to its own cacheline so
/// the CPUs' counter RMWs never share a line.
#[repr(align(64))]
struct PcReaderBank(core::sync::atomic::AtomicUsize);

/// Fixed-capacity inode-entry slot table (2^15 slots = 256KB of .bss).
/// Load factors in practice are far below 10% (entries live only while
/// their inode has cached pages), so linear-probe chains stay 1-3 slots.
const PC_TABLE_CAP: usize = 32768;
const PC_TABLE_MASK: usize = PC_TABLE_CAP - 1;

/// One open-addressed slot: the Arc<InodePageCache> as a raw pointer.
/// null = never used (probe stop); PC_TOMBSTONE_BITS = entry removed
/// (probe continues — tombstoning instead of nulling keeps the OTHER
/// entries' probe chains intact). Single-word aligned stores, so a
/// lock-free load can never observe a torn value.
struct PcSlot(core::sync::atomic::AtomicPtr<InodePageCache>);

/// Removal sentinel stored in a vacated slot: non-null (probes keep
/// walking), never dereferenced (every deref site checks the bits first).
const PC_TOMBSTONE_BITS: usize = 1;

/// Bound on a lock-free READER probe walk (slots scanned before giving
/// up). Give-up = a miss, which is always safe (re-read + insert dedup);
/// at the load factors this table runs at, real chains are 1-3 slots and
/// the bound is never approached. Writers probe to the first empty slot
/// with no bound — correctness of the dedup depends on it.
const PC_READER_PROBE_MAX: usize = 64;

/// Parked-Arc batch carried out of a wlock section. Eviction may empty
/// entries; their slot references are parked into this fixed array under
/// wlock (Vec push would allocate — never under a pcache lock) and moved
/// into `retired` + drained right after the wlock drops.
const PC_PARK_BATCH: usize = 8;
type PcParkBatch = [Option<Arc<InodePageCache>>; PC_PARK_BATCH];

/// Per-inode page cache: the lock-free lookup unit.
pub(crate) struct InodePageCache {
    /// Identity for the slot-table probe compare (== cache_key). Written
    /// once at construction, never mutated — lock-free readers compare it
    /// inside their claim window.
    key: u64,
    /// Per-inode lock (Option B stage 1): the guard IS the &mut access to
    /// the pages map (every CachedPage field is reached through it — the
    /// leg-54 locked-plain discipline transfers verbatim). Nesting:
    /// `wlock → this` only, never the reverse.
    lock: Spinlock<BTreeMap<u64, CachedPage>>,
    /// Identity of the owning (filesystem, inode) — cache_key is a
    /// non-reversible hash, so reclaim-time writeback (shrink_reclaim)
    /// records the raw inputs here to resolve a live VFS Inode via
    /// icache_lookup and flush dirty entries through the normal
    /// ext4_flush_dirty_inode machinery.
    fs_id: u64,
    ino: u64,
    /// Delayed-allocation EOF watermark (2026-11): the highest byte
    /// offset a buffered write published while its tail pages were still
    /// dirty. The revival guard needs the EXACT EOF — a page-rounded
    /// extent would report 4096 for a 1000-byte appended file and hand
    /// readers three pages of phantom zeros. CAS-max at publish, never
    /// lowered: a stale-high value is always clamped by the surviving
    /// dirty extent at read time (`dirty_tail_eof`), and any prefix of
    /// it that reached writeback is covered by the on-disk size.
    dirty_eof: core::sync::atomic::AtomicU64,
    /// Frames whose dirty bit a flush took and whose write-back has not
    /// ended (`CachedPage::writeback`). A truncate or a punch waits for
    /// zero before it frees blocks and retires pages
    /// (`wait_writeback_idle`).
    writeback: core::sync::atomic::AtomicU32,
}

impl InodePageCache {
    fn new(key: u64, fs_id: u64, ino: u64) -> Self {
        Self {
            key,
            lock: Spinlock::new(BTreeMap::new()),
            fs_id,
            ino,
            dirty_eof: core::sync::atomic::AtomicU64::new(0),
            writeback: core::sync::atomic::AtomicU32::new(0),
        }
    }
}

/// Where a truncate, a punch or a write-and-wait caller sleeps until the
/// write-backs it has to see end (`PageCache::wait_writeback_idle`,
/// `PageCache::wait_all_writeback_idle`); `flush_done` wakes it.
static WRITEBACK_WAIT: crate::process::wait::WaitQueueHead =
    crate::process::wait::WaitQueueHead::new();

/// Frames a flush holds system-wide: the sum of every entry's
/// `writeback` count. sync(2) waits on it: a frame another flush carries
/// is not dirty, so a scan for dirty inodes does not find its file.
static WRITEBACK_FRAMES: AtomicUsize = AtomicUsize::new(0);

/// Can the current context sleep on `WRITEBACK_WAIT`? The test the
/// sleeping mutexes make (`SleepMutex::lock_inner`): a task that holds a
/// spinlock, or no task at all, must not sleep. Such a caller gets no
/// wait from the functions below (they return false) rather than a sleep
/// inside a preempt-disabled section.
fn writeback_wait_possible() -> bool {
    crate::sched::current().is_some() && crate::interrupt::preempt::preempt_count() == 0
}

/// Global page cache, keyed by the combined (fs_id, inode) cache key.
///
/// The inode map is the Option-B slot table; see the module LOCKING note.
pub struct PageCache {
    /// Lock-free inode-entry slot table (readers: bank claim + Acquire
    /// loads; writers: wlock + Release stores).
    slots: [PcSlot; PC_TABLE_CAP],
    /// Per-CPU reader-nesting banks (see `lookup_claimed` for the protocol).
    readers: [PcReaderBank; PC_READER_BANKS],
    /// Writer-side table structure lock: entry publish/remove, eviction,
    /// whole-table iteration. Ordering: wlock → per-inode lock, never
    /// reverse. No allocation under it.
    wlock: Spinlock<()>,
    /// Whole entries removed from the table, parked until a drain can
    /// drop them with no lock-free reader mid-claim (FdTable.retired).
    retired: Spinlock<alloc::vec::Vec<Arc<InodePageCache>>>,
    /// Slow-path exclusion for readers whose cpu id falls outside the
    /// bank range (r8final family); drains hold it across the drop.
    slow_read: Spinlock<()>,
    /// Total number of cached pages (for global limit).
    total_pages: AtomicU32,
}

/// Revive an owned `Arc<InodePageCache>` from a slot pointer loaded under
/// a reader claim (INV-PC-CLAIM): the increment happens while the claim
/// (bank counter or slow_read) blocks the drain that would otherwise free
/// the entry, so the strong count cannot transit zero. The round-1
/// Arc-clone-from-raw shape, specialized to this table's claim protocol.
fn claim_entry_arc(p: *mut InodePageCache) -> Arc<InodePageCache> {
    // INV-PC-CLAIM — p was published by a writer from an owned
    // Arc and the caller's claim keeps it alive across the increment.
    crate::fs::edges::arc_adopt(p)
}

/// Combine (fs_id, ino) into the single u64 map key. Distinct inputs map to
/// distinct keys for all practical purposes (splitmix-style mixing); the
/// fs_id for each filesystem is a stable instance tag (ext4: instance
/// pointer; rootfs/procfs/devfs: their FS_ID_* constants).
#[inline]
fn cache_key(fs_id: u64, ino: u64) -> u64 {
    fs_id.rotate_left(17).wrapping_add(0x9E3779B97F4A7C15) ^ ino.wrapping_mul(0xC2B2AE3D27D4EB4F)
}

/// Convert a physical address to a kernel-virtual pointer via the linear mapping.
#[inline]
fn phys_to_virt_ptr(phys: usize) -> *mut u8 {
    phys_to_virt(PhysAddr::new(phys as u64)).0 as *mut u8
}

/// A byte window over one exclusively-owned page frame (INV-PC-WIN):
/// `phys` names a frame the CALLER owns for this call (zone-allocated,
/// not yet in the cache/map); the window is exactly PAGE_SIZE bytes of
/// the linear map and lives only for the call. The one audited edge in
/// this file for frame fills/copies — the four INV-PC-PAGECOPY sites
/// below route through it.
struct FrameWindow {
    ptr: *mut u8,
}

impl FrameWindow {
    /// INV-PC-WIN construction (the one raw edge).
    #[inline]
    fn from_phys(phys: usize) -> FrameWindow {
        // SAFETY: INV-PC-WIN — linear-map address of a live frame; the
        // pointer is inert until the fill/copy methods (same INV).
        FrameWindow { ptr: phys_to_virt_ptr(phys) }
    }

    /// Fill from a kernel slice, zero the tail (INV-PC-WIN).
    #[inline]
    fn fill_from(&mut self, src: &[u8]) {
        let copy_len = core::cmp::min(src.len(), PAGE_SIZE);
        // INV-PC-WIN — owned frame, PAGE_SIZE window, bounded copy.
        crate::fs::edges::kcopy(self.ptr, 0, src.as_ptr(), 0, copy_len);
        if copy_len < PAGE_SIZE {
            crate::fs::edges::fill_bytes_at(self.ptr, copy_len, 0, PAGE_SIZE - copy_len);
        }
    }

    /// Copy `copy_len` bytes from another frame, zero the tail
    /// (INV-PC-WIN on both frames).
    #[inline]
    fn copy_frame_from(&mut self, src_phys: usize, copy_len: usize) {
        // INV-PC-WIN on both frames — both frames live and owned/locked
        // by the caller's call (the old INV-PC-PAGECOPY argument).
        let src = phys_to_virt_ptr(src_phys) as *const u8;
        if copy_len > 0 {
            crate::fs::edges::kcopy(self.ptr, 0, src, 0, copy_len);
        }
        if copy_len < PAGE_SIZE {
            crate::fs::edges::fill_bytes_at(self.ptr, copy_len, 0, PAGE_SIZE - copy_len);
        }
    }
}

// ==================== Round-5 named page-fill edges ====================
//
// The insert/writeback family's one shared shape: copying bytes into
// the LINEAR MAP of a physical page frame. INV-PC-PAGECOPY: the frame
// is zone-allocated (the caller owns it exclusively until published)
// and the span stays inside PAGE_SIZE by construction at every caller.

/// Copy `src` into the frame at `phys_addr` and zero the tail (the
/// fill-a-fresh-frame shape: min(src.len(), PAGE_SIZE) bytes land, the
/// rest of the frame zeroes).
#[inline]
fn fill_page_from(phys_addr: usize, src: &[u8]) {
    FrameWindow::from_phys(phys_addr).fill_from(src);
}

/// Copy a whole frame from another frame (frame-to-frame revive/refresh).
#[inline]
fn copy_page_page(dst_phys: usize, src_phys: usize, copy_len: usize) {
    FrameWindow::from_phys(dst_phys).copy_frame_from(src_phys, copy_len);
}

/// Copy `n` bytes at kernel `src` into the frame at `pfn`, offset `off`
/// (the partial-span writeback shape). INV-PC-PAGECOPY: off+n <= PAGE_SIZE.
#[inline]
fn copy_into_page(pfn: u64, off: usize, src: *const u8, n: usize) {
    // INV-PC-PAGECOPY — the span is inside one frame by
    // construction at every caller (the cursor arithmetic asserts it).
    let dst = phys_to_virt_ptr(pfn_to_phys(pfn as usize));
    crate::fs::edges::kcopy(dst, off, src, 0, n);
}

/// Exception-table user->frame copy (the DIO insert path). Returns the
/// uncopied tail on fault. INV-PC-PAGECOPY + the uaccess extable
/// primitive's own contract (any user address is sound to pass).
#[inline]
fn copy_user_into_page(pfn: u64, off: usize, user_addr: usize, n: usize) -> usize {
    // INV-PC-PAGECOPY — the frame is this call's private
    // destination; the user source rides the exception-table primitive.
    let dst = phys_to_virt_ptr(pfn_to_phys(pfn as usize));
    crate::fs::edges::copy_from_user_bytes_at(
        crate::fs::edges::kernel_slice_mut_at(dst, off, n),
        user_addr as *const u8,
        0,
    )
}

impl PageCache {
    /// Create a new empty page cache.
    pub const fn new() -> Self {
        Self {
            slots: [const { PcSlot(core::sync::atomic::AtomicPtr::new(core::ptr::null_mut())) };
                PC_TABLE_CAP],
            readers: [const { PcReaderBank(core::sync::atomic::AtomicUsize::new(0)) };
                PC_READER_BANKS],
            wlock: Spinlock::new(()),
            retired: Spinlock::new(alloc::vec::Vec::new()),
            slow_read: Spinlock::new(()),
            total_pages: AtomicU32::new(0),
        }
    }

    // ==================== slot-table primitives ====================

    /// Lock-free global lookup of the inode entry for `key` — the pcache
    /// twin of FdTable::get_file (8.10.22), at fault rate instead of
    /// syscall rate.
    ///
    /// With irqs off for the section, bump this CPU's reader bank (a
    /// SeqCst RMW — aqrl AMO on riscv, locked xadd on x86 — so the claim
    /// is globally visible before the slot loads below execute), probe
    /// the table (Acquire loads — pairs the publisher's Release store so
    /// the entry's fields are visible through the reconstructed Arc),
    /// claim the entry via a strong-count increment, and drop the claim.
    /// The per-inode work happens OUTSIDE the bank window, protected by
    /// the strong count alone.
    ///
    /// SAFETY of the increment (the reason the bank exists): a slot's Arc
    /// is owned by the table while published; any writer that removes it
    /// tombstones the slot, parks the Arc in `retired`, and the drain
    /// drops it only after observing EVERY bank at zero with the
    /// slow-path lock held. A reader can therefore only load a pointer
    /// whose reference is provably alive: either the slot still publishes
    /// it (the table's reference), or the removing writer's drain is
    /// waiting for THIS reader's bank to return to zero before its drop.
    /// The reader's SeqCst claim-before-load and the drain's
    /// SeqCst-fence-then-scan close the store-load ordering hole. The
    /// probe's `(*p).key` compare dereferences the entry for the same
    /// reason it is safe: within the claim window the entry cannot be
    /// freed (its allocation outlives the claim by the drain handshake),
    /// and `key` is write-once before publication.
    ///
    /// A probe that exhausts PC_READER_PROBE_MAX slots or hits the first
    /// empty slot reports a miss. Misses are always safe (the caller
    /// re-fills from disk and `insert` dedups against the live entry);
    /// the bound only bounds irqs-off latency.
    fn lookup_claimed(&self, key: u64) -> Option<Arc<InodePageCache>> {
        let flags = crate::arch::cpu::save_and_disable_irq();
        let cpu = crate::arch::cpu_id() as usize;
        let out = if cpu < PC_READER_BANKS {
            let bank = &self.readers[cpu];
            bank.0.fetch_add(1, Ordering::SeqCst);
            let p = self.probe_slot_ptr(key);
            let out = if !p.is_null() {
                // p is kept alive by the slot or by `retired` until a
                // drain observes all banks zero — our bank claim is
                // exactly what that drain waits for (INV-PC-CLAIM).
                Some(claim_entry_arc(p))
            } else {
                None
            };
            bank.0.fetch_sub(1, Ordering::Release);
            out
        } else {
            // r8final family: cpu id outside the bank range. Serialize
            // with drains through slow_read instead of a bank claim.
            let _slow = self.slow_read.lock_irqsave();
            let p = self.probe_slot_ptr(key);
            if !p.is_null() {
                // Drains hold slow_read across the drop of retired Arcs
                // (see drain_retired), so either the slot or a parked
                // reference keeps p alive here (INV-PC-CLAIM).
                Some(claim_entry_arc(p))
            } else {
                None
            }
        };
        crate::arch::cpu::restore_irq(flags);
        out
    }

    /// Probe the slot table for `key`; returns the raw entry pointer or
    /// null. Plain Acquire loads; LIVENESS is the caller's concern (bank
    /// claim window or slow_read). Stops at the first empty slot; walks
    /// over tombstones; bounded for readers, unbounded for writers.
    fn probe_slot_ptr(&self, key: u64) -> *mut InodePageCache {
        let h = (key as usize) & PC_TABLE_MASK;
        for n in 0..PC_READER_PROBE_MAX {
            let i = h.wrapping_add(n) & PC_TABLE_MASK;
            let p = self.slots[i].0.load(Ordering::Acquire);
            if p.is_null() {
                return core::ptr::null_mut();
            }
            if p as usize == PC_TOMBSTONE_BITS {
                continue;
            }
            // SAFETY: p is a published-or-parked live entry (see the
            // liveness contract of the callers); `key` is write-once.
            if crate::fs::edges::raw_ref(p).key == key {
                return p;
            }
        }
        core::ptr::null_mut()
    }

    /// WRITER probe (wlock held): find the slot publishing an entry with
    /// this key. Walks to the first empty slot — the dedup invariant
    /// ("never two live entries with one key") depends on seeing the
    /// whole cluster, so no bound here.
    fn table_find(&self, key: u64) -> Option<usize> {
        let h = (key as usize) & PC_TABLE_MASK;
        for n in 0..PC_TABLE_CAP {
            let i = h.wrapping_add(n) & PC_TABLE_MASK;
            let p = self.slots[i].0.load(Ordering::Acquire);
            if p.is_null() {
                return None;
            }
            if p as usize == PC_TOMBSTONE_BITS {
                continue;
            }
            // SAFETY: wlock excludes removal, so the slot's reference is
            // stable and the entry is alive; `key` is write-once.
            if crate::fs::edges::raw_ref(p).key == key {
                return Some(i);
            }
        }
        None
    }

    /// WRITER probe (wlock held): find the slot publishing exactly this
    /// entry object. Pointer identity — the entry may have been removed
    /// and re-created under the same key since the caller claimed it.
    fn table_find_ptr(&self, key: u64, want: *const InodePageCache) -> Option<usize> {
        let h = (key as usize) & PC_TABLE_MASK;
        for n in 0..PC_TABLE_CAP {
            let i = h.wrapping_add(n) & PC_TABLE_MASK;
            let p = self.slots[i].0.load(Ordering::Acquire);
            if p.is_null() {
                return None;
            }
            if p as usize == PC_TOMBSTONE_BITS {
                continue;
            }
            if core::ptr::eq(p, want) {
                return Some(i);
            }
        }
        None
    }

    /// WRITER (wlock held): return the live entry for `key`, publishing
    /// the caller's pre-allocated `fresh` entry on first touch.
    ///
    /// The Arc allocation MUST have happened before the caller took
    /// wlock (R-WRITESTORM-1: alloc's reclaim slowpath reaches shrink →
    /// wlock). Returns None only when the table has no free slot (the
    /// insert degrades to no-cache; PC_TABLE_FULL counts it) or `fresh`
    /// was not provided.
    fn table_publish(
        &self,
        _w: &SpinlockGuard<'_, ()>,
        key: u64,
        fresh: &mut Option<Arc<InodePageCache>>,
    ) -> Option<Arc<InodePageCache>> {
        let h = (key as usize) & PC_TABLE_MASK;
        let mut first_tomb: Option<usize> = None;
        for n in 0..PC_TABLE_CAP {
            let i = h.wrapping_add(n) & PC_TABLE_MASK;
            let p = self.slots[i].0.load(Ordering::Acquire);
            if p.is_null() {
                let entry = fresh.take()?;
                // Publish at the first tombstone seen on the way (keeps
                // probe chains compact) or at this empty slot. The entry
                // is fully initialized BEFORE Arc::into_raw; the Release
                // store publishes its fields to lock-free readers.
                let slot = first_tomb.unwrap_or(i);
                let ptr = Arc::into_raw(entry) as *mut InodePageCache;
                // SAFETY: ptr's reference count is transferred to the
                // slot; we re-constitute a second owning Arc for the
                // caller via an increment + from_raw pair.
                crate::fs::edges::arc_adopt_step(ptr);
                self.slots[slot].0.store(ptr, Ordering::Release);
                return Some(crate::fs::edges::arc_take(ptr));
            }
            if p as usize == PC_TOMBSTONE_BITS {
                if first_tomb.is_none() {
                    first_tomb = Some(i);
                }
                continue;
            }
            // SAFETY: wlock excludes removal (stable slot reference).
            if crate::fs::edges::raw_ref(p).key == key {
                // SAFETY: the slot keeps its reference; ours is a new
                // owning claim established while wlock blocks removal.
                crate::fs::edges::arc_adopt_step(p);
                return Some(crate::fs::edges::arc_take(p));
            }
        }
        PC_TABLE_FULL.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Remove an EMPTIED entry from the table and park its slot
    /// reference. The emptiness is re-verified under the entry's
    /// per-inode lock WITH wlock held: a concurrent insert may have
    /// re-populated the entry between the claimer's unlock and here —
    /// then the entry stays published (that insert's page would
    /// otherwise be orphaned in a parked entry).
    fn remove_entry(&self, key: u64, claimed: &Arc<InodePageCache>) {
        let w = self.wlock.lock();
        let Some(idx) = self.table_find_ptr(key, Arc::as_ptr(claimed)) else {
            return; // already removed (evict/another put) — our Arc dies with us
        };
        let parked = {
            let g = claimed.lock.lock();
            if !g.is_empty() {
                return; // re-populated — stays published
            }
            self.slots[idx]
                .0
                .store(PC_TOMBSTONE_BITS as *mut InodePageCache, Ordering::Release);
            // SAFETY: the slot's reference is handed over here (the slot
            // no longer owns it); the parking Vec keeps it until the
            // reader-quiescent drain.
            crate::fs::edges::arc_take(Arc::as_ptr(claimed))
        };
        drop(w);
        self.park_and_drain(parked);
    }

    /// Park a removed entry and attempt the drain (FdTable.park_and_drain
    /// shape: nothing spins under wlock, so parking happens AFTER it).
    fn park_and_drain(&self, entry: Arc<InodePageCache>) {
        {
            let mut r = self.retired.lock_irqsave();
            r.push(entry);
        }
        self.drain_retired();
    }

    /// Move a wlock section's parked slot references into `retired` and
    /// drain once. Callers run this right AFTER dropping wlock.
    fn flush_parked(&self, parked: &mut PcParkBatch) {
        let mut any = false;
        for p in parked.iter_mut() {
            if let Some(e) = p.take() {
                let mut r = self.retired.lock_irqsave();
                r.push(e);
                any = true;
            }
        }
        if any {
            self.drain_retired();
        }
    }

    /// Drop retired entries once no reader can be mid-claim.
    ///
    /// Quiescence: every bank reads 0 (each scan load Acquire — reading 0
    /// synchronizes with that reader's Release decrement, so its
    /// strong-count increment has completed) AND the slow-path lock is
    /// held across the take (excludes the bank-range fallback readers).
    /// Readers that START after a successful scan cannot load these Arcs:
    /// their slots were tombstoned before the park, the tombstone stores
    /// precede this drain's SeqCst fence, and a fresh reader's slot load
    /// follows its own SeqCst bank claim.
    fn drain_retired(&self) {
        {
            // Cheap emptiness check first: most drains find a previous
            // drain already took the vec.
            let r = self.retired.lock_irqsave();
            if r.is_empty() {
                return;
            }
        }
        let mut scans: usize = 0;
        loop {
            // The fence orders the writer's earlier slot-tombstone stores
            // before the bank reads below (the reader side of the
            // handshake is its SeqCst bank claim before its slot load —
            // see lookup_claimed).
            core::sync::atomic::fence(Ordering::SeqCst);
            let mut all_zero = true;
            for b in self.readers.iter() {
                if b.0.load(Ordering::Acquire) != 0 {
                    all_zero = false;
                    break;
                }
            }
            if all_zero {
                break;
            }
            scans += 1;
            if scans >= 8192 {
                // Defer, never fail: reader sections are irq-off and
                // bounded, so this is practically unreachable; the next
                // writer op retries. Only the removal TIMING can be
                // delayed, never correctness.
                PC_DRAIN_DEFERS.fetch_add(1, Ordering::Relaxed);
                return;
            }
            core::hint::spin_loop();
        }
        let taken = {
            let _slow = self.slow_read.lock_irqsave();
            let mut r = self.retired.lock_irqsave();
            core::mem::take(&mut *r)
        };
        // Drop OUTSIDE all locks: InodePageCache::drop frees BTreeMap
        // nodes (allocator locks only, no pcache locks — same shape as
        // FdTable's retired File drops).
        drop(taken);
    }

    // ==================== fault-side ops (claim + per-inode lock) ====================

    /// Lookup a cached page for ((fs_id, ino), page_index).
    /// On hit: increments ref_count, sets Referenced flag, returns pointer.
    /// On miss: returns None.
    pub fn get(&self, fs_id: u64, ino: u64, page_index: u64) -> Option<*const u8> {
        let key = cache_key(fs_id, ino);
        let entry = self.lookup_claimed(key)?;
        let out = {
            let mut g = entry.lock.lock();
            let page = g.get_mut(&page_index)?;
            if page.invalidated {
                // Stale (a write invalidated it while pinned) — serve a
                // miss so the caller re-reads current data from disk.
                return None;
            }
            STAT_HITS.fetch_add(1, Ordering::Relaxed);
            page.pin_locked();

            // Mark page as recently accessed for LRU rotation
            if let Some(page_desc) = page_desc(page.pfn) {
                    page_desc.set_flag(PageFlag::Referenced);
            }

            let phys = pfn_to_phys(page.pfn);
            Some(phys_to_virt_ptr(phys) as *const u8)
        };
        drop(entry);
        out
    }

    /// Non-pinning residency probe: is ((fs_id, ino), page_index) cached
    /// and NOT invalidated? Takes no pin and touches no LRU state — for
    /// callers that only need the ANSWER (mincore(2)'s page-cache
    /// fallback, the read path's post-fill verification). `get()`/`get_phys()`
    /// each transfer a pin the caller must return via put(); a caller that
    /// drops the returned handle leaks the pin, and a leaked pin is how an
    /// invalidated-but-never-freed entry survives inode free to shadow the
    /// next file that reuses the inode number (the msync01-after-mincore04
    /// order-dependent corruption).
    pub fn resident(&self, fs_id: u64, ino: u64, page_index: u64) -> bool {
        let key = cache_key(fs_id, ino);
        let Some(entry) = self.lookup_claimed(key) else {
            return false;
        };
        let out = {
            let g = entry.lock.lock();
            g.get(&page_index)
                .is_some_and(|page| !page.invalidated)
        };
        drop(entry);
        out
    }

    /// Same as `get` but returns the PHYSICAL address — for mapping the
    /// cached frame directly into a user page table (MAP_SHARED faults).
    /// The returned pin is owned by that PTE mapping for its lifetime.
    pub fn get_phys(&self, fs_id: u64, ino: u64, page_index: u64) -> Option<u64> {
        let key = cache_key(fs_id, ino);
        let entry = self.lookup_claimed(key)?;
        let out = {
            let mut g = entry.lock.lock();
            let page = g.get_mut(&page_index)?;
            if page.invalidated {
                return None;
            }
            STAT_HITS.fetch_add(1, Ordering::Relaxed);
            page.pin_locked();
            if let Some(page_desc) = page_desc(page.pfn) {
                    page_desc.set_flag(PageFlag::Referenced);
            }
            Some(pfn_to_phys(page.pfn) as u64)
        };
        drop(entry);
        out
    }

    /// Tmpfs coherence twin of `get` (fsx-linux FXW family): identical
    /// pinning lookup, but an INVALIDATED entry is served, not refused.
    /// Rux's invalidate never zaps PTEs (documented deviation), so a
    /// tmpfs frame that is invalidated-but-still-mapped/pinned remains a
    /// LIVE face of the file — a mapper's stores land in it directly and
    /// nothing copies them to the node pages, so an fd read that skips
    /// the frame reads stale node bytes (FXW FD-MISMATCH). For ext4 the
    /// refused-on-invalidated contract stays: an invalidated frame there
    /// is retired data the disk supersedes, never a fresher face.
    pub fn get_stale(&self, fs_id: u64, ino: u64, page_index: u64) -> Option<*const u8> {
        let key = cache_key(fs_id, ino);
        let entry = self.lookup_claimed(key)?;
        let out = {
            let mut g = entry.lock.lock();
            let page = g.get_mut(&page_index)?;
            STAT_HITS.fetch_add(1, Ordering::Relaxed);
            page.pin_locked();
            if let Some(page_desc) = page_desc(page.pfn) {
                    page_desc.set_flag(PageFlag::Referenced);
            }
            let phys = pfn_to_phys(page.pfn);
            Some(phys_to_virt_ptr(phys) as *const u8)
        };
        drop(entry);
        out
    }

    /// REVIVE twin of `get_stale` (tmpfs fault path, fsx-linux FXW): same
    /// pinned lookup that serves invalidated entries, but a hit on an
    /// invalidated frame also CLEARS the mark — the frame comes back as a
    /// full citizen of the cache. Why revive: Rux never zaps PTEs, so an
    /// invalidated-but-mapped tmpfs frame remains the page's live face; a
    /// regrow (ftruncate) plus a fresh mapper's write fault must reuse
    /// that frame (mapper stores never reach the node pages), and without
    /// the revive the final put at munmap would remove+free the entry —
    /// evaporating the newly written data (FXW regression, truncate-evict
    /// family). The caller faults only at offsets inside the current file
    /// size (the fault-path EOF gate), so reviving cannot resurrect
    /// past-EOF data: truncate's force-zero pass already blanked the
    /// frame's cut range. ext4 keeps the strict contract — it never calls
    /// this.
    pub fn get_stale_revive(&self, fs_id: u64, ino: u64, page_index: u64) -> Option<u64> {
        let key = cache_key(fs_id, ino);
        let entry = self.lookup_claimed(key)?;
        let out = {
            let mut g = entry.lock.lock();
            let page = g.get_mut(&page_index)?;
            if page.invalidated {
                page.invalidated = false;
            }
            STAT_HITS.fetch_add(1, Ordering::Relaxed);
            page.pin_locked();
            if let Some(page_desc) = page_desc(page.pfn) {
                    page_desc.set_flag(PageFlag::Referenced);
            }
            Some(pfn_to_phys(page.pfn) as u64)
        };
        drop(entry);
        out
    }

    /// Pin up to `out.len()` consecutive cached pages starting at
    /// `page_index`, filling `out` with (index, pointer) pairs.
    ///
    /// Stops at the first missing/invalidated page — the caller re-fills and
    /// retries. One claim + one per-inode lock + one BTreeMap range walk
    /// replaces a get()/put() pair PER PAGE: for a 1 MiB sequential read that
    /// is 2 map round trips instead of 512 (the dominant warm-read cost under
    /// TCG). The out-array API avoids a heap allocation per call (a Vec here
    /// measurably regressed the 4 KiB-read hot path). Returns the run
    /// length; 0 when `page_index` itself is not cached.
    ///
    /// CONTIGUITY CONTRACT: out[i] is exactly `page_index + i` for i < n.
    /// The caller (ext4_file_read_cached_dst) consumes the run POSITIONALLY
    /// — it ignores the returned index and serves run[i] as page_index+i.
    /// BTreeMap::range() iterates only EXISTING keys, silently stepping
    /// over missing ones, so a bare range walk violates that contract
    /// whenever a page inside the window is absent:
    ///   - eviction removed page_index itself while its neighbours stayed:
    ///     the run started at page_index+1 and its content was served as
    ///     page_index's; or
    ///   - eviction removed a middle page (or fill_page_cache_batch skipped
    ///     a hole): every later entry shifted one page early — VALID file
    ///     data delivered at the WRONG offset.
    /// That was the AC-2 CKSUM-MISMATCH family (300 MB read-only window
    /// returning wrong bytes with a pristine disk and boot-deterministic
    /// wrong content). The `expected` walk below stops at the first gap so
    /// the caller re-fills from the missing page instead.
    pub fn get_range_into(
        &self,
        fs_id: u64,
        ino: u64,
        page_index: u64,
        out: &mut [(u64, *const u8)],
    ) -> usize {
        self.get_range_with_entry(fs_id, ino, page_index, out)
            .0
    }

    /// `get_range_into` that also hands the caller the CLAIMED entry the
    /// pins live in (oc-rc read-path cut): a release through
    /// `put_range_with_entry` then skips the second bank-claim + probe +
    /// strong-count round trip `put_range` would pay — on the 1-page hit
    /// that repeat lookup was ~half the pin+unpin pair's cost. The
    /// returned Arc keeps the entry (and the pinned pages' map entries)
    /// alive across the caller's copy window; `None` only when the whole
    /// lookup missed (caller re-fills).
    pub fn get_range_with_entry(
        &self,
        fs_id: u64,
        ino: u64,
        page_index: u64,
        out: &mut [(u64, *const u8)],
    ) -> (usize, Option<alloc::sync::Arc<InodePageCache>>) {
        let key = cache_key(fs_id, ino);
        if out.is_empty() {
            return (0, None);
        }
        let count = out.len();
        let Some(entry) = self.lookup_claimed(key) else {
            return (0, None);
        };
        let n = {
            let mut g = entry.lock.lock();
            let mut expected = page_index;
            let mut n = 0usize;
            for (&idx, page) in g.range_mut(page_index..page_index + count as u64) {
                if idx != expected {
                    break; // gap: page `expected` is not cached — stop here
                }
                if page.invalidated {
                    break;
                }
                page.pin_locked();
                if let Some(page_desc) = page_desc(page.pfn) {
                        page_desc.set_flag(PageFlag::Referenced);
                }
                let phys = pfn_to_phys(page.pfn);
                out[n] = (idx, phys_to_virt_ptr(phys) as *const u8);
                n += 1;
                expected += 1;
            }
            n
        };
        // oc-rc: one counter RMW per call instead of one per page — the
        // per-page fetch_add on this shared line was pure cacheline
        // ping on SMP for multi-page runs, and STAT_HITS semantics
        // ("pages served from cache") are preserved exactly (n pages).
        STAT_HITS.fetch_add(n as u64, Ordering::Relaxed);
        (n, Some(entry))
    }

    /// Contiguous-run release fast path shared by `put_range` /
    /// `put_range_by_key` (perf-gap-hunt, pagefault 2x push): both
    /// callers' release lists are consecutive file indices in practice
    /// (the fault arm's chunk tails release every page of the chunk;
    /// the unmap pin batches walk a contiguous VA range of one inode),
    /// so ONE BTreeMap range iterator in lockstep replaces a per-page
    /// tree descent (get_mut, O(log n) each).
    ///
    /// Handles only pages that are NOT invalidated: an invalidated page
    /// whose final pin drops here must also leave the map and free its
    /// frame, which cannot happen while the iterator borrows the map.
    /// The first invalidated page stops the fast path; the caller runs
    /// its per-page fallback for the REST. (invalidated is only ever
    /// set by invalidate_inode, under this same entry lock, for the
    /// whole entry at once — the fast path's untouched-prefix contract
    /// holds: every page it released was un-pinned exactly once and
    /// needs no further action.)
    ///
    /// Returns None when every page was released, or Some(k) meaning
    /// pages[k..] still need the per-page path.
    #[inline]
    fn unpin_contiguous_locked<T, F: Fn(&T) -> u64>(
        g: &mut BTreeMap<u64, CachedPage>,
        pages: &[T],
        idx_of: F,
    ) -> Option<usize> {
        if pages.is_empty() {
            return None;
        }
        // Contiguity gate (defensive: callers build consecutive runs,
        // but a W-form chunk tail skips its installed leaves).
        for w in pages.windows(2) {
            if idx_of(&w[0]).wrapping_add(1) != idx_of(&w[1]) {
                return Some(0);
            }
        }
        let start = idx_of(&pages[0]);
        let end = start + pages.len() as u64;
        let mut it = g.range_mut(start..end);
        let mut cur = it.next();
        for (pi, p) in pages.iter().enumerate() {
            let want = idx_of(p);
            // Advance the iterator to the first entry >= want.
            while let Some((idx, _)) = cur.as_ref() {
                if **idx >= want {
                    break;
                }
                cur = it.next();
            }
            match cur.take() {
                Some(pair) => {
                    if *pair.0 == want {
                        let page = pair.1;
                        if page.invalidated {
                            // Hand this page and the rest to the
                            // per-page path (its unpin may need remove
                            // + free).
                            return Some(pi);
                        }
                        page.unpin_locked();
                        cur = it.next();
                    } else {
                        // Map hole at `want` (idx > want): unreachable
                        // under the pin protocol, but hand the rest to
                        // the per-page path rather than skip silently.
                        drop(pair);
                        return Some(pi);
                    }
                }
                // Iterator exhausted before our last index: the pin
                // protocol guarantees every pinned page has its map
                // entry, so this cannot happen for a run WE pinned —
                // treat as desync and hand the rest to the per-page
                // path for safety.
                None => return Some(pi),
            }
        }
        None
    }

    /// Release a run of pages pinned by `get_range` (one claim + one
    /// per-inode lock for all).
    pub fn put_range(&self, fs_id: u64, ino: u64, pages: &[(u64, *const u8)]) {
        let key = cache_key(fs_id, ino);
        let Some(entry) = self.lookup_claimed(key) else {
            return;
        };
        let emptied = {
            let mut g = entry.lock.lock();
            // Contiguous-run fast path (perf-gap-hunt, pagefault 2x
            // push): one range iterator instead of a per-page tree
            // descent; the per-page loop below stays as the fallback
            // for the non-contiguous / invalidated remainder.
            let idx = match Self::unpin_contiguous_locked(&mut g, pages, |p| p.0) {
                Some(k) => k,
                None => pages.len(),
            };
            for &(page_index, _) in &pages[idx..] {
                if let Some(page) = g.get_mut(&page_index) {
                    // Same release discipline as put(): only a put that
                    // actually decremented may release an invalidated
                    // page's frame.
                    let decremented = page.unpin_locked();
                    if decremented
                        && page.count_locked() == 0
                        && page.invalidated
                        && page.take_released_locked()
                    {
                        let pfn = page.pfn;
                        dirty_account_removed(page);
                        g.remove(&page_index);
                        if let Some(page_desc) = page_desc(pfn) {
                                lru::page_remove_lru(page_desc);
                        }
                        release_page_frame(pfn);
                        self.total_pages.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            }
            g.is_empty()
        };
        if emptied {
            self.remove_entry(key, &entry);
        }
        drop(entry);
    }

    /// `put_range` on an entry the caller already holds from
    /// `get_range_with_entry` (oc-rc read-path cut): skips the second
    /// bank-claim + probe + strong-count round trip. Passing the entry
    /// is MORE precise than re-probing by key: the pins live in THIS
    /// entry's map even if the slot was vacated and a new generation
    /// re-inserted under the same key between the get and this put
    /// (invalidate marks pinned pages `invalidated`; this same-entry
    /// release path then frees the frame at the final unpin exactly as
    /// the re-probed form would have for the old generation — and a
    /// re-probe would have un-pinned the WRONG generation's page).
    pub fn put_range_with_entry(
        &self,
        fs_id: u64,
        ino: u64,
        entry: &Arc<InodePageCache>,
        pages: &[(u64, *const u8)],
    ) {
        if pages.is_empty() {
            return;
        }
        let key = cache_key(fs_id, ino);
        let emptied = {
            let mut g = entry.lock.lock();
            let idx = match Self::unpin_contiguous_locked(&mut g, pages, |p| p.0) {
                Some(k) => k,
                None => pages.len(),
            };
            for &(page_index, _) in &pages[idx..] {
                if let Some(page) = g.get_mut(&page_index) {
                    let decremented = page.unpin_locked();
                    if decremented
                        && page.count_locked() == 0
                        && page.invalidated
                        && page.take_released_locked()
                    {
                        let pfn = page.pfn;
                        dirty_account_removed(page);
                        g.remove(&page_index);
                        if let Some(page_desc) = page_desc(pfn) {
                                lru::page_remove_lru(page_desc);
                        }
                        release_page_frame(pfn);
                        self.total_pages.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            }
            g.is_empty()
        };
        if emptied {
            self.remove_entry(key, entry);
        }
    }
    pub fn put(&self, fs_id: u64, ino: u64, page_index: u64) {
        let key = cache_key(fs_id, ino);
        let Some(entry) = self.lookup_claimed(key) else {
            return;
        };
        let emptied = {
            let mut g = entry.lock.lock();
            if let Some(page) = g.get_mut(&page_index) {
                // Floor at 0: a get() miss (invalidated page) never
                // incremented, so a stale put must not underflow.
                // R14-16 (the dblfree engine): only a put that ACTUALLY
                // decremented (prev >= 1) may release — the old code
                // released whenever the count was seen 0+invalidated, so
                // two stale puts (or a stale put after the real one) each
                // released the SAME frame: the zone double-free stream
                // (pfn 544551/2/5...) behind the surviving corruption.
                let decremented = page.unpin_locked();
                // R7-C2: invalidate_inode left this page in place because a
                // reader held a pin — now that the pin is gone, free it.
                if decremented
                    && page.count_locked() == 0
                    && page.invalidated
                    && page.take_released_locked()
                {
                    let pfn = page.pfn;
                    dirty_account_removed(page);
                    g.remove(&page_index);
                    if let Some(page_desc) = page_desc(pfn) {
                            lru::page_remove_lru(page_desc);
                    }
                    release_page_frame(pfn);
                    self.total_pages.fetch_sub(1, Ordering::Relaxed);
                }
            }
            g.is_empty()
        };
        if emptied {
            self.remove_entry(key, &entry);
        }
        drop(entry);
    }

    /// mm-side release for a mapping-owned pin (x86_64 filemap_fault).
    ///
    /// The combined key and page_index come from the page DESCRIPTOR's
    /// mapping/index fields, which insert/insert_batch maintain as the
    /// eviction keys — the unmap/COW/fork paths only have the frame. Same
    /// release discipline as `put()` (R14-16: only a put that actually
    /// decremented may release an invalidated entry's frame).
    pub fn put_by_key(&self, key: u64, page_index: u64) {
        let Some(entry) = self.lookup_claimed(key) else {
            return;
        };
        let emptied = {
            let mut g = entry.lock.lock();
            if let Some(page) = g.get_mut(&page_index) {
                let decremented = page.unpin_locked();
                if decremented
                    && page.count_locked() == 0
                    && page.invalidated
                    && page.take_released_locked()
                {
                    let pfn = page.pfn;
                    dirty_account_removed(page);
                    g.remove(&page_index);
                    if let Some(page_desc) = page_desc(pfn) {
                            lru::page_remove_lru(page_desc);
                    }
                    release_page_frame(pfn);
                    self.total_pages.fetch_sub(1, Ordering::Relaxed);
                }
            }
            g.is_empty()
        };
        if emptied {
            self.remove_entry(key, &entry);
        }
        drop(entry);
    }

    /// Batched form of `put_by_key` for the unmap fast path
    /// (perf-gap-hunt 2026-11-04): release the pins of every listed page
    /// index under ONE claim + ONE inode lock, instead of a hash probe +
    /// claim + lock + BTreeMap get PER PAGE (which measured ~40ns/page —
    /// the dominant teardown cost of large PCACHE-mapped munmaps; the
    /// fault-around windows make such runs the common shape). Same
    /// release discipline as put_range, keyed by cache key like
    /// put_by_key (the mm side only has the descriptor's mapping key).
    pub fn put_range_by_key(&self, key: u64, pages: &[u64]) {
        if pages.is_empty() {
            return;
        }
        let Some(entry) = self.lookup_claimed(key) else {
            return;
        };
        let emptied = {
            let mut g = entry.lock.lock();
            // Contiguous-run fast path (same shape as put_range): the
            // unmap pin batches are consecutive indices of one inode.
            let idx = match Self::unpin_contiguous_locked(&mut g, pages, |p| *p) {
                Some(k) => k,
                None => pages.len(),
            };
            for &page_index in &pages[idx..] {
                if let Some(page) = g.get_mut(&page_index) {
                    let decremented = page.unpin_locked();
                    if decremented
                        && page.count_locked() == 0
                        && page.invalidated
                        && page.take_released_locked()
                    {
                        let pfn = page.pfn;
                        dirty_account_removed(page);
                        g.remove(&page_index);
                        if let Some(page_desc) = page_desc(pfn) {
                                lru::page_remove_lru(page_desc);
                        }
                        release_page_frame(pfn);
                        self.total_pages.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            }
            g.is_empty()
        };
        if emptied {
            self.remove_entry(key, &entry);
        }
        drop(entry);
    }

    /// mm-side pin acquisition for a frame the page tables are about to
    /// share (fork's COW walk copying a cache-mapped PTE into the child).
    ///
    /// Private cache mappings own exactly one pin per PTE (taken by
    /// `get_phys` at fault time, released by `put_by_key` at unmap/COW);
    /// the fork walk copies the PTE, so it must copy the pin ownership
    /// too — otherwise the parent's unmap would drop the last pin and
    /// eviction could free a frame the child still maps. Pins are also
    /// taken on `invalidated` entries (the R7-C2/R8-3 release accounting
    /// counts every holder; a refused pin would let a later put release
    /// another mapping's frame). Returns false when the entry is gone
    /// entirely (no pin possible; the frame is no longer cache-owned).
    pub fn pin_by_key(&self, key: u64, page_index: u64) -> bool {
        let Some(entry) = self.lookup_claimed(key) else {
            return false;
        };
        let out = {
            let mut g = entry.lock.lock();
            if let Some(page) = g.get_mut(&page_index) {
                // QUARANTINE guard (mmforensics lane): a poisoned frame
                // (ever double-tracked) must not be mapped as file data —
                // its other owners' contents would alias the mapping.
                // Serve a miss instead: callers read from disk into a
                // fresh frame; the stale entry dies at its next eviction
                // (release refused, entry removed — self-healing).
                if crate::arch::mm::mmu_init::alloc_stage_is_late()
                    && crate::arch::mm::mmu_init::PtLedger::is_poisoned(page.pfn as u64)
                {
                    false
                } else {
                    page.pin_locked();
                    if let Some(page_desc) = page_desc(page.pfn) {
                            page_desc.set_flag(PageFlag::Referenced);
                    }
                    true
                }
            } else {
                false
            }
        };
        drop(entry);
        out
    }

    // ==================== MAP_SHARED writeback (session 25) ====================
    //
    // Writable shared mappings alias the cache frame with W, so their
    // stores land DIRECTLY in the frame (mapper coherence by construction).
    // Persistence is then the cache's problem: the frame is marked dirty
    // at W-map install (conservative v1), write(2) writes THROUGH pinned
    // frames instead of invalidating them, and msync/fsync flush dirty
    // frames back to the file. NO pcache lock (wlock or per-inode) is
    // EVER held across the block I/O of a flush (R-WRITESTORM-1):
    // collection and completion are separate locked passes, the flush
    // itself runs pinned but unlocked.

    /// Mark one cached page dirty (a writable shared mapping was just
    /// installed on it). Conservative: a writable mapping MAY write, and
    /// flushing an unwritten page is harmless I/O. Missing/invalidated
    /// entries are ignored (nothing to persist).
    pub fn mark_dirty(&self, fs_id: u64, ino: u64, page_index: u64) {
        self.mark_dirty_by_key(cache_key(fs_id, ino), page_index);
    }

    /// `mark_dirty` by combined cache key — for callers that only hold the
    /// descriptor's eviction keys (mapping/index).
    pub fn mark_dirty_by_key(&self, key: u64, page_index: u64) {
        let Some(entry) = self.lookup_claimed(key) else {
            return;
        };
        {
            let g = entry.lock.lock();
            if let Some(page) = g.get(&page_index) {
                if !page.invalidated {
                    dirty_account_transition(page, true);
                }
            }
        }
        drop(entry);
    }

    /// `mark_dirty` by frame PFN — for PTE-rewrite sites (mprotect
    /// W-upgrades on SHARED cache leaves) that hold the leaf's PPN but not
    /// the file identity. Resolves the cache entry through the page
    /// descriptor's eviction keys (set by insert). No-op for non-cache
    /// frames (mapping() == 0) and foreign descriptors.
    pub fn mark_dirty_pfn(&self, pfn: usize) {
        let Some(page) = page_desc(pfn) else {
            return;
        };
        // INV-FRAME-1: descriptor of a live frame; mapping/index are
        // written only by the cache's insert/release paths.
        let key = page.mapping() as u64;
        if key == 0 {
            return;
        }
        let index = page.index() as u64;
        self.mark_dirty_by_key(key, index);
    }

    /// Post-write(2) cache update: copy the written bytes INTO every fresh
    /// cached frame overlapping [file_off, file_off+data.len()) and leave
    /// the entries in place. This replaces the old whole-inode invalidate
    /// on the write path:
    /// - PINNED entries (shared or private mappings alias them) MUST be
    ///   updated, never invalidated — a pinned-but-invalidated entry serves
    ///   misses, so the next fault would re-read from disk into a SECOND
    ///   frame while live mappings keep writing the old one: permanent
    ///   mapper divergence. Updating the frame keeps every alias coherent
    ///   (Linux writes into the page cache the same way).
    /// - Unpinned entries stay cached and clean: the bytes just reached
    ///   the file, so the frame matches disk — cache stays hot instead of
    ///   being dropped (the old behavior re-fetched the whole inode on
    ///   every write).
    /// The dirty bit is deliberately untouched: a page holding UNFLUSHED
    /// shared-mapping stores outside the written range stays dirty (its
    /// data still exists only in the frame); a clean page written by
    /// write(2) is now on disk, hence clean.
    ///
    /// `skip_pfn`: the writeback path itself calls this with the FLUSH
    /// SOURCE frame (a dirty cache frame being written to disk) — copying
    /// it onto itself is a self-overlap (UB via copy_nonoverlapping, and
    /// pointless); passing its PFN skips exactly that entry.
    ///
    /// memcpy only — no I/O, safe under the per-inode lock.
    pub fn writeback_update_range(
        &self,
        fs_id: u64,
        ino: u64,
        file_off: u64,
        data: &[u8],
        skip_pfn: u64,
    ) {
        self.writeback_update_range_impl(fs_id, ino, file_off, data, &[skip_pfn], false);
    }

    /// Multi-source twin of `writeback_update_range` (the run-batched
    /// flush): EVERY pfn of the run's flush-source frames is skipped —
    /// the staged bytes came FROM those frames, so copying any of them
    /// back would revert a mapper store that raced the staging copy
    /// (POSIX leaves unsynchronized stores vs writeback unordered; the
    /// kernel must not actively undo them). Runs are chunk-bounded
    /// (<= 16 pages), so the membership scan is trivially cheap.
    pub fn writeback_update_range_multi(
        &self,
        fs_id: u64,
        ino: u64,
        file_off: u64,
        data: &[u8],
        skip_pfns: &[u64],
    ) {
        self.writeback_update_range_impl(fs_id, ino, file_off, data, skip_pfns, false);
    }

    /// GUP-DIO twin of `writeback_update_range_multi`: the written
    /// bytes live in PINNED user frames (request offset 0 = the pin's
    /// first byte), not a staging slice. Same walk, same skip discipline;
    /// the copy reads the frames' direct-map aliases (the caller
    /// guarantees the pin covers the whole written range). Only
    /// existing entries are updated — the DIO fast arm leaves no cache
    /// residents to populate.
    pub fn writeback_update_range_pinned(
        &self,
        fs_id: u64,
        ino: u64,
        file_off: u64,
        pins: &crate::mm::gup::PinnedUserPages,
        written: usize,
        skip_pfns: &[u64],
    ) {
        if written == 0 {
            return;
        }
        let key = cache_key(fs_id, ino);
        let first_index = file_off / PAGE_SIZE as u64;
        let last_index = (file_off + written as u64 - 1) / PAGE_SIZE as u64;
        let Some(entry) = self.lookup_claimed(key) else {
            return;
        };
        {
            let g = entry.lock.lock();
            for idx in first_index..=last_index {
                let Some(page) = g.get(&idx) else {
                    continue;
                };
                if page.invalidated {
                    continue; // stale-pinned: same policy as the impl twin
                }
                if page.pfn as u64 != 0 && skip_pfns.contains(&(page.pfn as u64)) {
                    continue;
                }
                let page_off = (idx * PAGE_SIZE as u64).max(file_off);
                let page_end = ((idx + 1) * PAGE_SIZE as u64).min(file_off + written as u64);
                if page_off >= page_end {
                    continue;
                }
                let src_skip = (page_off - file_off) as usize;
                let n = (page_end - page_off) as usize;
                let page_in_frame = (page_off % PAGE_SIZE as u64) as usize;
                let dst = phys_to_virt_ptr(pfn_to_phys(page.pfn));
                // Copy the pin's [src_skip, src_skip+n) into the entry's
                // frame. The user frames are PINNED — no fault possible;
                // the write entry guarantees a full pin, so the pieces
                // cover every byte (the cursor asserts it).
                let mut done = 0usize;
                pins.for_each_piece(src_skip, n, |src, l| {
                    copy_into_page(page.pfn as u64, (page_in_frame + done) as usize, src as *const u8, l);
                    done += l;
                    true
                });
                debug_assert_eq!(done, n, "gup writeback crossed a pin hole");
                redirty_if_in_writeback(page);
            }
        }
        drop(entry);
    }

    /// Authoritative-repopulation twin of `writeback_update_range` (tmpfs
    /// truncate coherence): identical body except STALE-BUT-MAPPED frames
    /// are updated too. An invalidated entry whose frame still backs a
    /// live PTE is normally untouchable (a write "resurrects" data the
    /// invalidation promised to retire), but a truncate's zero-fill is
    /// exactly the promise-keeper: [old_size, new_size) must read as
    /// zeros on EVERY face of the file, including a mapper's still-live
    /// alias of a page an earlier shrink marked. Reachable only from
    /// TmpfsNode::truncate (single authoritative writer of that range).
    pub fn writeback_update_range_stale(
        &self,
        fs_id: u64,
        ino: u64,
        file_off: u64,
        data: &[u8],
    ) {
        self.writeback_update_range_impl(fs_id, ino, file_off, data, &[], true);
    }

    fn writeback_update_range_impl(
        &self,
        fs_id: u64,
        ino: u64,
        file_off: u64,
        data: &[u8],
        skip_pfns: &[u64],
        force_stale: bool,
    ) {
        if data.is_empty() {
            return;
        }
        let key = cache_key(fs_id, ino);
        let first_index = file_off / PAGE_SIZE as u64;
        let last_index = (file_off + data.len() as u64 - 1) / PAGE_SIZE as u64;
        let Some(entry) = self.lookup_claimed(key) else {
            return;
        };
        {
            let g = entry.lock.lock();
            for idx in first_index..=last_index {
                let Some(page) = g.get(&idx) else {
                    continue;
                };
                if page.invalidated && !force_stale {
                    // Stale-pinned entry: serves misses, dies on its last put —
                    // leave it alone (its frame is invisible to new faults).
                    // (force_stale: tmpfs truncate zero-fill — see
                    // writeback_update_range_stale.)
                    continue;
                }
                if page.pfn as u64 != 0 && skip_pfns.contains(&(page.pfn as u64)) {
                    // A flush source frame itself (see the doc comment) —
                    // copying a frame onto itself is a self-overlap.
                    continue;
                }
                let page_off = (idx * PAGE_SIZE as u64).max(file_off);
                let page_end = ((idx + 1) * PAGE_SIZE as u64).min(file_off + data.len() as u64);
                if page_off >= page_end {
                    continue;
                }
                let src_skip = (page_off - file_off) as usize;
                let n = (page_end - page_off) as usize;
                copy_into_page(
                    page.pfn as u64,
                    (page_off % PAGE_SIZE as u64) as usize,
                    data[src_skip..src_skip + n].as_ptr(),
                    n,
                );
                redirty_if_in_writeback(page);
            }
        }
        drop(entry);
    }

    /// Write-through populate (perf-mm lane, 2026-10-31): the write path's
    /// coherence twin of `writeback_update_range`. First updates every
    /// EXISTING entry in the written range (identical semantics), then
    /// INSERTS the run of pages the write FULLY covers as clean cache
    /// frames — the reference kernel's buffered-write shape: a file that
    /// was just written then mmap'd/read faults from the cache instead of
    /// repopulating through the read machinery on first touch (measured
    /// pmm-decomp: cold fault 14.1 us/page vs warm 0.94 us/page — a 20x
    /// class gap on the p3c shape; the reference kernel populates its
    /// cache at write time, so its "cold" shape is our warm one).
    ///
    /// Partially covered pages (the head/tail of an unaligned write) are
    /// NOT inserted — the uncovered bytes are unknown here; their first
    /// fault populates through the read path as before. Inserted frames
    /// are CLEAN (the write already committed these bytes through the
    /// buffer cache), so the dirty-flush and eviction paths treat them
    /// exactly like read-cached pages.
    ///
    /// The full-page run is contiguous in `data` by construction, so the
    /// insert goes through `insert_batch` (ONE wlock + ONE per-inode lock
    /// + power-of-two buddy allocations for the whole run) instead of a
    /// per-page `insert` — the append/copy rows must not pay a lock round
    /// trip per page.
    pub fn writeback_populate_range(
        &self,
        fs_id: u64,
        ino: u64,
        file_off: u64,
        data: &[u8],
        skip_pfn: u64,
    ) {
        self.writeback_populate_range_multi(fs_id, ino, file_off, data, &[skip_pfn]);
    }

    /// Multi-source twin (the run-batched flush passes every source
    /// frame's PFN — see writeback_update_range_multi).
    pub fn writeback_populate_range_multi(
        &self,
        fs_id: u64,
        ino: u64,
        file_off: u64,
        data: &[u8],
        skip_pfns: &[u64],
    ) {
        if data.is_empty() {
            return;
        }
        // Existing entries first — same-body update (an inserted page
        // below carries exactly its slice of `data`, so there is no
        // second copy for fresh frames).
        self.writeback_update_range_multi(fs_id, ino, file_off, data, skip_pfns);

        let len = data.len() as u64;
        let first_index = file_off / PAGE_SIZE as u64;
        let last_index = (file_off + len - 1) / PAGE_SIZE as u64;

        // The fully covered run is the interior of [first, last]: drop a
        // partial head and a partial tail.
        let mut run_first = first_index;
        if file_off % PAGE_SIZE as u64 != 0 {
            run_first += 1;
        }
        let mut run_last = last_index;
        if (file_off + len) % PAGE_SIZE as u64 != 0 {
            run_last = run_last.saturating_sub(1);
        }
        if run_first > run_last {
            return;
        }
        let src = (run_first * PAGE_SIZE as u64 - file_off) as usize;
        let n = ((run_last - run_first + 1) * PAGE_SIZE as u64) as usize;
        // Bounds are exact: run pages are fully inside [file_off,
        // file_off+len), so src+n <= data.len().
        if src + n > data.len() {
            return;
        }
        self.insert_batch(fs_id, ino, run_first, PAGE_SIZE, &data[src..src + n]);
    }

    /// Collect up to `out.len()` dirty pages in [first_index, last_index]
    /// (inclusive), PINNING each (ref++) so its frame cannot be freed
    /// while the caller flushes it OUTSIDE all pcache locks. Fills `out`
    /// with (page_index, pfn) pairs; returns the count collected. Callers
    /// MUST balance every collected entry with `flush_done`.
    ///
    /// DIRTY BIT AT COLLECTION (the reference's clear_page_dirty_for_io):
    /// a frame no mapping pins hands its dirty bit to the flush here, when
    /// the write-back STARTS, and `writeback` is set in its place. The old
    /// rule cleared the bit when the flush ENDED (flush_done at pin count
    /// zero) whatever had happened to the frame meanwhile: a write(2) that
    /// landed in the page during the flush (in the ftest01 shape: the same
    /// page, the second half of a 4 KiB block) found the bit already set,
    /// set it again to no effect, and the flush's completion cleared
    /// it. The bytes stayed in the frame, were never written back, and the
    /// inode-table size stopped one chunk behind the file (LTP ftest01,
    /// ftest05, ftest07: the size fstat reported fell back after a
    /// sync(2) of another process). In the reference a write during
    /// write-back sets the dirty bit again and the page is written a
    /// second time; a write into a frame collected here does the same,
    /// because the bit is already clear.
    ///
    /// PROGRESS RULE (session 26): a collected page whose mapping is
    /// still up KEEPS its dirty bit (no hardware dirty tracking: the
    /// mapper may store again), so a caller looping "collect until empty"
    /// would re-collect the same leading pages forever: the first msync
    /// of any file with >out.len() live-mapped dirty pages hung in an
    /// unbounded write loop. Callers therefore resume from the LAST
    /// COLLECTED index: pass `first_index = last_collected + 1` on the
    /// next call within one flush operation (the entries collected but
    /// not yet flushed keep their pins, and are skipped naturally by the
    /// advanced range).
    pub fn collect_dirty_range(
        &self,
        fs_id: u64,
        ino: u64,
        first_index: u64,
        last_index: u64,
        out: &mut [(u64, u64)],
    ) -> usize {
        let key = cache_key(fs_id, ino);
        if out.is_empty() {
            return 0;
        }
        let Some(entry) = self.lookup_claimed(key) else {
            return 0;
        };
        let n = {
            let mut g = entry.lock.lock();
            let mut n = 0usize;
            for (&idx, page) in g.range_mut(first_index..=last_index) {
                if n == out.len() {
                    break;
                }
                if page.invalidated || !page.dirty.load(Ordering::Acquire) {
                    continue;
                }
                if page.count_locked() == 0 {
                    dirty_account_transition(page, false);
                    page.writeback.store(true, Ordering::Release);
                    entry.writeback.fetch_add(1, Ordering::Release);
                    WRITEBACK_FRAMES.fetch_add(1, Ordering::Release);
                    FL_CLEARED.fetch_add(1, Ordering::Relaxed);
                } else {
                    FL_KEPT_PIN.fetch_add(1, Ordering::Relaxed);
                }
                page.pin_locked();
                out[n] = (idx, page.pfn as u64);
                n += 1;
            }
            n
        };
        drop(entry);
        n
    }

    /// Does a flush of (fs, ino) hold a frame whose write-back has not
    /// ended? Those bytes exist only in the flush's staged copy.
    pub fn writeback_in_flight(&self, fs_id: u64, ino: u64) -> bool {
        let key = cache_key(fs_id, ino);
        self.lookup_claimed(key)
            .is_some_and(|entry| entry.writeback.load(Ordering::Acquire) != 0)
    }

    /// Wait until no flush of (fs, ino) is in flight.
    ///
    /// The reference's truncate waits for the write-back of the pages it
    /// removes before it frees a block (filemap_write_and_wait_range,
    /// and truncate_inode_pages locking each page in turn). A flush that
    /// staged a page holds bytes that exist nowhere else (it took the
    /// frame's dirty bit), so a truncate that went on regardless would
    /// either retire the page and drop them (the write it acknowledged
    /// was lost: LTP ftest01's written chunks read back as zeros), or
    /// free the blocks under the staged page and have the flush write
    /// them into a block the allocator has handed out again. Uninterruptible,
    /// like the reference's wait_on_page_writeback: a flush that never
    /// ends is a hang the deadlock watchdog reports, not a condition to
    /// paper over.
    ///
    /// Returns false without waiting when the caller cannot sleep
    /// (`writeback_wait_possible`): the caller then has no guarantee that
    /// the file's write-backs ended.
    pub fn wait_writeback_idle(&self, fs_id: u64, ino: u64) -> bool {
        if !writeback_wait_possible() {
            return false;
        }
        crate::wait_event!(&WRITEBACK_WAIT, !self.writeback_in_flight(fs_id, ino));
        true
    }

    /// Does any flush hold a frame, of any file?
    pub fn writeback_in_flight_any(&self) -> bool {
        WRITEBACK_FRAMES.load(Ordering::Acquire) != 0
    }

    /// Wait until no flush holds a frame of any file (sync(2): every
    /// frame a flush carries holds bytes that are nowhere else). Same
    /// return contract as `wait_writeback_idle`.
    pub fn wait_all_writeback_idle(&self) -> bool {
        if !writeback_wait_possible() {
            return false;
        }
        crate::wait_event!(&WRITEBACK_WAIT, !self.writeback_in_flight_any());
        true
    }

    /// Is `pfn` still the live frame cached at `page_index` of (fs, ino)?
    /// A flush that staged a page asks this under the ext4 big lock
    /// before it writes the staged bytes: a truncate or a punch that ran
    /// since the collection retired the frame (invalidated, or removed
    /// and replaced by a younger frame), and the staged bytes are data of
    /// a file range that no longer exists; the reference's write-back
    /// cannot outlive the truncate that removes its page.
    pub fn frame_is_live(&self, fs_id: u64, ino: u64, page_index: u64, pfn: u64) -> bool {
        let key = cache_key(fs_id, ino);
        let Some(entry) = self.lookup_claimed(key) else {
            return false;
        };
        let out = {
            let g = entry.lock.lock();
            g.get(&page_index)
                .is_some_and(|page| !page.invalidated && page.pfn as u64 == pfn)
        };
        drop(entry);
        out
    }

    /// Highest byte offset covered by a DIRTY entry of this (fs, inode):
    /// `(max dirty page index + 1) * PAGE_SIZE`. None when no dirty pages.
    /// A frame a flush took and has not finished writing counts as dirty
    /// here: its bytes are still only in the cache.
    ///
    /// Buffered-write revival guard (delayed allocation, 2026-11): a VFS
    /// inode re-instantiated from disk (icache evicted it between a
    /// buffered write and its writeback) carries the ON-DISK size, which
    /// lags the dirty frames still living in the cache — reads clamp at
    /// the stale size and the written bytes vanish until writeback.
    /// `create_vfs_inode_in` lifts the fresh cached size to at least this
    /// bound so the frames stay readable (the reference kernel pins a
    /// dirty inode in its own cache until writeback completes — same
    /// contract, different mechanism).
    pub fn dirty_extent_hint(&self, fs_id: u64, ino: u64) -> Option<u64> {
        let key = cache_key(fs_id, ino);
        let entry = self.lookup_claimed(key)?;
        let out = {
            let g = entry.lock.lock();
            // BTreeMap iterates in key order: the LAST dirty entry has the
            // highest index.
            let last = g.iter().rev().find(|(_, p)| !p.invalidated && p.unwritten())?;
            Some((last.0 + 1) * PAGE_SIZE as u64)
        };
        drop(entry);
        out
    }

    /// Exact EOF of the surviving dirty tail of (fs, inode): None when no
    /// dirty pages, else `min(dirty_eof, rounded extent of the surviving
    /// dirty pages)`. The min() makes a stale-high watermark (writeback
    /// already cleaned the highest pages) safe: the lift never exceeds
    /// what the surviving frames cover, and any written-back prefix is
    /// covered by the on-disk size the caller already has.
    pub fn dirty_tail_eof(&self, fs_id: u64, ino: u64) -> Option<u64> {
        let key = cache_key(fs_id, ino);
        let entry = self.lookup_claimed(key)?;
        let out = {
            let g = entry.lock.lock();
            let last = g.iter().rev().find(|(_, p)| !p.invalidated && p.unwritten())?;
            let extent = (last.0 + 1) * PAGE_SIZE as u64;
            Some(core::cmp::min(
                entry.dirty_eof.load(Ordering::Acquire),
                extent,
            ))
        };
        drop(entry);
        out
    }

    /// Record a buffered-write published EOF (delayed allocation): the
    /// CAS-max watermark consulted by `dirty_tail_eof` when a VFS inode
    /// is revived with dirty frames beyond the on-disk size. No-op when
    /// the inode has no cache entry (nothing dirty to lift later).
    pub fn note_dirty_eof(&self, fs_id: u64, ino: u64, eof: u64) {
        let key = cache_key(fs_id, ino);
        if let Some(entry) = self.lookup_claimed(key) {
            let mut cur = entry.dirty_eof.load(Ordering::Relaxed);
            while eof > cur {
                match entry.dirty_eof.compare_exchange(
                    cur,
                    eof,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(c) => cur = c,
                }
            }
            drop(entry);
        }
    }

    /// sync(2)/syncfs(2)/shutdown writeback (delayed allocation,
    /// 2026-11): flush EVERY dirty (fs, inode) entry through the ext4
    /// write machinery — the buffered-write counterpart of
    /// `bio::sync_buffers`. Buffered write(2) leaves data ONLY in dirty
    /// page-cache frames; draining the buffer cache alone would persist
    /// nothing of them.
    ///
    /// Shape: chunked slot-table scan (fixed arrays — no allocation under
    /// wlock), NO pcache lock held across the flush I/O (R-WRITESTORM-1),
    /// live inodes resolved via the ext4 writeback resolver (the icache
    /// first, then a fresh inode materialized from the on-disk inode — a
    /// cache miss may cost performance, never data: the old "miss = skip"
    /// contract silently DROPPED every dirty frame of an inode the
    /// bounded icache had evicted — the sync(2) data-loss bug),
    /// single pass — pages dirtied by a racing writer after their slot
    /// was scanned remain for the next sync (the reference kernel's
    /// sync(2) is not a quiescent point either).
    ///
    /// Returns the (fs_id, ino) targets whose dirty pages were flushed —
    /// the caller persists their data blocks first and their inode-table
    /// blocks afterwards (the ordered-data discipline: data first,
    /// metadata last).
    ///
    /// A frame another flush carries is not dirty (the dirty bit went to
    /// that flush at its collection), so the scan below does not find the
    /// file: its bytes are in the flush's staged copy only. When any flush
    /// is in flight the drain waits for all of them (the reference's
    /// sync_filesystem runs its write-back WB_SYNC_ALL, which waits for
    /// the pages in flight) and makes ONE more pass for the frames a
    /// completed flush failed to write: they are dirty again.
    pub fn flush_all_dirty(&self) -> alloc::vec::Vec<(u64, u64)> {
        let mut flushed_targets: alloc::vec::Vec<(u64, u64)> = alloc::vec::Vec::new();
        self.flush_dirty_pass(&mut flushed_targets);
        if self.writeback_in_flight_any() && self.wait_all_writeback_idle() {
            self.flush_dirty_pass(&mut flushed_targets);
        }
        flushed_targets
    }

    /// One scan of the slot table, flushing every file that has a dirty
    /// frame (see `flush_all_dirty`).
    fn flush_dirty_pass(&self, flushed_targets: &mut alloc::vec::Vec<(u64, u64)>) {
        const PASS: usize = 32;
        let mut work: [(u64, u64); PASS] = [(0, 0); PASS];
        let mut resume: usize = 0;
        loop {
            let mut n = 0usize;
            {
                let _w = self.wlock.lock();
                // SAFETY: wlock excludes removal, so each claimed slot's
                // reference is stable and the entry is alive.
                'outer: for si in resume..PC_TABLE_CAP {
                    let p = self.slots[si].0.load(Ordering::Acquire);
                    if p.is_null() || p as usize == PC_TOMBSTONE_BITS {
                        continue;
                    }
                    let entry = crate::fs::edges::raw_ref(p);
                    let has_dirty = {
                        let g = entry.lock.lock();
                        g.iter()
                            .any(|(_, pg)| !pg.invalidated && pg.dirty.load(Ordering::Acquire))
                    };
                    if has_dirty {
                        work[n] = (entry.fs_id, entry.ino);
                        n += 1;
                        if n == PASS {
                            resume = si + 1;
                            break 'outer;
                        }
                    }
                }
            }
            // Best-effort re-entrancy gate (same one shrink_reclaim
            // uses): a concurrent reclaim inside our flush's allocations
            // degrades to clean-only instead of piling a second flush.
            let guarded = WRITEBACK_GUARD
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok();
            for i in 0..n {
                let (fs_id, ino) = work[i];
                // Liveness: the writeback resolver NEVER gives up on a
                // collected dirty inode — the icache is a bounded cache
                // and a miss must not cost the file its dirty frames
                // (the fi-lane sync(2) data loss: an 8 MB file's 2048
                // dirty pages were collected and then skipped because
                // the icache had evicted the inode).
                if let Some(inode) = crate::fs::ext4::resolve_writeback_inode(fs_id, ino) {
                    let flushed =
                        crate::fs::ext4::file::ext4_flush_dirty_inode(&inode, 0, u64::MAX);
                    // A second pass may flush a file the first pass
                    // listed already: the caller syncs each target once.
                    if flushed > 0 && !flushed_targets.contains(&(fs_id, ino)) {
                        flushed_targets.push((fs_id, ino));
                    }
                }
                // (reclaim) The pages are clean now and this engine's
                // reference is gone: an inode nothing else holds (a file
                // unlinked while it had dirty pages) leaves the inode
                // cache here. Nothing happens while a file still holds it.
                crate::fs::inode::icache_release(ino, fs_id);
            }
            if guarded {
                WRITEBACK_GUARD.store(false, Ordering::Release);
            }
            if n < PASS {
                break; // table exhausted
            }
        }
    }

    /// Complete a flush cycle for entries collected by `collect_dirty_range`:
    /// drop the flush pin, and end the write-back the collection started.
    /// The dirty bit is NOT touched here: it went to the flush at
    /// collection (see there) and comes back only when the flush's write
    /// did not verifiably reach the file (`ok` false), as in the
    /// reference's redirty_page_for_writepage. A frame no flush took the
    /// bit from (a mapping pins it) stays dirty throughout, so the next
    /// sync rewrites the page whatever a mapper stored meanwhile: the
    /// conservative v1 substitute for hardware dirty tracking. Concurrent
    /// mapper stores racing the flush are last-writer-wins (POSIX
    /// accepted for unsynchronized msync). An entry invalidated meanwhile
    /// (truncate or unlink raced the flush) is discarded: its frame is
    /// released here when this was its last pin.
    ///
    /// `entries`: (page_index, pfn, write_ok) — a FAILED or short write
    /// keeps the page dirty for the next sync: the frame may be the only
    /// surviving copy, and marking it clean would make it evictable and
    /// its data silently losable.
    pub fn flush_done(&self, fs_id: u64, ino: u64, entries: &[(u64, u64, bool)]) {
        if entries.is_empty() {
            return;
        }
        let key = cache_key(fs_id, ino);
        let Some(entry) = self.lookup_claimed(key) else {
            return;
        };
        let emptied = {
            let mut g = entry.lock.lock();
            for &(page_index, _pfn, write_ok) in entries {
                if let Some(page) = g.get_mut(&page_index) {
                    // The flush pinned this frame at collection; while it
                    // holds that pin nothing removes or replaces the
                    // entry (reap and eviction both need a zero count),
                    // so the frame found by index is the collected one.
                    let decremented = page.unpin_locked();
                    if page.writeback.swap(false, Ordering::AcqRel) {
                        // This flush owned the dirty bit it took.
                        entry.writeback.fetch_sub(1, Ordering::Release);
                        WRITEBACK_FRAMES.fetch_sub(1, Ordering::Release);
                        if !page.invalidated && !write_ok {
                            dirty_account_transition(page, true);
                        }
                    }
                    if !write_ok {
                        FL_KEPT_FAIL.fetch_add(1, Ordering::Relaxed);
                    }
                    if decremented
                        && page.count_locked() == 0
                        && page.invalidated
                        && page.take_released_locked()
                    {
                        let pfn = page.pfn;
                        dirty_account_removed(page);
                        g.remove(&page_index);
                        if let Some(page_desc) = page_desc(pfn) {
                                lru::page_remove_lru(page_desc);
                        }
                        release_page_frame(pfn);
                        self.total_pages.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            }
            // An inode whose last entry was an invalidated frame released
            // here must not leave a permanent empty InodePageCache behind.
            g.is_empty()
        };
        if emptied {
            self.remove_entry(key, &entry);
        }
        drop(entry);
        // A truncate, a punch or a write-and-wait caller waiting for
        // write-backs (wait_writeback_idle, wait_all_writeback_idle)
        // re-checks on the wake.
        WRITEBACK_WAIT.wake_up_all();
    }

    /// Invalidate all cached pages for a given inode.
    /// Called after writes or truncates to prevent stale data.
    ///
    /// R7-C2: pages with an active reader pin (ref_count > 0) are marked
    /// `invalidated` instead of being freed under the reader's feet —
    /// the final put() releases them, and get() serves a miss meanwhile
    /// so no stale data is ever returned.
    ///
    /// The per-pass doom list is a FIXED array: no allocation may run
    /// under the per-inode lock (R-WRITESTORM-1 — the reclaim slowpath
    /// could reach evict_one → the same entry's per-inode lock). A full
    /// pass loops until an under-full pass proves everything is done;
    /// every full pass frees 64 pages, so this terminates.
    pub fn invalidate_inode(&self, fs_id: u64, ino: u64) {
        let key = cache_key(fs_id, ino);
        let Some(entry) = self.lookup_claimed(key) else {
            return;
        };
        const PASS_MAX: usize = 64;
        loop {
            let mut doomed: [(u64, usize); PASS_MAX] = [(0, 0); PASS_MAX];
            let mut n = 0usize;
            let emptied = {
                let mut g = entry.lock.lock();
                for (&idx, page) in g.iter_mut() {
                    if n == PASS_MAX {
                        break;
                    }
                    // PCACHE_RO alias guard (perf-gap-hunt): a MAPPED frame
                    // with no pin must die exactly like a PINNED one —
                    // invalidated now, reclaimed by the eviction walk's
                    // mapcount check once the last mapping drops.
                    let mapped = {
                        // INV-FRAME-1: read-only is_mapped under the inode
                        // lock.
                        page_desc(page.pfn).is_some_and(|pd| pd.is_mapped())
                    };
                    if page.ref_count.load(Ordering::Acquire) == 0 && !mapped {
                        page.invalidated = true; // marker; removed below
                        doomed[n] = (idx, page.pfn);
                        n += 1;
                    } else {
                        page.invalidated = true; // pinned/mapped: dies on its final put/eviction
                    }
                }
                // Remove the doomed entries while the lock still covers
                // the map; the frames are freed right here (release does
                // not allocate — it ran under the old global lock too).
                for &(idx, pfn) in &doomed[..n] {
                    if let Some(removed) = g.remove(&idx) {
                        dirty_account_removed(&removed);
                    }
                    if let Some(page_desc) = page_desc(pfn) {
                            lru::page_remove_lru(page_desc);
                    }
                    release_page_frame(pfn);
                }
                if n > 0 {
                    self.total_pages.fetch_sub(n as u32, Ordering::Relaxed);
                }
                g.is_empty()
            };
            if emptied {
                self.remove_entry(key, &entry);
            }
            if n < PASS_MAX {
                break;
            }
            // Full pass — more unreferenced pages may remain. Loop.
        }
        drop(entry);
    }

    /// Range-bounded twin of `invalidate_inode` (tmpfs truncate, fsx-linux
    /// family): identical doom/invalidation discipline, but only pages at
    /// index >= `from_page` are touched — a byte-granular ftruncate keeps
    /// every page index < ceil(new_size/PAGE) (its partial last page's
    /// tail is zeroed in-frame by the caller via
    /// `writeback_update_range_stale`, mirroring the node-side tail zero).
    pub fn invalidate_inode_range(&self, fs_id: u64, ino: u64, from_page: u64) {
        self.invalidate_inode_span(fs_id, ino, from_page, u64::MAX);
    }

    /// Span-bounded twin of `invalidate_inode` (falloc-wedge lane,
    /// 2026-11-16): only pages at index in [from_page, to_page_excl) are
    /// touched — ext4 PUNCH_HOLE kills exactly its fully-covered pages
    /// with this (the reference truncate_pagecache_range shape); the
    /// punch's partial EDGE pages must survive (they hold live bytes
    /// outside the punched range) and are zero-sliced by the caller via
    /// `writeback_update_range_stale`. The whole-inode form must NOT be
    /// used for range deletions: it drops STILL-DIRTY delayed-allocation
    /// pages too, and outside the deleted range those frames are the
    /// ONLY copy of already-acknowledged writes (the fallocate05/06
    /// data-loss face).
    /// Same invariants as the whole-entry form: unreferenced frames are
    /// freed here; pinned/mapped ones are marked and die on their final
    /// put/eviction; no allocation under any lock (fixed 64-entry doom
    /// list, multi-pass loop).
    pub fn invalidate_inode_span(
        &self,
        fs_id: u64,
        ino: u64,
        from_page: u64,
        to_page_excl: u64,
    ) {
        let key = cache_key(fs_id, ino);
        let Some(entry) = self.lookup_claimed(key) else {
            return;
        };
        const PASS_MAX: usize = 64;
        loop {
            let mut doomed: [(u64, usize); PASS_MAX] = [(0, 0); PASS_MAX];
            let mut n = 0usize;
            let emptied = {
                let mut g = entry.lock.lock();
                for (&idx, page) in g.iter_mut() {
                    if idx < from_page || idx >= to_page_excl {
                        continue; // outside the doomed span: not this call's business
                    }
                    if n == PASS_MAX {
                        break;
                    }
                    // PCACHE_RO alias guard (perf-gap-hunt): a MAPPED frame
                    // with no pin must die exactly like a PINNED one —
                    // invalidated now, reclaimed by the eviction walk's
                    // mapcount check once the last mapping drops.
                    let mapped = {
                        // INV-FRAME-1: read-only is_mapped under the inode
                        // lock.
                        page_desc(page.pfn).is_some_and(|pd| pd.is_mapped())
                    };
                    if page.ref_count.load(Ordering::Acquire) == 0 && !mapped {
                        page.invalidated = true; // marker; removed below
                        doomed[n] = (idx, page.pfn);
                        n += 1;
                    } else {
                        page.invalidated = true; // pinned/mapped: dies on its final put/eviction
                    }
                }
                for &(idx, pfn) in &doomed[..n] {
                    if let Some(removed) = g.remove(&idx) {
                        dirty_account_removed(&removed);
                    }
                    if let Some(page_desc) = page_desc(pfn) {
                            lru::page_remove_lru(page_desc);
                    }
                    release_page_frame(pfn);
                }
                if n > 0 {
                    self.total_pages.fetch_sub(n as u32, Ordering::Relaxed);
                }
                g.is_empty()
            };
            if emptied {
                self.remove_entry(key, &entry);
            }
            if n < PASS_MAX {
                break;
            }
            // Full pass — more unreferenced pages may remain. Loop.
        }
        drop(entry);
    }

    // ==================== writer-side ops (wlock) ====================

    /// Insert a newly-read page into the cache.
    /// If the page already exists, just leaves it alone (its pin is the
    /// caller's next get).
    pub fn insert(&self, fs_id: u64, ino: u64, page_index: u64, _block_nr: u64, data: &[u8]) {
        self.insert_ext(fs_id, ino, page_index, _block_nr, data, false);
    }

    /// Buffered-write insert (delayed allocation, 2026-11): the SAME body
    /// as `insert` but the entry is born DIRTY. A clean-then-mark_dirty
    /// sequence has a window where an eviction (another CPU's insert or
    /// shrink) could reclaim the just-inserted unreferenced clean page
    /// before the dirty bit lands — silently dropping a write(2) that
    /// already returned success. Dirty-at-insert removes the window:
    /// evict_one_locked skips dirty pages by design.
    ///
    /// `data` may be EMPTY (zero-fill the whole frame — a fresh tail page
    /// whose uncovered bytes are hole/beyond-EOF zeros); as with `insert`,
    /// bytes past `data.len()` are zeroed, so a partial head page is
    /// materialized by passing only its known prefix... callers that need
    /// scattered coverage copy through a pinned frame instead (get → copy
    /// → put, see the buffered-write path).
    ///
    /// Returns TRUE when this call installed the frame, FALSE when the
    /// page was already cached (the caller's data did NOT land — a racing
    /// writer won the insert; re-loop through get/copy to publish it).
    pub fn insert_dirty(&self, fs_id: u64, ino: u64, page_index: u64, data: &[u8]) -> bool {
        self.insert_ext(fs_id, ino, page_index, 0, data, true)
    }

    /// USER-memory twin of [`Self::insert_dirty`] (BUFW-2X): the frame is
    /// filled by the ONE user→frame copy OUTSIDE every lock (a usercopy
    /// under the per-inode spinlock would be unsound — its fault path can
    /// sleep), then installed born-dirty through `insert_ext`'s verdict
    /// discipline (duplicate / lazy-reap / revive-in-place, R8-3 and
    /// FXW-SQUAT included). A faulting page is never installed: its
    /// zero-filled tail would tear the page's base content beyond the
    /// landed prefix — the frame is freed and FAULT is reported so the
    /// caller ends the write with short-write/EFAULT semantics.
    /// Mapped-but-not-resident user pages do NOT fault here (the uaccess
    /// trap handler demand-fills them).
    pub fn insert_dirty_user(
        &self,
        fs_id: u64,
        ino: u64,
        page_index: u64,
        user_src: usize,
        len: usize,
    ) -> DirtyUserOutcome {
        let key = cache_key(fs_id, ino);

        // R-WRITESTORM-1: allocate + fill BEFORE any pcache lock (the
        // alloc slowpath self-deadlock rule; see insert_ext).
        let phys_addr = alloc_page(GfpFlags::GFP_KERNEL);
        if phys_addr == 0 {
            return DirtyUserOutcome::Contention;
        }
        let copy_len = core::cmp::min(len, PAGE_SIZE);
        // The named user->frame edge (INV-PC-PAGECOPY + the extable
        // primitive's contract: faults return the uncopied tail).
        let uncopied = copy_user_into_page((phys_addr >> 12) as u64, 0, user_src, copy_len);
        if uncopied > 0 {
            // No byte of this page becomes visible; the frame was never
            // stamped or published, so a plain free suffices.
            free_page(phys_addr);
            return DirtyUserOutcome::Fault;
        }

        STAT_MISSES.fetch_add(1, Ordering::Relaxed);

        // First-touch Arc allocation outside wlock (same rule).
        let mut fresh = Some(Arc::new(InodePageCache::new(key, fs_id, ino)));
        let mut parked: PcParkBatch = [const { None }; PC_PARK_BATCH];

        let verdict;
        {
            let w = self.wlock.lock();

            // Eviction headroom (same progress-bounded shape as insert_ext).
            while self.total_pages.load(Ordering::Relaxed) as usize >= max_cached_pages() {
                if !self.evict_one_locked(&w, &mut parked) {
                    break;
                }
            }

            let Some(entry) = self.table_publish(&w, key, &mut fresh) else {
                drop(w);
                self.flush_parked(&mut parked);
                free_page(phys_addr);
                return DirtyUserOutcome::Contention;
            };

            // Dedup verdict + install in ONE per-inode hold; the in-lock
            // data hop for the duplicate/revive arms is a frame→frame
            // memcpy from the pre-filled fresh frame (never a usercopy).
            let mut outcome = DirtyUserOutcome::Installed;
            let mut fresh_unused = false;
            {
                let mut g = entry.lock.lock();

                if g.contains_key(&page_index) {
                    let reap = {
                        let stale = g.get(&page_index).expect("contains_key");
                        if !stale.invalidated {
                            false
                        } else {
                            let mapped =
                                page_desc(stale.pfn).is_some_and(|pd| pd.is_mapped());
                            stale.ref_count.load(Ordering::Acquire) == 0 && !mapped
                        }
                    };
                    if reap {
                        let stale = g.remove(&page_index).expect("contains_key");
                        dirty_account_removed(&stale);
                        if let Some(page_desc) = page_desc(stale.pfn) {
                                lru::page_remove_lru(page_desc);
                        }
                        release_page_frame(stale.pfn);
                        self.total_pages.fetch_sub(1, Ordering::Relaxed);
                        // fall through: the fresh frame installs below
                    } else if g.get(&page_index).expect("contains_key").retired_revivable() {
                        // REVIVE-IN-PLACE with the pre-filled frame's
                        // bytes (insert_ext's twin; the data hop is
                        // frame→frame, kernel memory only).
                        let stale = g.get_mut(&page_index).expect("contains_key");
                        stale.invalidated = false;
                        let pfn = stale.pfn;
                        // Frame-to-frame revive (the named edge owns the copy).
                        copy_page_page(pfn_to_phys(pfn), phys_addr as usize, copy_len);
                        dirty_account_transition(stale, true);
                        fresh_unused = true; // data landed; frame freed below
                    } else {
                        // A fresh duplicate, or a retired frame a flush is
                        // still writing back: the caller re-loops through
                        // pin-and-copy (same contract as insert_dirty
                        // returning false).
                        outcome = DirtyUserOutcome::Contention;
                        fresh_unused = true;
                    }
                }
                if !fresh_unused {
                    let pfn = phys_addr / PAGE_SIZE;
                    if let Some(pd) = page_desc(pfn) {
                        pd.set_page_type(PageType::PageCache);
                        pd.set_flag(PageFlag::UpToDate);
                        pd.set_mapping(key as usize as *mut core::ffi::c_void);
                        pd.set_index(page_index as usize);
                        lru::page_add_file_lru_young(pd);
                    }
                    g.insert(
                        page_index,
                        CachedPage {
                            pfn,
                            ref_count: AtomicU32::new(0),
                            invalidated: false,
                            released: core::sync::atomic::AtomicBool::new(false),
                            dirty: core::sync::atomic::AtomicBool::new(true),
                            writeback: core::sync::atomic::AtomicBool::new(false),
                        },
                    );
                    DIRTY_PAGES.fetch_add(1, Ordering::Relaxed);
                    self.total_pages.fetch_add(1, Ordering::Relaxed);
                }
            }
            drop(w);
            self.flush_parked(&mut parked);
            drop(entry);
            if fresh_unused {
                free_page(phys_addr);
            }
            verdict = outcome;
        }
        verdict
    }

    fn insert_ext(
        &self,
        fs_id: u64,
        ino: u64,
        page_index: u64,
        _block_nr: u64,
        data: &[u8],
        dirty: bool,
    ) -> bool {
        let key = cache_key(fs_id, ino);

        // R-WRITESTORM-1: allocate the frame BEFORE taking any pcache
        // lock. alloc_page(GFP_KERNEL) can enter synchronous direct
        // reclaim (page_alloc.rs slowpath), which reaches
        // vmscan::try_to_free_pages -> PageCache::shrink -> wlock —
        // allocating under the lock self-deadlocks the CPU on its own
        // spinlock. Under the OH /data write storm (memory pressure makes
        // the zone slowpath routine) that wedged BOTH CPUs spinning on
        // PAGE_CACHE while the ext4 big-lock holder sat inside insert()
        // (oh b120/b121 deadlock watchdog: lock=...page_cache::PAGE_CACHE,
        // preceded by EXT4-BIGLOCK-STALL).
        let phys_addr = alloc_page(GfpFlags::GFP_KERNEL);
        if phys_addr == 0 {
            return false;
        }

        STAT_MISSES.fetch_add(1, Ordering::Relaxed);

        // The first-touch Arc allocation ALSO stays outside wlock for the
        // same reason. Pre-allocated speculatively; dropped unused when
        // the entry already exists.
        let mut fresh = Some(Arc::new(InodePageCache::new(key, fs_id, ino)));
        let mut parked: PcParkBatch = [const { None }; PC_PARK_BATCH];

        {
            let w = self.wlock.lock();

            // Evict if needed (with progress check to prevent infinite loop
            // when all cached pages have ref_count > 0). The frame is already
            // in hand, so exceeding the soft cap by a page here is harmless —
            // the next insert evicts. The parked batch bounds the loop too
            // (emptied entries park there; they are drained right after the
            // wlock drops — the overshoot is the old soft-cap latitude).
            while self.total_pages.load(Ordering::Relaxed) as usize >= max_cached_pages() {
                if !self.evict_one_locked(&w, &mut parked) {
                    break; // Cannot evict — all pages in use
                }
            }

            let Some(entry) = self.table_publish(&w, key, &mut fresh) else {
                // Table full (or no fresh entry): degrade to no-cache —
                // the page is simply not cached; correctness unaffected.
                drop(w);
                self.flush_parked(&mut parked);
                free_page(phys_addr);
                return false;
            };

            // Dedup verdict + install in ONE per-inode hold. A duplicate
            // never returns from inside the guards — the frame return is
            // scheduled here and executed after all locks drop.
            let mut duplicate = false;
            // Revive-in-place of a retired-but-live squatter (see the
            // REVIVE-IN-PLACE block below): the caller's data landed in
            // the existing frame, so the call reports success while the
            // pre-allocated frame is still freed like a duplicate's.
            let mut revived = false;
            {
                let mut g = entry.lock.lock();

                // If already cached and fresh, nothing to do. (R7-C2:
                // insert used to bump ref_count with no matching put — a
                // permanent pin leak that defeated eviction and pinned
                // stale data forever.) R8-3: an invalidated-but-still-
                // pinned entry — the final put() owns the old frame; the
                // previous code freed the new frame HERE regardless of
                // ref_count, handing the pinned reader a freed physical
                // page (exactly what invalidate_inode promises not to
                // do). Skip caching this read; the old entry dies via
                // its refcount. The pre-allocated frame is unused on
                // all paths — returned below.
                //
                // LAZY REAP (FXW-SQUAT, fsx-linux ext4 face): an entry
                // retired by an earlier invalidate whose frame was
                // pinned/mapped BACK THEN can outlive its last
                // reference — put()'s per-page fallback removes such an
                // entry only when a put actually runs, and a frame whose
                // pins all evaporated through entry-replacement paths
                // never sees one. The retired entry then squats the page
                // index: every later insert (fd write populate, fault
                // bounce, zero fill) dedups against it and frees its own
                // fresh frame — the page can NEVER be cached again, and
                // the fault path falls to the private-copy arm (mapper
                // data invisible to every other face of the file). Two
                // resolutions live here: a retired entry with NO pin and
                // NO live mapping is REAPED (frame freed exactly like
                // invalidate's doomed path) so this insert installs the
                // new frame; a retired-but-LIVE one (pin or mapcount
                // held — the d37643abb KNOWN LIMIT) is REVIVED IN PLACE
                // with this insert's data (see the REVIVE-IN-PLACE arm
                // below) so the index resolves to current data and the
                // frame's every alias stays coherent.
                if g.contains_key(&page_index) {
                    let reap = {
                        let stale = g.get(&page_index).expect("contains_key");
                        if !stale.invalidated {
                            false
                        } else {
                            let mapped = {
                                page_desc(stale.pfn).is_some_and(|pd| pd.is_mapped())
                            };
                            stale.ref_count.load(Ordering::Acquire) == 0 && !mapped
                        }
                    };
                    if reap {
                        let stale = g.remove(&page_index).expect("contains_key");
                        dirty_account_removed(&stale);
                        if let Some(page_desc) = page_desc(stale.pfn) {
                                lru::page_remove_lru(page_desc);
                        }
                        release_page_frame(stale.pfn);
                        self.total_pages.fetch_sub(1, Ordering::Relaxed);
                        // fall through: the fresh frame installs below
                    } else if g.get(&page_index).expect("contains_key").retired_revivable() {
                        // REVIVE-IN-PLACE (fsx-linux ext4 face, the
                        // d37643abb KNOWN LIMIT): the squatter is
                        // retired-but-LIVE (pinned or still mapped — Rux
                        // never zaps PTEs), so it cannot be reaped, and
                        // failing this insert (the old `duplicate` arm)
                        // left the page PERMANENTLY uncachable: every
                        // populate deduped against the squatter and
                        // filemap faults bounced to the private-copy
                        // arm — mapper stores invisible to every other
                        // face of the file. Instead the entry is revived
                        // WITH THIS INSERT'S DATA: the frame is
                        // overwritten with exactly what a fresh install
                        // would carry (disk content on the read path,
                        // the written span for insert_dirty) and
                        // un-retired, so the index resolves to the
                        // current entry again and every alias — the old
                        // mapper's PTE included — is coherent through
                        // the ONE frame (the reference kernel's
                        // single-page-per-index shape; stores racing the
                        // revive are last-writer-wins, POSIX latitude).
                        // Pins, mapcount and LRU membership are
                        // untouched: their owners put exactly as before,
                        // into an entry that is a full citizen again.
                        // The pre-allocated frame is unused — freed
                        // below like a duplicate's. A frame a flush is
                        // still writing back is NOT revived
                        // (retired_revivable): the insert reports a
                        // duplicate, and the page stays retired until
                        // the flush's completion releases it.
                        let stale = g.get_mut(&page_index).expect("contains_key");
                        stale.invalidated = false;
                        let pfn = stale.pfn;
                        // Fill the revived frame (the named edge).
                        fill_page_from(pfn_to_phys(pfn), data);
                        // `dirty` is always touched through atomic ops
                        // (leg-54 note): the revived frame carries
                        // exactly this insert's content — clean for a
                        // read install (frame == disk), dirty for
                        // insert_dirty (bytes not yet persisted).
                        dirty_account_transition(stale, dirty);
                        revived = true;
                    } else {
                        duplicate = true;
                    }
                }
                if g.contains_key(&page_index) {
                    duplicate = true;
                } else {
                    let pfn = phys_addr / PAGE_SIZE;

                    // Mark page descriptor and add to LRU
                    if let Some(pd) = page_desc(pfn) {
                        pd.set_page_type(PageType::PageCache);
                        pd.set_flag(PageFlag::UpToDate);
                        // Store reverse-lookup info for eviction (the combined key)
                        pd.set_mapping(key as usize as *mut core::ffi::c_void);
                        pd.set_index(page_index as usize);
                        // Add to LRU_INACTIVE_FILE at the YOUNG end — must happen after
                        // setting flags. (Two-tier policy: young at head, reclaim from
                        // tail; linking at the tail made the eviction scan see the
                        // freshest page first.)
                        lru::page_add_file_lru_young(pd);
                    }

                    // Fill the fresh frame (the named edge).
                    fill_page_from(phys_addr as usize, data);

                    g.insert(
                        page_index,
                        CachedPage {
                            pfn,
                            ref_count: AtomicU32::new(0),
                            invalidated: false,
                            released: core::sync::atomic::AtomicBool::new(false),
                            dirty: core::sync::atomic::AtomicBool::new(dirty),
                            writeback: core::sync::atomic::AtomicBool::new(false),
                        },
                    );
                    if dirty {
                        DIRTY_PAGES.fetch_add(1, Ordering::Relaxed);
                    }
                    self.total_pages.fetch_add(1, Ordering::Relaxed);
                }
            }
            drop(w);
            self.flush_parked(&mut parked);
            drop(entry);
            if duplicate || revived {
                free_page(phys_addr);
            }
            !duplicate
        }
    }

    /// Bulk-insert a run of consecutive pages whose data lives in ONE
    /// contiguous buffer (`buf`, `block_size` bytes per page).
    ///
    /// The read-ahead path used to call `insert` per 4 KiB page: each call
    /// took the global lock, ran the eviction check, did a BTreeMap
    /// lookup+insert, allocated one order-0 frame, and copied 4 KiB —
    /// ~90µs/page under TCG, which was ~4x the cost of the underlying disk
    /// I/O (measured: 181ms insert vs 12ms device wait for an 8 MiB fill).
    /// This path amortizes all of it:
    /// - ONE wlock + ONE per-inode lock acquisition and ONE eviction pass
    ///   for the whole run;
    /// - power-of-two buddy allocations (up to 64 pages) instead of per-page
    ///   order-0 allocations;
    /// - ONE memcpy per buddy chunk instead of per page;
    /// - direct per-page inserts into the pre-resolved entry. Duplicate
    ///   frames never leak: a key already cached (or invalidated-but-pinned,
    ///   R8-3) is skipped and its freshly popped frame released right away.
    pub fn insert_batch(
        &self,
        fs_id: u64,
        ino: u64,
        first_index: u64,
        block_size: usize,
        buf: &[u8],
    ) {
        let _ = self.insert_batch_ext(fs_id, ino, first_index, block_size, BatchFill::Slice(buf), false);
    }

    /// Dirty-write twin of [`Self::insert_batch`] (DIO-CONC): installs the
    /// run's frames BORN DIRTY and returns how many leading pages were
    /// consumed (installed or overwritten). A page already cached when the
    /// batch reaches it is OVERWRITTEN with this batch's bytes and turned
    /// dirty — the read batch's skip-duplicate arm would silently drop the
    /// writer's data — and an early stop (OOM / table full) reports the
    /// consumed prefix so the caller falls back to its per-page path for
    /// the tail. This is the buffered-write(2) fast path: one wlock pass
    /// per 64 pages, order-0 batched allocations, unlocked memcpys (the
    /// per-page insert_dirty loop cost ~0.6 µs/page on the pair rig).
    pub fn insert_dirty_batch(
        &self,
        fs_id: u64,
        ino: u64,
        first_index: u64,
        block_size: usize,
        buf: &[u8],
    ) -> usize {
        self.insert_batch_ext(fs_id, ino, first_index, block_size, BatchFill::Slice(buf), true)
            .0
    }

    /// USER-memory twin of [`Self::insert_dirty_batch`] (BUFW-2X): the
    /// batch's frames are filled straight from user memory — ONE copy
    /// per page, user→frame, outside every lock (the reference kernel's
    /// copy_page_from_iter shape; the syscall staging buffer and its
    /// second copy are skipped). Returns (pages consumed from the front,
    /// user-fault flag). A user page that FAULTS the copy stops the
    /// batch at the previous page — the faulting page's bytes are never
    /// installed (its partially-copied frame is discarded: a zero-padded
    /// born-dirty install would tear the page's base content beyond the
    /// landed prefix); the caller's per-page path then meets the same
    /// fault head-on and applies the short-write/EFAULT semantics.
    /// Mapped-but-not-resident user pages do NOT fault here — the
    /// uaccess trap handler demand-fills them (exception-table copy).
    pub fn insert_dirty_batch_user(
        &self,
        fs_id: u64,
        ino: u64,
        first_index: u64,
        block_size: usize,
        user_src: usize,
        len: usize,
    ) -> (usize, bool) {
        self.insert_batch_ext(
            fs_id,
            ino,
            first_index,
            block_size,
            BatchFill::User { ptr: user_src, len },
            true,
        )
    }

    /// Shared body of the batch inserters. `mark_dirty` selects the write
    /// semantics (born-dirty installs, duplicate OVERWRITE — see
    /// insert_dirty_batch); the read shape keeps skip-duplicate.
    /// Returns (pages consumed from the front, user-fault flag); read
    /// callers ignore both.
    fn insert_batch_ext(
        &self,
        fs_id: u64,
        ino: u64,
        first_index: u64,
        block_size: usize,
        fill: BatchFill<'_>,
        mark_dirty: bool,
    ) -> (usize, bool) {
        // Early-return arms below (table-full, duplicate, revive-in-place)
        // free frames that the unlocked pre-stage ALREADY described as
        // cache pages (type/UpToDate/mapping/index — the perf-review
        // pre-marking). The zone's alloc path clears flags+refcount but
        // NOT type/mapping/index, so a frame discarded with its pre-mark
        // keeps claiming to be a LIVE cache entry for the rest of its
        // recycling life: free-side guards misfire (mmforensics' 2026-11-15
        // boot: 29 refused frees from insert_batch's own stack) and every
        // identity-consulting path misjudges the frame. Strip the identity
        // before every discard free — same stores release_page_frame does.
        #[inline]
        fn discard_prepared_frame(phys: usize) {
            if let Some(pd) = page_desc(phys / PAGE_SIZE) {
                // Frame was allocated by this batch's pre-stage (exclusive
                // ownership) and is being discarded.
                pd.set_page_type(PageType::Normal);
                pd.clear_flag(PageFlag::UpToDate);
                pd.set_mapping(core::ptr::null_mut());
                pd.set_index(0);
            }
            free_page(phys);
        }

        if block_size == 0 || fill.len() < block_size {
            return (0, false);
        }
        let npages = fill.len() / block_size;
        if npages <= 1 || block_size != PAGE_SIZE {
            if let BatchFill::User { .. } = fill {
                // A user batch of a single page (or a sub-frame block
                // size) saves nothing — report the whole span unconsumed
                // so the caller's per-page path (with its fault
                // semantics) serves it.
                return (0, false);
            }
            // Single page, or a block size that does not fill a frame (the
            // packed contiguous copy below would pack blocks without their
            // per-page zero padding) — per-page inserts keep that layout.
            let BatchFill::Slice(buf) = fill else { unreachable!() };
            let mut consumed = 0usize;
            for k in 0..npages {
                let end = core::cmp::min((k + 1) * block_size, buf.len());
                if mark_dirty {
                    if self.insert_dirty(fs_id, ino, first_index + k as u64, &buf[k * block_size..end]) {
                        consumed += 1;
                    } else {
                        // Duplicate cached page the per-page write path
                        // never got to pin-copy: still consumed for the
                        // caller's accounting only when the bytes landed
                        // — insert_dirty returns false on duplicates, so
                        // stop here and let the per-page caller serve it.
                        break;
                    }
                } else {
                    self.insert(
                        fs_id,
                        ino,
                        first_index + k as u64,
                        0,
                        &buf[k * block_size..end],
                    );
                    consumed += 1;
                }
            }
            return (consumed, false);
        }
        let key = cache_key(fs_id, ino);

        // R-WRITESTORM-1 (the insert twin): allocate EVERY frame BEFORE
        // taking any pcache lock. The old loop called
        // alloc_page_batch(GFP_KERNEL) under the lock; under memory
        // pressure that enters the page-allocator slowpath →
        // vmscan::try_to_free_pages → PageCache::shrink → wlock — the
        // SAME lock the caller already holds: a spinlock self-deadlock
        // with one CPU spinning forever (the OH b120/b121 wedge insert()
        // was fixed for, resurrected here at RAM-scale cache pressure —
        // every insert batch wedged a CPU, SA .so loads never completed).
        // Chunked 64 frames at a time: each chunk allocates unlocked, then
        // one locked section does eviction headroom + inserts for the
        // chunk. (A 256-chunk was measured neutral on the 1 MiB row — the
        // cost is per-page free-list surgery, not per-chunk lock overhead
        // — while quadrupling the zone-lock hold; keep the small holds.)
        const ALLOC_CHUNK: usize = 64;
        let mut phys_buf: [usize; ALLOC_CHUNK] = [0; ALLOC_CHUNK];

        let mut done: usize = 0;
        while done < npages {
            let want = core::cmp::min(ALLOC_CHUNK, npages - done);
            let got = alloc_page_batch(GfpFlags::GFP_KERNEL, want, &mut phys_buf[..want]);
            if got == 0 {
                // Out of memory entirely: stop the batch here; the caller's
                // per-page fallback covers the tail.
                break;
            }

            // Fill and describe every frame BEFORE any pcache lock (perf
            // review 2026-10-31): the chunk's memcpy used to run under
            // wlock + the per-inode lock — up to 64x4 KiB of copying with
            // both serialization points held, stalling every reader and
            // every other inserter for the duration. The frames are still
            // private here (allocated above, not yet published), so the
            // copy and the descriptor stamping need no lock. A frame whose
            // index turns out to be a duplicate at insert time pays one
            // wasted copy (the rare dedup path) and is freed exactly as
            // the old in-lock order did.
            //
            // BUFW-2X: the USER fill copies each page straight from user
            // memory — the ONE user→frame copy, still outside every lock
            // (a usercopy under a spinlock is unsound: its fault path can
            // sleep). A mapped-but-not-resident user page does NOT stop
            // the batch — the uaccess trap handler demand-fills it and
            // the copy re-executes; only an unmapped page reports the
            // uncopied tail, and that page must never become visible.
            let mut faulted_at: Option<usize> = None;
            for k in 0..got {
                let phys = phys_buf[k];
                let pfn = phys / PAGE_SIZE;
                let page_index = first_index + done as u64 + k as u64;
                let src_off = (done + k) * block_size;
                let copy_len = core::cmp::min(PAGE_SIZE, fill.len() - src_off);
                match fill {
                    BatchFill::Slice(buf) => {
                        copy_into_page((phys >> 12) as u64, 0, buf[src_off..src_off + copy_len].as_ptr(), copy_len);
                    }
                    BatchFill::User { ptr, .. } => {
                        // SAFETY: dst is the fresh zone frame (a valid
                        // PAGE_SIZE kernel destination); the user side is
                        // access_ok-checked and faults through the
                        // exception table inside the primitive — any
                        // address is sound to pass, and the uncopied tail
                        // of dst is zero-filled by the primitive.
                        // (A movnti non-temporal variant measured 10x
                        // WORSE under this KVM rig — see BUFW-2X.md — so
                        // the regular rep movsb stays — now inside the
                        // named user->frame edge.)
                        let uncopied = copy_user_into_page((phys >> 12) as u64, 0, ptr + src_off, copy_len);
                        if uncopied > 0 {
                            // FAULT: the page's bytes must not become
                            // visible — a partially-copied frame installed
                            // born-dirty would zero-overwrite the page's
                            // base content beyond the landed prefix (a
                            // torn frame). Discard this frame and the
                            // chunk's not-yet-filled tail; the batch stops
                            // at the previous page and the caller's
                            // per-page path meets the fault head-on.
                            faulted_at = Some(k);
                            break;
                        }
                    }
                }
                if let Some(pd) = page_desc(pfn) {
                    // pfn came from the zone allocator; its page descriptor
                    // is valid for the frame's lifetime (INV-FRAME-1).
                    pd.set_page_type(PageType::PageCache);
                    pd.set_flag(PageFlag::UpToDate);
                    pd.set_mapping(key as usize as *mut core::ffi::c_void);
                    pd.set_index(page_index as usize);
                }
            }

            // USER FAULT (BUFW-2X): install the successfully-filled prefix
            // of this chunk, discard the faulted page and the unfilled
            // tail, and stop the batch. The prefix's frames are private
            // (not yet published), so nothing partial is ever visible.
            let n_install = match faulted_at {
                Some(k) => k,
                None => got,
            };
            if n_install == 0 {
                for j in 0..got {
                    discard_prepared_frame(phys_buf[j]);
                }
                return (done, true);
            }

            // The first-touch Arc allocation stays outside wlock (same
            // R-WRITESTORM-1 rule as insert); dropped unused when the
            // entry already exists.
            let mut fresh = Some(Arc::new(InodePageCache::new(key, fs_id, ino)));
            let mut parked: PcParkBatch = [const { None }; PC_PARK_BATCH];
            let mut appended: u32 = 0;
            // A page of this chunk no insert can serve (a retired frame
            // a flush is still writing back): the batch stops before it.
            let mut stop_at: Option<usize> = None;

            {
                let w = self.wlock.lock();

                // Eviction headroom for this chunk (soft cap — bounded
                // loop, the batch may proceed slightly over if everything
                // is pinned or the park batch fills).
                let mut evict_tries = 0u32;
                while self.total_pages.load(Ordering::Relaxed) as usize + n_install > max_cached_pages() {
                    if !self.evict_one_locked(&w, &mut parked) {
                        evict_tries += 1;
                        if evict_tries >= 32 {
                            break;
                        }
                    }
                    if parked.iter().all(|p| p.is_some()) {
                        break;
                    }
                }

                STAT_MISSES.fetch_add(1, Ordering::Relaxed);

                let Some(entry) = self.table_publish(&w, key, &mut fresh) else {
                    // Table full: drop this chunk's frames, stop the batch.
                    drop(w);
                    for j in 0..got {
                        discard_prepared_frame(phys_buf[j]);
                    }
                    self.flush_parked(&mut parked);
                    break;
                };

                // Copy per page (order-0 frames are not contiguous), describe,
                // link to the LRU in one locked batch, and insert into the
                // inode map directly. Order-0 deliberately: eviction frees
                // page-cache frames one page at a time, higher-order buddy
                // chunks failed expensively (reclaim + compaction slowpaths).
                let mut lru_batch: [*mut Page; ALLOC_CHUNK] = [core::ptr::null_mut(); ALLOC_CHUNK];
                let mut lru_n: usize = 0;
                {
                    let mut g = entry.lock.lock();
                    // BUFW-2X: ONE map traversal per page via entry() —
                    // the old shape paid contains_key + a second
                    // contains_key + insert (three descents of a 12k-entry
                    // tree at the 48 MiB mark, ~400c/page under this lock;
                    // the measured lock pass was 94-113k cycles per 1 MiB
                    // op, the row's second-largest term after the copies).
                    use alloc::collections::btree_map::Entry;
                    for k in 0..n_install {
                        let phys = phys_buf[k];
                        let pfn = phys / PAGE_SIZE;
                        let page_index = first_index + done as u64 + k as u64;
                        let src_off = (done + k) * block_size;
                        let copy_len =
                            core::cmp::min(PAGE_SIZE, fill.len().saturating_sub(src_off));
                        // Duplicate-key discipline of insert(): an existing
                        // fresh entry is left alone (no frame clobber/leak);
                        // an invalidated-but-pinned one (R8-3) is skipped
                        // too. LAZY REAP (FXW-SQUAT, see insert_ext): a
                        // retired entry with no pin and no live mapping is
                        // removed here so the batch's frame installs
                        // instead of being dropped against a squatter.
                        match g.entry(page_index) {
                            Entry::Vacant(v) => {
                                // Install the pre-filled fresh frame (born
                                // dirty on the write shape).
                                if let Some(pd) = page_desc(pfn) {
                                    // pfn came from the zone allocator;
                                    // descriptor valid (INV-FRAME-1).
                                    pd.set_page_type(PageType::PageCache);
                                    pd.set_flag(PageFlag::UpToDate);
                                    pd.set_mapping(
                                        key as usize as *mut core::ffi::c_void,
                                    );
                                    pd.set_index(page_index as usize);
                                    lru_batch[lru_n] = pd as *const Page as *mut Page;
                                    lru_n += 1;
                                }
                                v.insert(CachedPage {
                                    pfn,
                                    ref_count: AtomicU32::new(0),
                                    invalidated: false,
                                    released: core::sync::atomic::AtomicBool::new(false),
                                    dirty: core::sync::atomic::AtomicBool::new(mark_dirty),
                                    writeback: core::sync::atomic::AtomicBool::new(false),
                                });
                                appended += 1;
                            }
                            Entry::Occupied(mut e) => {
                                if !e.get().invalidated {
                                    // Duplicate index. READ shape: the frame
                                    // was already filled and described in the
                                    // unlocked stage above — release it exactly
                                    // as the old in-lock order did (no
                                    // clobber, no leak). WRITE shape: the
                                    // cached page must RECEIVE this batch's
                                    // bytes (the per-page path's pin-and-copy
                                    // outcome, last-writer-wins) and turn
                                    // dirty — the skip arm would drop the
                                    // write silently.
                                    //
                                    // BUFW-2X: the bytes ride the PRE-FILLED
                                    // FRESH FRAME — the user fast path's one
                                    // user→frame copy already landed them
                                    // outside every lock, and a usercopy
                                    // under this spinlock would be unsound
                                    // (its fault path can sleep). The fresh
                                    // frame holds exactly what the slice
                                    // source would (the pre-stage filled it
                                    // from the same offset), so the
                                    // kernel-slice batch is byte-identical
                                    // through this hop.
                                    if mark_dirty {
                                        let stale = e.get_mut();
                                        let dup_pfn = stale.pfn;
                                        // SAFETY: dup_pfn is this entry's
                                        // zone frame; the linear map covers
                                        // PAGE_SIZE bytes and copy_len <=
                                        // it; phys is this batch's private
                                        // pre-filled frame.
                                        copy_page_page(pfn_to_phys(dup_pfn), phys as usize, copy_len);
                                        dirty_account_transition(stale, true);
                                    }
                                    // The pre-marked cache identity is
                                    // stripped first (see
                                    // discard_prepared_frame above).
                                    discard_prepared_frame(phys);
                                    continue;
                                }
                                let reap = {
                                    let stale = e.get();
                                    let mapped = page_desc(stale.pfn)
                                        .is_some_and(|pd| pd.is_mapped());
                                    stale.ref_count.load(Ordering::Acquire) == 0 && !mapped
                                };
                                if reap {
                                    let stale = e.remove();
                                    dirty_account_removed(&stale);
                                    if let Some(pd) = page_desc(stale.pfn) {
                                            lru::page_remove_lru(pd);
                                    }
                                    release_page_frame(stale.pfn);
                                    self.total_pages.fetch_sub(1, Ordering::Relaxed);
                                    // Squatter gone: install the batch frame.
                                    if let Some(pd) = page_desc(pfn) {
                                        // As the Vacant arm.
                                        pd.set_page_type(PageType::PageCache);
                                        pd.set_flag(PageFlag::UpToDate);
                                        pd.set_mapping(
                                            key as usize as *mut core::ffi::c_void,
                                        );
                                        pd.set_index(page_index as usize);
                                        lru_batch[lru_n] = pd as *const Page as *mut Page;
                                        lru_n += 1;
                                    }
                                    g.insert(
                                        page_index,
                                        CachedPage {
                                            pfn,
                                            ref_count: AtomicU32::new(0),
                                            invalidated: false,
                                            released: core::sync::atomic::AtomicBool::new(
                                                false,
                                            ),
                                            dirty: core::sync::atomic::AtomicBool::new(
                                                mark_dirty,
                                            ),
                                            writeback: core::sync::atomic::AtomicBool::new(
                                                false,
                                            ),
                                        },
                                    );
                                    appended += 1;
                                    continue;
                                }
                                if !e.get().retired_revivable() {
                                    // Retired while a flush still writes
                                    // the frame's staged copy back: not
                                    // revivable under it (see
                                    // insert_ext). The batch stops here;
                                    // the caller's per-page path serves
                                    // this page and the tail.
                                    stop_at = Some(k);
                                    discard_prepared_frame(phys);
                                    break;
                                }
                                // REVIVE-IN-PLACE (see insert_ext's twin):
                                // a retired-but-live squatter (pinned or
                                // still mapped) is revived WITH THIS
                                // BATCH PAGE'S DATA instead of blocking
                                // the install — the index resolves to
                                // current data and every alias of the
                                // frame stays coherent. The batch frame
                                // is released exactly like a duplicate's.
                                // (Bytes ride the pre-filled fresh frame —
                                // see the duplicate arm above.)
                                let stale = e.get_mut();
                                stale.invalidated = false;
                                let revive_pfn = stale.pfn;
                                // Frame revive (the named edge).
                                copy_page_page(pfn_to_phys(revive_pfn), phys as usize, copy_len);
                                // Read-path batch: the revived frame now
                                // matches disk — clean; the dirty batch's
                                // revive carries this batch's bytes, so it
                                // transitions dirty (atomic-op rule either
                                // way).
                                dirty_account_transition(stale, mark_dirty);
                                discard_prepared_frame(phys);
                                continue;
                            }
                        }
                    }
                    if lru_n > 0 {
                        lru::page_add_file_lru_young_batch(&lru_batch[..lru_n]);
                    }
                    if mark_dirty && appended > 0 {
                        DIRTY_PAGES.fetch_add(appended as usize, Ordering::Relaxed);
                    }
                    self.total_pages.fetch_add(appended, Ordering::Relaxed);
                }
            }
            self.flush_parked(&mut parked);
            if let Some(k) = stop_at {
                // The chunk's tail after the unservable page was filled
                // and described but never installed: release it and
                // report the installed prefix.
                for j in k + 1..got {
                    discard_prepared_frame(phys_buf[j]);
                }
                return (done + k, false);
            }
            done += n_install;
            if faulted_at.is_some() {
                // USER FAULT: discard the faulted page and the unfilled
                // tail (frames are private — nothing partial is visible),
                // stop the batch with the installed prefix.
                for j in n_install..got {
                    discard_prepared_frame(phys_buf[j]);
                }
                return (done, true);
            }
        }
        (done, false)
    }

    /// Shrink the page cache by evicting up to `nr_to_scan` unreferenced pages.
    ///
    /// Called by the page reclaim engine (kswapd / direct reclaim) when zone
    /// free pages drop below watermarks.  Only pages with ref_count == 0 are
    /// evicted — pages actively being read are left alone.
    ///
    /// Returns the number of pages actually freed.
    pub fn shrink(&self, nr_to_scan: usize) -> usize {
        let mut freed = 0usize;
        while freed < nr_to_scan {
            if self.total_pages.load(Ordering::Relaxed) == 0 {
                break;
            }
            let mut parked: PcParkBatch = [const { None }; PC_PARK_BATCH];
            let evicted = {
                let w = self.wlock.lock();
                self.evict_one_locked(&w, &mut parked)
            };
            self.flush_parked(&mut parked);
            if !evicted {
                break;
            }
            freed += 1;
        }
        freed
    }

    /// Dirty-work collect, shared by [`shrink_reclaim`] and
    /// [`writeback_recover`] (falloc-wedge lane, 2026-11-16).
    ///
    /// Fills `work` with up to `work.len()` (fs_id, ino, first_idx,
    /// last_idx) dirty windows. FULL-TABLE WALK with a rotating start
    /// and EARLY EXIT (falloc-wedge round 2): the first cut scanned a
    /// rotating 512-slot window per call, which covers the 32768-slot
    /// table only once per 64 calls — under the fill balloon (a handful
    /// of dirty inodes among 32k slots) the recovery pass found the
    /// balloon inode once per ~64 watermark trips and the mark never
    /// un-tripped (every 4 KiB write then paid a synchronous flush of
    /// itself; measured on the fallocate05 fill, run/f05e). The walk
    /// now scans slots until the work array is full; the rotating start
    /// spreads WHICH dirty inodes are found first across calls. The
    /// monopolist bound from the pcachewedge lane is kept where it
    /// matters: the per-inode iteration stays capped (MAX_INODE_SCAN
    /// BTree steps — a giant inode cannot monopolize the wlock), and an
    /// empty/clean slot costs one atomic load, so the worst-case walk
    /// (nothing dirty anywhere) is 32768 atomic loads plus a bounded
    /// per-dirty-inode peek, not a BTree marathon.
    fn collect_wb_work(
        &self,
        work: &mut [(u64, u64, u64, u64)],
        window_pages: u64,
    ) -> usize {
        const MAX_INODE_SCAN: usize = 2048;
        static COLLECT_CURSOR: AtomicUsize = AtomicUsize::new(0);
        let mut n_work = 0usize;
        let _w = self.wlock.lock();
        let start = COLLECT_CURSOR.fetch_add(1, Ordering::Relaxed) % PC_TABLE_CAP;
        'outer: for k in 0..PC_TABLE_CAP {
            let si = (start + k) % PC_TABLE_CAP;
            let p = self.slots[si].0.load(Ordering::Acquire);
            if p.is_null() || p as usize == PC_TOMBSTONE_BITS {
                continue;
            }
            // SAFETY: wlock excludes removal, so the slot's reference is
            // stable and the entry is alive.
            let entry = crate::fs::edges::raw_ref(p);
            let g = entry.lock.lock();
            let mut first: Option<u64> = None;
            let mut last: u64 = 0;
            let mut stepped = 0usize;
            for (&idx, page) in g.iter() {
                stepped += 1;
                if stepped > MAX_INODE_SCAN {
                    break; // giant inode — the flush below takes the whole range
                }
                if page.invalidated
                    || page.count_locked() != 0
                    || !page.dirty.load(Ordering::Acquire)
                {
                    continue;
                }
                if first.is_none() {
                    first = Some(idx);
                }
                last = idx;
                if idx - first.unwrap_or(idx) + 1 >= window_pages {
                    break;
                }
            }
            if let Some(first) = first {
                work[n_work] = (entry.fs_id, entry.ino, first, last);
                n_work += 1;
                if n_work == work.len() {
                    break 'outer;
                }
            }
        }
        n_work
    }

    /// Targeted clean eviction for ONE inode (falloc-wedge lane,
    /// 2026-11-16): frees up to `want` clean, unpinned, unmapped pages
    /// of (fs_id, ino) directly from its map. The writer-side watermark
    /// recovery needs the pages it just flushed to actually RETURN to
    /// the zone — the generic shrink walks the LRU tail, and while a
    /// dirty balloon dominates the tail (the fill: 120k dirty parent
    /// backing pages, measured run/f05e) the freshly-cleaned pages
    /// behind it are unreachable (EV_SCAN_EXHAUST treadmill, 0-41 pages
    /// freed per recovery). Same candidate rule as every evict path:
    /// pinned (cache pin), dirty, or mapped (PCACHE_RO alias) pages
    /// stay; removal under the entry lock, LRU/frame release after it
    /// drops (the standing lock order). An emptied map is left in place
    /// — the insert path revives it (the balloon inodes are written
    /// again within the same phase).
    pub fn evict_clean_inode(&self, fs_id: u64, ino: u64, want: usize) -> usize {
        if want == 0 {
            return 0;
        }
        let key = cache_key(fs_id, ino);
        let Some(entry) = self.lookup_claimed(key) else {
            return 0;
        };
        const BATCH: usize = 128;
        let mut freed = 0usize;
        while freed < want {
            // Pass 1 (entry lock): collect up to min(BATCH, want-freed)
            // victim indices and remove them from the map — removal
            // under the lock is what keeps a concurrent get() from
            // pinning a victim. The want bound holds for the RETURN
            // value (callers budget by it), so the batch must not
            // overshoot the remainder.
            let limit = core::cmp::min(BATCH, want - freed);
            let mut victims: [(u64, usize); BATCH] = [(0, 0); BATCH];
            let mut n = 0usize;
            {
                let mut g = entry.lock.lock();
                let mut it = g.iter();
                while n < limit {
                    let Some((&idx, page)) = it.next() else {
                        break;
                    };
                    if page.count_locked() != 0 || page.dirty.load(Ordering::Acquire) {
                        continue;
                    }
                    if page_desc(page.pfn).is_some_and(|pd| pd.is_mapped()) {
                        continue;
                    }
                    victims[n] = (idx, page.pfn);
                    n += 1;
                }
                for k in 0..n {
                    if let Some(removed) = g.remove(&victims[k].0) {
                        dirty_account_removed(&removed);
                    }
                }
            }
            if n == 0 {
                break;
            }
            // Pass 2 (locks dropped): LRU unlink + frame release — no
            // allocation, same funnel as every eviction arm.
            for k in 0..n {
                let pfn = victims[k].1;
                if let Some(pd) = page_desc(pfn) {
                        lru::page_remove_lru(pd);
                }
                release_page_frame(pfn);
                self.total_pages.fetch_sub(1, Ordering::Relaxed);
                STAT_EVICTIONS.fetch_add(1, Ordering::Relaxed);
                EV_FREED.fetch_add(1, Ordering::Relaxed);
                freed += 1;
            }
        }
        drop(entry);
        freed
    }

    /// Writer-side dirty-writeback recovery (falloc-wedge lane,
    /// 2026-11-16) — the duty-cycle back end of ext4_buffered_write's
    /// dirty-balloon watermark. Flushing the WRITER's own inode is not
    /// enough to recover the mark: the balloon's bulk is the backing
    /// file of a loop device fed by every flushed page of the stacked
    /// fs (a different inode entirely), and until IT is flushed nothing
    /// becomes evictable and the mark stays tripped (measured: every
    /// 4 KiB fill write then paid a synchronous flush of itself). This
    /// pass first frees ALREADY-clean pages (reference order — free
    /// clean before writing back), then collects dirty inodes
    /// system-wide (full-table walk, monopolist-bounded per inode) and
    /// flushes each WHOLE through the run-batched engine (the fast
    /// class: 23890 pages in ~3.8 s on the repro rig), evicting each
    /// flushed inode's now-clean pages directly (evict_clean_inode) —
    /// which is what actually raises nr_free and un-trips the
    /// watermark.
    ///
    /// Re-entry discipline: identical to shrink_reclaim — degrades to
    /// clean-only when the current task holds a loop io claim (a loop
    /// backing write must not nest writeback for fses stacked on the
    /// same loop) or when another writeback engine is mid-flight.
    /// Returns pages freed by the clean-evict stages.
    pub fn writeback_recover(&self, want: usize) -> usize {
        const MAX_WB_INODES: usize = 4;
        SR_CALLS.fetch_add(1, Ordering::Relaxed);
        if crate::sched::current_is_dying() {
            return self.shrink(want);
        }
        if crate::drivers::loop_dev::loop_io_claim_held_by_current() {
            SR_LOOP_DEFER.fetch_add(1, Ordering::Relaxed);
            return self.shrink(want);
        }
        if WRITEBACK_GUARD
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            SR_GUARD_HITS.fetch_add(1, Ordering::Relaxed);
            return self.shrink(want);
        }
        // Stage 1: already-clean pages, generic paths (LRU tail, then
        // the windowed fallback). Cheap when the tail is clean; cheap
        // to fail when a dirty balloon owns the tail.
        let mut freed = self.shrink(want);
        let mut remaining = want.saturating_sub(freed);
        if remaining > 0 {
            let mut work: [(u64, u64, u64, u64); MAX_WB_INODES] = [(0, 0, 0, 0); MAX_WB_INODES];
            // window_pages=1: the collect only IDENTIFIES dirty inodes
            // (one dirty page is enough); the flush below hands the
            // WHOLE inode range to ext4_flush_dirty_inode, whose chunked
            // collect/write/complete cycles already bound every
            // per-inode lock hold.
            let n_work = self.collect_wb_work(&mut work, 1);
            for i in 0..n_work {
                if remaining == 0 {
                    break;
                }
                let (fs_id, ino, _first, _last) = work[i];
                SR_FLUSH_INODES.fetch_add(1, Ordering::Relaxed);
                // Liveness: the same writeback resolver shrink_reclaim
                // uses (icache first, then a fresh inode from the
                // live-instance registry) — a cache miss may cost
                // performance, never data.
                if let Some(inode) = crate::fs::ext4::resolve_writeback_inode(fs_id, ino) {
                    crate::fs::ext4::file::ext4_flush_dirty_inode(&inode, 0, u64::MAX);
                }
                // (reclaim) Clean now, and the engine's reference is gone
                // (see flush_all_dirty).
                crate::fs::inode::icache_release(ino, fs_id);
                // The pages this flush cleaned are THIS inode's — evict
                // them directly instead of hoping the LRU tail reaches
                // them past the rest of the balloon.
                let f2 = self.evict_clean_inode(fs_id, ino, remaining);
                freed += f2;
                remaining -= f2;
            }
        }
        WRITEBACK_GUARD.store(false, Ordering::Release);
        SR_CLEAN_FREED.fetch_add(freed as u64, Ordering::Relaxed);
        freed
    }

    /// Reclaim-time dirty writeback (the session-24 "v2" item). Direct
    /// reclaim ONLY: the plain shrink() evicts clean pages alone — a
    /// DIRTY entry (unflushed MAP_SHARED stores of a mapping that has
    /// since unmapped without msync) is skipped by evict_one by design,
    /// because evicting it would lose the only copy of that data. When
    /// nothing clean is left, such pages are a permanent, unevictable
    /// drain (the abandonment shape of the fake-OOM family). This
    /// variant makes progress where shrink() cannot: flush the dirty
    /// entries to their file first, then let the clean pass evict them.
    ///
    /// Safety shape (each point verified against the callers):
    /// - Runs from vmscan direct reclaim (page_alloc slowpath), which is
    ///   task context, holds no spinlocks, and is globally serialized by
    ///   IN_DIRECT_RECLAIM — never from the mmu_init PT-alloc retry,
    ///   which holds the per-mm PteLock (sleeping on I/O there is the
    ///   deadlock the session-19 comment documents; that caller keeps
    ///   plain shrink()).
    /// - NO pcache lock is EVER held across the flush I/O
    ///   (R-WRITESTORM-1): candidates are collected under wlock (+ the
    ///   per-inode locks), the locks are dropped, then
    ///   ext4_flush_dirty_inode does its own chunked collect → write →
    ///   complete cycle.
    /// - The filesystem is reached through a LIVE VFS Inode resolved by
    ///   the ext4 writeback resolver (icache first, then a fresh inode
    ///   materialized from the on-disk inode; fs_id of an ext4 Inode IS
    ///   the fs pointer, ext4 mod.rs inode setup, validated against the
    ///   live-instance registry) — the same liveness contract sys_fsync
    ///   uses. A resolver failure skips the entry: its dirty pages stay
    ///   as they were (bounded, coherent to every reader through the
    ///   frame); a later retry can flush them.
    /// - WRITEBACK_GUARD stops re-entry: ext4's write path allocates
    ///   memory, and a nested reclaim arriving inside our own flush
    ///   must not start another flush (it degrades to clean-only).
    /// - A page whose mapping re-pinned during the flush stays dirty
    ///   (flush_done keeps the bit while pinned) and is simply picked
    ///   again by a later round — the bounded round count below keeps
    ///   one call from spinning on it.
    pub fn shrink_reclaim(&self, nr_to_scan: usize) -> usize {
        /// Max inode ranges flushed per round, and rounds per call. One
        /// shrink_reclaim thus performs at most 2*16 chunked flushes of
        /// I/O before returning — reclaim stays responsive while always
        /// making progress (each flushed-and-now-clean page is evicted
        /// by the follow-up clean pass).
        const MAX_WB_INODES: usize = 2;
        const MAX_WB_ROUNDS: usize = 4;
        /// Dirty-page window per flush: matches ext4_flush_dirty_inode's
        /// internal CHUNK (one collect/write/complete cycle).
        const WB_WINDOW: u64 = 16;

        let mut freed = 0usize;
        SR_CALLS.fetch_add(1, Ordering::Relaxed);
        for _round in 0..MAX_WB_ROUNDS {
            // Reference fatal_signal_pending discipline (falloc-wedge):
            // a task killed mid-reclaim (the OOM killer selected the gate
            // holder, or LTP's timeout SIGKILL) must unwind through here
            // instead of carrying the gate through more flush I/O — the
            // wedge boots held the gate for minutes after the kill.
            if crate::sched::current_is_dying() {
                break;
            }
            let remaining = nr_to_scan.saturating_sub(freed);
            if remaining == 0 {
                break;
            }
            let before = freed;
            freed += self.shrink(remaining);
            SR_CLEAN_FREED.fetch_add((freed - before) as u64, Ordering::Relaxed);

            if freed >= nr_to_scan {
                break;
            }
            // Shortfall: reclaim demand exceeds what clean eviction
            // supplied. Flush dirty, unreferenced entries NOW — while
            // clean pages may still exist elsewhere — rather than at
            // the exhausted wall: the flush's own ext4/bio allocations
            // (journal buffers, block mapping) must be able to allocate
            // while it runs, or every write fails and the pages stay
            // dirty forever (the Linux dirty-threshold insight: writeback
            // starts far below the memory wall).
            let mut work: [(u64, u64, u64, u64); MAX_WB_INODES] = [(0, 0, 0, 0); MAX_WB_INODES];
            let n_work = self.collect_wb_work(&mut work, WB_WINDOW);
            if n_work == 0 {
                SR_NO_DIRTY.fetch_add(1, Ordering::Relaxed);
                break; // no flushable dirty pages anywhere
            }
            // RE-ENTRY DISCIPLINE (falloc-wedge lane, 2026-11-16): no
            // synchronous writeback under a held io lock. If the current
            // task is inside a loop device's backing-file I/O (the io
            // claim is held), flushing a dirty inode whose fs is stacked
            // on that same loop would re-enter loop_request_fn with the
            // claim already ours — the EDEADLK arm, pages stay dirty,
            // and this loop burns I/O budget re-deriving that. The
            // reference kernel never runs loop writeback in the I/O
            // submitter's context (loop I/O is dispatched from the
            // device's own worker); our degrade is the same discipline:
            // clean-only here, the deferred pages are flushed by the
            // writer-side dirty-balloon watermark or a later reclaim
            // outside any io claim.
            if crate::drivers::loop_dev::loop_io_claim_held_by_current() {
                SR_LOOP_DEFER.fetch_add(1, Ordering::Relaxed);
                break;
            }
            // Re-entrancy gate: nested reclaim (from inside ext4 write's
            // own allocations) degrades to clean-only.
            if WRITEBACK_GUARD
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                SR_GUARD_HITS.fetch_add(1, Ordering::Relaxed);
                break;
            }
            for i in 0..n_work {
                let (fs_id, ino, first, last) = work[i];
                // Liveness: the same writeback resolver flush_all_dirty
                // uses (icache first, then a fresh inode materialized
                // from the on-disk inode via the live-instance registry).
                // The old "miss = skip" contract silently dropped the
                // dirty frames of any inode the bounded icache had
                // evicted — a cache miss may cost performance, never
                // data.
                SR_FLUSH_INODES.fetch_add(1, Ordering::Relaxed);
                if let Some(inode) = crate::fs::ext4::resolve_writeback_inode(fs_id, ino) {
                    crate::fs::ext4::file::ext4_flush_dirty_inode(
                        &inode,
                        first,
                        last.min(first + WB_WINDOW - 1),
                    );
                }
                // (reclaim) Clean now, and the engine's reference is gone
                // (see flush_all_dirty).
                crate::fs::inode::icache_release(ino, fs_id);
            }
            WRITEBACK_GUARD.store(false, Ordering::Release);
            // Loop: the clean pass at the top of the next round evicts
            // what the flush cleaned.
        }
        freed
    }

    /// Evict one unreferenced page, two-tier (Linux file-LRU shape).
    ///
    /// 1. Walk LRU_INACTIVE_FILE from the TAIL — the oldest end, walking
    ///    `lru_prev` toward younger pages. Pinned pages (ref_count > 0)
    ///    are skipped. Referenced pages get the flag cleared and are
    ///    activated onto the young end of LRU_ACTIVE_FILE. The first
    ///    clean unreferenced page is evicted.
    /// 2. If the inactive walk found nothing, demote the OLDEST active
    ///    pages back onto the young end of inactive (second chance) and
    ///    re-walk once. Without demotion every page that was ever served
    ///    accumulated on the active list forever (`lru_deactivate` had no
    ///    callers), eviction could not make progress, and inserts fell
    ///    through to the map-order fallback — semantically RANDOM
    ///    eviction, the OH multi-loader thrash amplifier.
    /// 3. Safety net: slot-table scan (hash-key order) for pages the LRU
    ///    walk cannot reach (descriptor-less frames, list corruption).
    ///
    /// History: the pre-two-tier walk started at the tail and followed
    /// `lru_next` — the terminator direction — so it examined exactly ONE
    /// page per call: the newest (fresh pages linked at the tail back
    /// then), i.e. "evict the page most likely to be needed next".
    ///
    /// `wlock` MUST be held by the caller (the guard parameter is the
    /// proof — it nests per-inode locks of VICTIMS inside it; the caller's
    /// own target entry, if any, is locked only AFTER this returns).
    /// Entries emptied by the eviction have their slot tombstoned and the
    /// slot's Arc parked into `parked` (the caller flushes after dropping
    /// wlock); the function refuses to evict when `parked` is full.
    ///
    /// Returns true when a page was actually evicted.
    fn evict_one_locked(&self, _w: &SpinlockGuard<'_, ()>, parked: &mut PcParkBatch) -> bool {
        const MAX_SCAN: usize = 64; // bound scan to limit latency
        const DEMOTE_BATCH: usize = 32;

        if parked.iter().all(|p| p.is_some()) {
            return false; // caller must flush first
        }

        for _round in 0..2 {
            let mut pfn = lru::lru_tail(LRU_INACTIVE_FILE);
            let mut scanned = 0usize;

            while pfn != 0 && scanned < MAX_SCAN {
                scanned += 1;
                let Some(page) = page_desc(pfn) else {
                    break;
                };

                {
                    // Tail = oldest end; lru_prev walks toward the head
                    // (younger). Capture BEFORE any move of this page.
                    let next_pfn = page.lru_prev();

                    // Only evict PageCache pages
                    if page.page_type() != PageType::PageCache {
                        pfn = next_pfn;
                        continue;
                    }

                    // Check ref_count — pages being read are not evictable.
                    // Use mapping (inode key) and index (page_index) for the
                    // lookup. Verdict AND removal share ONE per-inode hold:
                    // dropping the lock between check and remove would let a
                    // concurrent get() pin the page and the eviction free a
                    // pinned frame.
                    let key = page.mapping() as u64;
                    let page_index = page.index() as u64;

                    enum Victim {
                        Skip,
                        SecondChance,
                        Evict,
                    }

                    let verdict = match self.table_find(key) {
                        Some(i) => {
                            let ptr = self.slots[i].0.load(Ordering::Acquire);
                            // SAFETY: wlock excludes removal; the entry is
                            // alive and keyed (write-once `key` checked by
                            // table_find).
                            let entry = crate::fs::edges::raw_ref(ptr);
                            let mut g = entry.lock.lock();
                            let verdict = match g.get(&page_index) {
                                Some(cached) => {
                                    // Session 25: dirty frames hold unflushed
                                    // shared-mapping stores — evicting one
                                    // would lose the only copy of that data.
                                    // PCACHE_RO aliases (perf-gap-hunt): a
                                    // frame with mapcount > 0 is mapped by
                                    // pin-free leaves — with no cache pin to
                                    // stop us, the MAPCOUNT is the only
                                    // eviction guard (the reference kernel's
                                    // page_mapped() shape).
                                    let pinned = cached.count_locked() != 0;
                                    let dirty = cached.dirty.load(Ordering::Acquire);
                                    let mapped = page_desc(cached.pfn)
                                        .is_some_and(|pd| pd.is_mapped());
                                    if pinned {
                                        EV_SKIP_PINNED.fetch_add(1, Ordering::Relaxed);
                                    }
                                    if dirty {
                                        EV_SKIP_DIRTY.fetch_add(1, Ordering::Relaxed);
                                    }
                                    if mapped {
                                        EV_SKIP_MAPPED.fetch_add(1, Ordering::Relaxed);
                                    }
                                    let evictable = !pinned && !dirty && !mapped;
                                    if !evictable {
                                        Victim::Skip
                                    } else {
                                        let referenced = page_desc(cached.pfn)
                                            .is_some_and(|pd| {
                                                pd.test_flag(PageFlag::Referenced)
                                            });
                                        if referenced {
                                            Victim::SecondChance
                                        } else {
                                            g.remove(&page_index);
                                            if g.is_empty() {
                                                // Whole entry gone: tombstone the
                                                // slot and park its reference
                                                // (drained by the caller after
                                                // wlock drops — never spin under
                                                // wlock). `parked` had a free
                                                // slot (checked up front).
                                                self.slots[i].0.store(
                                                    PC_TOMBSTONE_BITS as *mut InodePageCache,
                                                    Ordering::Release,
                                                );
                                                if let Some(slot) =
                                                    parked.iter_mut().find(|p| p.is_none())
                                                {
                                                    // SAFETY: the slot's
                                                    // reference is handed over
                                                    // here (see remove_entry).
                                                    *slot = Some(crate::fs::edges::arc_take(ptr));
                                                }
                                            }
                                            Victim::Evict
                                        }
                                    }
                                }
                                // Page not in the map — stale descriptor, clean up
                                None => Victim::Evict,
                            };
                            verdict
                        }
                        // Entry gone entirely — stale descriptor, clean up
                        None => Victim::Evict,
                    };

                    match verdict {
                        Victim::Skip => {
                            pfn = next_pfn;
                            continue;
                        }
                        Victim::SecondChance => {
                            // Referenced: clear the flag, promote to the young
                            // end of the active list, keep scanning.
                            EV_SECOND_CHANCE.fetch_add(1, Ordering::Relaxed);
                            page.clear_flag(PageFlag::Referenced);
                            lru::lru_activate_young(page);
                            pfn = next_pfn;
                            continue;
                        }
                        Victim::Evict => {
                            lru::page_remove_lru(page);
                            release_page_frame(pfn);
                            self.total_pages.fetch_sub(1, Ordering::Relaxed);
                            STAT_EVICTIONS.fetch_add(1, Ordering::Relaxed);
                            EV_FREED.fetch_add(1, Ordering::Relaxed);
                            return true;
                        }
                    }
                }
            }

            // Inactive walk made no progress — demote the oldest ACTIVE
            // pages to the young end of inactive and retry once. An empty
            // active list (or nothing demotable) falls to the map scan.
            EV_SCAN_EXHAUST.fetch_add(1, Ordering::Relaxed);
            let demoted = lru::lru_demote_active_file_oldest(DEMOTE_BATCH);
            if demoted == 0 {
                break;
            }
            STAT_DEMOTIONS.fetch_add(demoted as u64, Ordering::Relaxed);
        }

        // LRU walk exhausted — fall back to slot-table scan (safety net).
        // WINDOWED (pcachewedge lane, 2026-11-15): the whole-table scan
        // (32768 slots, each a per-inode lock + map iteration) ran inside
        // ONE wlock section with preemption disabled — under the fammm
        // churn (everything pinned/mapped, nothing evictable) that was a
        // MULTI-SECOND preempt-off monopolist window: RCU quiescent
        // rounds stalled, fdreapd (waiting on the grace period to close
        // dead tasks' fds) starved for 179 s+, and every task piling
        // behind the pcache locks spun. The net is a safety valve, not a
        // correctness requirement — a rotating window of slots per call
        // keeps the coverage (successive calls continue where the last
        // stopped) while bounding any single wlock hold.
        const FALLBACK_WINDOW: usize = 512;
        static FALLBACK_CURSOR: AtomicUsize = AtomicUsize::new(0);
        let start = FALLBACK_CURSOR.fetch_add(FALLBACK_WINDOW, Ordering::Relaxed) % PC_TABLE_CAP;
        for k in 0..FALLBACK_WINDOW {
            let si = (start + k) % PC_TABLE_CAP;
            let ptr = self.slots[si].0.load(Ordering::Acquire);
            if ptr.is_null() || ptr as usize == PC_TOMBSTONE_BITS {
                continue;
            }
            // SAFETY: wlock excludes removal; the entry is alive.
            let entry = crate::fs::edges::raw_ref(ptr);
            let mut g = entry.lock.lock();
            // Same candidate rule as the LRU walk: skip pinned and dirty,
            // give Referenced pages their second chance (activated, scan
            // continues), evict the first clean unreferenced page.
            let mut victim: Option<(u64, usize)> = None;
            for (&page_idx, page) in g.iter() {
                if page.count_locked() != 0 || page.dirty.load(Ordering::Acquire) {
                    continue;
                }
                // PCACHE_RO alias guard (see the LRU-walk twin): a mapped
                // frame is not evictable.
                if let Some(p) = page_desc(page.pfn) {
                    if p.is_mapped() {
                        continue;
                    }
                    if p.test_flag(PageFlag::Referenced) {
                        p.clear_flag(PageFlag::Referenced);
                        lru::lru_activate_young(p);
                        continue; // second chance — keep scanning
                    }
                }
                victim = Some((page_idx, page.pfn));
                break;
            }
            if let Some((page_idx, pfn)) = victim {
                g.remove(&page_idx);
                if g.is_empty() {
                    self.slots[si]
                        .0
                        .store(PC_TOMBSTONE_BITS as *mut InodePageCache, Ordering::Release);
                    if let Some(slot) = parked.iter_mut().find(|p| p.is_none()) {
                        // SAFETY: the slot's reference is handed over here.
                        *slot = Some(crate::fs::edges::arc_take(ptr));
                    }
                }
                drop(g);
                if let Some(page_desc) = page_desc(pfn) {
                        lru::page_remove_lru(page_desc);
                }
                release_page_frame(pfn);
                self.total_pages.fetch_sub(1, Ordering::Relaxed);
                STAT_EVICTIONS.fetch_add(1, Ordering::Relaxed);
                EV_FREED.fetch_add(1, Ordering::Relaxed);
                return true;
            }
        }
        false
    }
}

/// Release a physical page frame back to the zone allocator.
///
/// PT-ledger refusal (pcachewedge lane, 2026-11-15): the single funnel
/// for every cache-side frame free (eviction, invalidate, final put,
/// lazy reap). A frame the page-table ledger still stamps LIVE must
/// never re-enter the zone from here: it is simultaneously a live page
/// table (its PT allocation grabbed it after a premature free left the
/// frame on the cache LRU with a stale PageCache-typed descriptor) and
/// a cache entry — freeing it RAW-FREEs the live table (the corruption
/// cascade: PTLEDGER DOUBLE-ALLOC, PTE values in recycled task memory,
/// oops-killed lock holders). REFUSE the free — the frame is leaked
/// (bounded, one per corrupted entry) and the evidence names it. Same
/// tripwire shape as zone.rs's RAW-FREE-OF-LIVE-TABLE watchpoint, but
/// as a refusal at the producer.
fn release_page_frame(pfn: usize) {
    let phys_addr = pfn_to_phys(pfn);

    // QUARANTINED frames (ever double-tracked) are never released: their
    // stale references make every re-allocation a collision. Leak.
    if crate::arch::mm::mmu_init::alloc_stage_is_late()
        && crate::arch::mm::mmu_init::PtLedger::is_poisoned(pfn as u64)
    {
        use core::sync::atomic::Ordering::Relaxed;
        crate::debug::driftwatch::MM_POISON_FREES.fetch_add(1, Relaxed);
        return;
    }

    if crate::arch::mm::mmu_init::alloc_stage_is_late()
        && crate::arch::mm::mmu_init::PtLedger::is_live_table(pfn as u64)
    {
        use core::sync::atomic::Ordering::Relaxed;
        crate::debug::driftwatch::PCACHE_LIVE_PT_REFUSED
            .fetch_add(1, Relaxed);
        static REPORTS: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        let n = REPORTS.fetch_add(1, Relaxed);
        if n < 8 {
            crate::pr_err!(
                "page-cache release of LIVE PT frame pfn={:#x} REFUSED — leaking (double-owned cache entry; RAW-FREE cascade guard)",
                pfn
            );
            crate::debug::backtrace::dump_stack();
        }
        // QUARANTINE the frame (mmforensics lane): the capture evidence
        // showed such frames keep colliding with re-allocation for the
        // rest of the boot (one frame re-stamped by five trees); the
        // poison bit makes every later free of it impossible, so the
        // surviving references dangle inertly.
        crate::arch::mm::mmu_init::PtLedger::poison_table(pfn as u64);
        crate::debug::driftwatch::MM_POISONED.fetch_add(1, Relaxed);
        // The caller has already removed the map entry and unlinked the
        // LRU member; the leaked frame is an untracked orphan. Its
        // stale PageCache descriptor is unreachable from the LRU walk,
        // so it cannot be re-picked here.
        return;
    }

    // Clear page cache metadata. The claim stamped page_type=PageCache
    // + a live mapping key + UpToDate into the descriptor; all four
    // stores must be undone before the frame reaches the buddy, or the
    // frame either leaks through free_pages' cache-ownership screen
    // (the REFUSED phantom-put face) or
    // re-enters the allocator carrying a stale cache descriptor that
    // identity-consulting paths misread (the poisoning face — reclaim
    // walks re-pick a frame whose descriptor still points at a dead
    // inode). discard_prepared_frame documents the same four stores.
    if let Some(pd) = page_desc(pfn) {
        pd.set_page_type(crate::mm::page_desc::PageType::Normal);
        pd.clear_flag(crate::mm::page_desc::PageFlag::UpToDate);
        pd.set_mapping(core::ptr::null_mut());
        pd.set_index(0);
    }

    free_page(phys_addr);
}

/// Global page cache instance.
static PAGE_CACHE: PageCache = PageCache::new();

/// Get a reference to the global page cache.
pub fn get_page_cache() -> &'static PageCache {
    &PAGE_CACHE
}

/// Get the total number of cached pages (for /proc/meminfo).
pub fn page_cache_total_pages() -> u32 {
    PAGE_CACHE.total_pages.load(Ordering::Relaxed)
}

/// Page-cache op counters (hits, misses, evictions, active demotions) for
/// the /proc/meminfo `PageCacheOps:` Rux-extension line. Under the OH
/// service mixture the hit/miss ratio is the direct read on whether the
/// cache still thrashes (miss ≈ every fault pays the ext4 big lock).
pub fn page_cache_stats() -> (u64, u64, u64, u64) {
    (
        STAT_HITS.load(Ordering::Relaxed),
        STAT_MISSES.load(Ordering::Relaxed),
        STAT_EVICTIONS.load(Ordering::Relaxed),
        STAT_DEMOTIONS.load(Ordering::Relaxed),
    )
}

/// Effective page-cache cap (dynamic: half of managed RAM, min 32MB).
/// Exposed for the meminfo observability line.
pub fn page_cache_cap_pages() -> usize {
    max_cached_pages()
}

/// Resolve a MAP_SHARED file-mapping fault to the page-cache frame for
/// (inode, file_offset/PAGE), populating the cache from the file on miss.
///
/// Returns the pinned physical address that the caller maps into the user
/// page table. Aliasing the cache frame (instead of a private copy) is
/// what makes the mapping genuinely shared: every mapper of the file —
/// across fork AND across a fresh mmap after exec — faults onto the same
/// physical page and observes the others' stores (LTP's IPC results file;
/// the execl01..execveat02 family used to TBROK "Test haven't reported
/// results" when each mapper got a private copy).
///
/// The `get_phys` pin is owned by the user PTE mapping for its lifetime;
/// there is deliberately no put() at unmap time, so a shared-mapped page
/// stays unevictable until its inode cache is dropped. Bounded in practice
/// by the number of simultaneously shared-mapped files (LTP: one 4KB page
/// per test). Known deviation from Linux, documented here: write(2) on the
/// file invalidates the inode cache, after which the mapped frame and new
/// disk reads can diverge — Linux keeps them coherent by writing through
/// the page cache; ext4 here writes disk-direct. Files used as shared
/// mappings (the POSIX shm-over-mmap pattern) are written via the mapping
/// itself, which stays coherent.
pub fn shared_file_fault_page(file: &crate::fs::file::File, file_offset: u64) -> Option<u64> {
    // inode is written once at open time and read-only afterwards.
    let inode = crate::fs::edges::cell_ref(&file.inode).as_ref()?;
    let (fs_id, ino) = (inode.fs_id, inode.ino as u64);
    let cache = get_page_cache();
    let page_index = file_offset / PAGE_SIZE as u64;

    // REVIVE lookup (tmpfs-only caller): an invalidated-but-mapped frame
    // is still the page's live face — reuse it (and un-invalidate it) so
    // regrow-then-remap keeps serving the same frame instead of falling
    // to the private-copy fallback (FXW squat family).
    if let Some(phys) = cache.get_stale_revive(fs_id, ino, page_index) {
        return Some(phys);
    }

    // Miss: read the page from the file into a bounce frame, insert it
    // into the cache, then take the pinning lookup path.
    let bounce_phys = alloc_page(GfpFlags::GFP_KERNEL);
    if bounce_phys == 0 {
        return None;
    }
    // bounce_phys is a freshly allocated page frame owned here.
    let bounce = phys_to_virt(PhysAddr::new(bounce_phys as u64)).0 as *mut u8;
    crate::fs::edges::fill_bytes(bounce, 0, PAGE_SIZE);
    // read_at validates its own file references; bounce is a full
    // page of writable kernel memory.
    let got = file.read_at(file_offset, bounce, PAGE_SIZE);
    if got < 0 {
        free_page(bounce_phys);
        return None;
    }
    // bounce holds PAGE_SIZE readable bytes (zero-filled tail).
    cache.insert(
        fs_id,
        ino,
        page_index,
        0,
        crate::fs::edges::kernel_slice_at(bounce, 0, PAGE_SIZE),
    );
    free_page(bounce_phys);
    cache.get_phys(fs_id, ino, page_index)
}
