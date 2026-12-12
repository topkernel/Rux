//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Slab Allocator
//!
//! Efficient memory allocation for small objects, reducing buddy allocator fragmentation.
//!
//! # Design
//! - SlabCache: Cache for managing specific size objects
//! - Slab: Memory pages containing multiple same-size objects
//! - kmalloc/kfree: Public allocation interface
//!
//! # Supported Object Sizes
//! 8, 16, 32, 64, 128, 256, 512, 1024, 2048, 4096 bytes

#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use crate::mm::layout::DEFAULT_SLAB_SIZE;
use crate::sync::spinlock::Spinlock;

/// Page size
const PAGE_SIZE: usize = 4096;

/// Maximum object size (one page)
const MAX_OBJECT_SIZE: usize = PAGE_SIZE;

/// Number of slab caches - derived from object size array
const NUM_CACHES: usize = OBJECT_SIZES.len();

/// Object size array
const OBJECT_SIZES: [usize; 10] = [
    8, 16, 32, 64, 128, 256, 512, 1024, 2048, 4096
];

/// Slab header (stored at the beginning of each slab page)
///
/// `repr(align(8))` + explicit padding pin the header at exactly 16 bytes:
/// objects start at `header_size + i * object_size`, and with a 16-byte
/// header and 8-multiple object sizes every handed-out pointer is at least
/// 8-aligned. The unpadded 14-byte layout left odd-index 8-byte objects on
/// a 2-mod-8 address — fine for the old u16 free-list writes, fatal once
/// arbitrary GlobalAlloc layouts (Box<u64>, ArcInner<...>) flow through.
#[repr(C, align(8))]
pub(super) struct SlabHeader {
    /// Cache index this slab belongs to
    pub(crate) cache_idx: u8,
    /// Object size (pub(super): the INV-MM-4 probe arm reads it)
    pub(super) object_size: u16,
    /// Total object count (pub(super): the INV-MM-4 probe arm reads it)
    pub(super) total_objects: u16,
    /// Free object count
    free_objects: u16,
    /// First free object index
    free_index: u16,
    /// Next slab page index (in slab_pages array)
    next: u16,
    /// Previous slab page index (in slab_pages array)
    prev: u16,
    /// Pad to 16 bytes (see the struct comment)
    _pad: u16,
}

impl SlabHeader {
}

/// Slab cache
pub struct SlabCache {
    /// Object size
    object_size: usize,
    /// Objects per slab
    objects_per_slab: usize,
    /// Free slab list head (page index)
    free_list: u16,
    /// Partially used slab list head
    partial_list: u16,
    /// Fully used slab list head
    full_list: u16,
    /// Statistics: allocation count
    alloc_count: AtomicUsize,
    /// Statistics: free count
    free_count: AtomicUsize,
}

impl SlabCache {
    /// Create new slab cache
    pub const fn new(object_size: usize) -> Self {
        // Calculate objects per slab
        // Reserve header space
        let header_size = core::mem::size_of::<SlabHeader>();
        let usable_size = PAGE_SIZE - header_size;
        let objects_per_slab = if object_size == 0 {
            0
        } else {
            usable_size / object_size
        };

        Self {
            object_size,
            objects_per_slab,
            free_list: 0,
            partial_list: 0,
            full_list: 0,
            alloc_count: AtomicUsize::new(0),
            free_count: AtomicUsize::new(0),
        }
    }

    /// Allocate an object from cache
    pub fn alloc(&mut self, slab_pages: &SlabPages) -> *mut u8 {
        // Prioritize allocation from partial list
        if self.partial_list != 0 {
            let ptr = self.alloc_from_slab(self.partial_list, slab_pages);
            if !ptr.is_null() {
                self.alloc_count.fetch_add(1, Ordering::Relaxed);
                return ptr;
            }
        }

        // If partial is empty, allocate from free list
        if self.free_list != 0 {
            let slab_idx = self.free_list;
            // Move slab from free to partial
            self.free_list = slab_pages.get_next(slab_idx);
            if self.free_list != 0 {
                slab_pages.set_prev(self.free_list, 0);
            }
            slab_pages.set_prev(slab_idx, 0);
            slab_pages.set_next(slab_idx, 0);
            self.partial_list = slab_idx;

            let ptr = self.alloc_from_slab(slab_idx, slab_pages);
            if !ptr.is_null() {
                self.alloc_count.fetch_add(1, Ordering::Relaxed);
                return ptr;
            }
        }

        // No available slab, need to create new one
        if let Some(slab_idx) = self.create_slab(slab_pages) {
            self.partial_list = slab_idx;
            let ptr = self.alloc_from_slab(slab_idx, slab_pages);
            if !ptr.is_null() {
                self.alloc_count.fetch_add(1, Ordering::Relaxed);
                return ptr;
            }
        }

        core::ptr::null_mut()
    }

    /// Allocate object from specified slab
    fn alloc_from_slab(&mut self, slab_idx: u16, slab_pages: &SlabPages) -> *mut u8 {
        let header = slab_pages.get_header_mut(slab_idx);

        if header.free_objects == 0 {
            return core::ptr::null_mut();
        }

        // Get free object index
        let obj_idx = header.free_index;

        // Calculate object address (checked to prevent usize overflow)
        let header_size = core::mem::size_of::<SlabHeader>();
        let obj_offset = match header_size.checked_add(
            (obj_idx as usize).checked_mul(self.object_size).unwrap_or(usize::MAX)
        ) {
            Some(off) => off,
            None => return core::ptr::null_mut(),
        };
        let page_addr = slab_pages.get_page_addr(slab_idx);
        let obj_ptr = (page_addr + obj_offset) as *mut u8;

        // Update header info
        // Read next free index (stored in object memory)
        // obj_ptr points within a slab page allocated from SlabPages;
        // we hold the cache lock so no concurrent alloc/free on this
        // cache (INV-MM-4).
        let next_free = if self.object_size >= 2 {
            super::edges::slab_read_freelist_link(obj_ptr)
        } else {
            obj_idx + 1
        };

        // Validate free-list index: detect corruption by checking the value is
        // either the sentinel (0xFFFF = end-of-list) or a valid object index.
        let max_objects = (PAGE_SIZE - header_size) / self.object_size;
        if next_free != 0xFFFF && next_free as usize >= max_objects {
            // free-list corrupted — treat slab as full. Do NOT return the
            // out-of-range object (review 4.19: returning the pointer hands
            // the caller memory past the slab's object array); fail instead.
            header.free_objects = 0;
            self.move_slab_to_full(slab_idx, slab_pages);
            return core::ptr::null_mut();
        }

        header.free_index = next_free;
        header.free_objects -= 1;

        // Lying-slot guard, alloc arm: the slot the freelist just handed
        // out must have been FREE (bit clear). A set bit means the
        // freelist contained a LIVE slot (cycle/corruption — the overlap
        // producer): refuse the handout, retire the slab (leak — loud
        // beats corrupt), taint + count.
        if let Some((w, m)) = guard_word_bit(slab_idx, obj_idx) {
            if IN_USE_BITS[w].fetch_or(m, Ordering::Relaxed) & m != 0 {
                GUARD_ALLOC_COLLIDE.fetch_add(1, Ordering::Relaxed);
                crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
                // Retire: the freelist is suspect as a whole; free_objects
                // = 0 keeps every future alloc_from_slab off this page.
                header.free_objects = 0;
                self.move_slab_to_full(slab_idx, slab_pages);
                return core::ptr::null_mut();
            }
        }

        // Check if slab is now full
        if header.free_objects == 0 {
            // Move from partial to full
            self.move_slab_to_full(slab_idx, slab_pages);
        }

        obj_ptr
    }

    /// Free object to cache
    ///
    /// Returns false (and leaves the cache untouched) when the pointer does
    /// not name a valid object of THIS cache (review 4.19): the object index
    /// must land inside the slab's object array, be object-aligned, and the
    /// slab header must declare this cache's object size. Without these
    /// checks a kfree fallback loop linked foreign pointers into the wrong
    /// size class' freelist.
    pub fn free(&mut self, ptr: *mut u8, slab_pages: &SlabPages) -> bool {
        // Find slab containing the object
        let page_addr = (ptr as usize) & !(PAGE_SIZE - 1);
        let slab_idx = match slab_pages.find_slab_by_addr(page_addr) {
            Some(idx) => idx,
            None => return false,
        };

        let header = slab_pages.get_header_mut(slab_idx);

        // Validate cache index
        if header.cache_idx as usize >= NUM_CACHES {
            return false;
        }

        // Cache-ownership check: the slab must belong to this size class.
        // header.object_size is written by create_slab() and kmalloc().
        if header.object_size as usize != self.object_size {
            return false;
        }

        // Calculate object index (guarding the header region)
        let header_size = core::mem::size_of::<SlabHeader>();
        let off = ptr as usize;
        if off < page_addr + header_size {
            // Pointer into the slab header — never a valid object.
            return false;
        }
        let obj_offset = off - page_addr - header_size;

        // Alignment: objects start at header_size + i * object_size.
        if obj_offset % self.object_size != 0 {
            return false;
        }

        let obj_idx_u = obj_offset / self.object_size;
        // Bounds: index must be inside this slab's object array (also
        // rejects pointers past the last object, e.g. into the next page).
        if obj_idx_u >= header.total_objects as usize {
            return false;
        }
        let obj_idx = obj_idx_u as u16;

        // Double-free guard: freeing into a slab that already reports every
        // object free would corrupt the freelist head chain.
        if header.free_objects >= header.total_objects {
            return false;
        }

        // Lying-slot guard, free arm: the slot must currently be LIVE (bit
        // set). A clear bit = double free / foreign free of a slot already
        // on the freelist — linking it again would cycle the freelist and
        // hand the slot to a second owner (the overlapping-allocation
        // producer). Refuse, consume, taint, count.
        if let Some((w, m)) = guard_word_bit(slab_idx, obj_idx) {
            if IN_USE_BITS[w].fetch_and(!m, Ordering::Relaxed) & m == 0 {
                GUARD_REFUSED.fetch_add(1, Ordering::Relaxed);
                crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::BAD_PAGE);
                return false;
            }
        }

        // Write object index to object memory (as free list)
        // ptr points within a slab page; we hold the cache lock
        // (INV-MM-4).
        if self.object_size >= 2 {
            super::edges::slab_write_freelist_link(ptr, header.free_index);
        }

        header.free_index = obj_idx;
        header.free_objects += 1;

        self.free_count.fetch_add(1, Ordering::Relaxed);

        // Check slab state change
        let was_full = header.free_objects == 1;
        let is_empty = header.free_objects == header.total_objects;

        if was_full {
            // Move from full to partial
            self.move_slab_from_full(slab_idx, slab_pages);
        } else if is_empty {
            // Move from partial to free (optional: release slab)
            // Keep in partial for now to avoid frequent create/destroy
        }

        true
    }

    /// Create new slab
    fn create_slab(&mut self, slab_pages: &SlabPages) -> Option<u16> {
        // Guard: if objects_per_slab is 0, this cache cannot hold any objects.
        if self.objects_per_slab == 0 {
            return None;
        }

        // Allocate a page from buddy allocator
        let page = slab_pages.alloc_page()?;

        // Initialize slab header
        let header = slab_pages.get_header_mut(page);
        header.cache_idx = 0; // Will be set after return
        header.object_size = self.object_size as u16;
        header.total_objects = self.objects_per_slab as u16;
        header.free_objects = self.objects_per_slab as u16;
        header.free_index = 0;
        header.next = 0;
        header.prev = 0;
        // Lying-slot guard: the page is fresh (or recycled by the
        // region allocator, which never hands a page twice — the index
        // counter only grows) — start with every slot marked FREE.
        guard_clear_page(page);

        // Initialize free list (each object stores next free index)
        let header_size = core::mem::size_of::<SlabHeader>();
        let page_addr = slab_pages.get_page_addr(page);

        for i in 0..self.objects_per_slab - 1 {
            let obj_offset = header_size + i * self.object_size;
            let obj_ptr = (page_addr + obj_offset) as *mut u16;
            // obj_ptr is within a freshly allocated slab page; no
            // concurrent access — this slab is not yet in any list
            // (INV-MM-4 fresh-slab arm).
            super::edges::slab_write_freelist_link(obj_ptr as *mut u8, (i + 1) as u16);
        }

        // Last object's next is 0xFFFF (list end marker)
        if self.objects_per_slab > 0 {
            let last_offset = header_size + (self.objects_per_slab - 1) * self.object_size;
            let last_ptr = (page_addr + last_offset) as *mut u16;
            super::edges::slab_write_freelist_link(last_ptr as *mut u8, 0xFFFF);
        }

        Some(page)
    }

    /// Move slab from partial to full
    fn move_slab_to_full(&mut self, slab_idx: u16, slab_pages: &SlabPages) {
        // Remove from partial list
        let next = slab_pages.get_next(slab_idx);
        let prev = slab_pages.get_prev(slab_idx);

        if prev == 0 {
            self.partial_list = next;
        } else {
            slab_pages.set_next(prev, next);
        }

        if next != 0 {
            slab_pages.set_prev(next, prev);
        }

        // Add to full list head
        slab_pages.set_next(slab_idx, self.full_list);
        slab_pages.set_prev(slab_idx, 0);
        if self.full_list != 0 {
            slab_pages.set_prev(self.full_list, slab_idx);
        }
        self.full_list = slab_idx;
    }

    /// Move slab from full to partial
    fn move_slab_from_full(&mut self, slab_idx: u16, slab_pages: &SlabPages) {
        // Remove from full list
        let next = slab_pages.get_next(slab_idx);
        let prev = slab_pages.get_prev(slab_idx);

        if prev == 0 {
            self.full_list = next;
        } else {
            slab_pages.set_next(prev, next);
        }

        if next != 0 {
            slab_pages.set_prev(next, prev);
        }

        // Add to partial list head
        slab_pages.set_next(slab_idx, self.partial_list);
        slab_pages.set_prev(slab_idx, 0);
        if self.partial_list != 0 {
            slab_pages.set_prev(self.partial_list, slab_idx);
        }
        self.partial_list = slab_idx;
    }
}

// ---------------------------------------------------------------------------
// Lying-slot guard (heapaudit lane, 2026-11-29): one IN-USE bit per object,
// out-of-band (this static table, never inside the slab pages themselves).
//
// The freelist alone cannot tell a live slot from a free one, so a free()
// of an already-free slot on a partially-free slab was accepted silently
// (the old `free_objects >= total_objects` check fires only at the
// completely-empty boundary): the double link made the freelist cycle,
// and the next two allocations returned THE SAME SLOT — the overlapping-
// allocation face of the OH btree-node corruption family (parent links
// cycled inside BTreeMap nodes). The bitmap closes the loop at both
// transitions, under the cache lock that already serializes them:
//   alloc_from_slab: bit must be CLEAR, then set (a SET bit = the freelist
//     handed out a live slot — freelist corruption: retire the slab, loud
//     beats corrupt);
//   free: bit must be SET, then clear (a CLEAR bit = double/foreign free:
//     refuse, consume, taint, count).
// A slot is therefore in the freelist iff its bit is clear and handed out
// iff its bit is set; the magazine-style deferred states that made the
// small_alloc version of this hole ("defers the moment, adds no new
// failure mode") do not exist here — every slab alloc/free runs under the
// cache lock.
//
// Bounded: DEFAULT_SLAB_SIZE / PAGE_SIZE = 4096 pages max
// (effective_static_regions returns DEFAULT_SLAB_SIZE or 0, never more);
// objects_per_slab <= (4096-16)/8 = 510 -> 8 u64 words. Cost: ~3 relaxed
// word RMWs per slab alloc/free under the existing cache lock; the table
// is 256 KiB of .bss (the buddy meta array is 2 MiB — same class).
// ---------------------------------------------------------------------------
const GUARD_MAX_PAGES: usize = DEFAULT_SLAB_SIZE / PAGE_SIZE; // 4096
const GUARD_WORDS: usize = 8; // ceil(510/64)
static IN_USE_BITS: [AtomicU64; GUARD_MAX_PAGES * GUARD_WORDS] =
    [const { AtomicU64::new(0) }; GUARD_MAX_PAGES * GUARD_WORDS];

/// Double/foreign-free refuses (the lying-slot producer count). Nonzero
/// names a real caller-side UAF/double-free or freelist corruption event;
/// printed by slab_stats-style forensics.
pub static GUARD_REFUSED: AtomicUsize = AtomicUsize::new(0);
/// Freelist-handed-out-a-live-slot events at alloc (freelist corruption
/// face; the slab is retired/leaked when this fires).
pub static GUARD_ALLOC_COLLIDE: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn guard_word_bit(slab_idx: u16, obj_idx: u16) -> Option<(usize, u64)> {
    let pi = (slab_idx as usize).wrapping_sub(1); // 1-based -> 0-based
    if pi >= GUARD_MAX_PAGES {
        return None;
    }
    let w = pi * GUARD_WORDS + (obj_idx as usize / 64);
    if obj_idx as usize >= GUARD_WORDS * 64 {
        return None;
    }
    Some((w, 1u64 << (obj_idx as usize % 64)))
}

/// Clear one slab page's in-use bits (create_slab: the page is fresh or
/// recycled; under the owning cache lock).
fn guard_clear_page(slab_idx: u16) {
    let pi = (slab_idx as usize).wrapping_sub(1);
    if pi >= GUARD_MAX_PAGES {
        return;
    }
    for k in 0..GUARD_WORDS {
        IN_USE_BITS[pi * GUARD_WORDS + k].store(0, Ordering::Relaxed);
    }
}

/// Slab page management
///
/// All methods take `&self` (not `&mut self`). Interior mutability is
/// achieved through:
///   - `allocated_pages`: AtomicUsize for lock-free page allocation
///   - `get_header_mut()`: returns raw `&mut SlabHeader` via pointer
///     arithmetic — each slab header lives at a unique page address,
///     and concurrent access to *different* pages is safe because the
///     underlying memory regions don't overlap.
///
/// This design allows `SlabPages` to be shared (`&self`) across CPUs
/// without a global lock, while per-cache spinlocks serialize access
/// to each cache's slab lists.
pub struct SlabPages {
    /// Slab page base address (immutable after init)
    base_addr: usize,
    /// Allocated page count (atomic for lock-free concurrent page allocation)
    allocated_pages: AtomicUsize,
    /// Maximum page count (immutable after init)
    max_pages: usize,
}


impl SlabPages {
    pub const fn new(base_addr: usize, max_pages: usize) -> Self {
        Self {
            base_addr,
            allocated_pages: AtomicUsize::new(0),
            max_pages,
        }
    }

    /// Get base address
    pub fn base_addr(&self) -> usize {
        self.base_addr
    }

    /// Get max pages
    pub fn max_pages(&self) -> usize {
        self.max_pages
    }

    /// Allocate a new page
    fn alloc_page(&self) -> Option<u16> {
        let idx = self.allocated_pages.fetch_add(1, Ordering::AcqRel);
        if idx >= self.max_pages {
            self.allocated_pages.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some((idx + 1) as u16) // Use 1-based index, 0 means null
    }

    /// Get page address
    fn get_page_addr(&self, idx: u16) -> usize {
        self.base_addr + (idx as usize - 1) * PAGE_SIZE
    }

    /// Get slab header
    fn get_header_mut(&self, idx: u16) -> &mut SlabHeader {
        let addr = self.get_page_addr(idx);
        // addr is page-aligned within the slab region; caller holds
        // the cache lock ensuring exclusive access to this slab
        // (INV-MM-4).
        super::edges::slab_header_mut(addr)
    }

    /// Get next slab
    fn get_next(&self, idx: u16) -> u16 {
        self.get_header_mut(idx).next
    }

    /// Set next slab
    fn set_next(&self, idx: u16, next: u16) {
        self.get_header_mut(idx).next = next;
    }

    /// Get previous slab
    fn get_prev(&self, idx: u16) -> u16 {
        self.get_header_mut(idx).prev
    }

    /// Set previous slab
    fn set_prev(&self, idx: u16, prev: u16) {
        self.get_header_mut(idx).prev = prev;
    }

    /// Find slab by address
    fn find_slab_by_addr(&self, addr: usize) -> Option<u16> {
        if addr < self.base_addr {
            return None;
        }
        let offset = addr - self.base_addr;
        if offset >= self.max_pages * PAGE_SIZE {
            return None;
        }
        let idx = (offset / PAGE_SIZE) as u16 + 1;
        if idx as usize > self.allocated_pages.load(Ordering::Acquire) {
            return None;
        }
        Some(idx)
    }
}

/// Slab allocator global state.
///
/// All fields are `Sync`:
///   - `caches`: per-cache `Spinlock` — only one CPU can hold a given cache lock
///   - `pages`: `SlabPages` (Sync proof in mm::edges, atomic page counter)
///   - `initialized`: `AtomicUsize` — lock-free read
///
/// This allows `SLAB_ALLOCATOR` to be a plain `static` (no `mut`), eliminating
/// the `&mut` aliasing UB that existed when multiple CPUs simultaneously called
/// `kmalloc` for different cache indices.
pub(super) fn slab_pages_cell(
) -> &'static core::cell::UnsafeCell<SlabPages> {
    &SLAB_ALLOCATOR.pages
}

pub struct SlabAllocator {
    /// Slab cache array
    caches: [Spinlock<SlabCache>; NUM_CACHES],
    /// Slab page management (UnsafeCell for one-time init write through &self)
    pages: core::cell::UnsafeCell<SlabPages>,
    /// Whether initialized
    initialized: AtomicUsize,
}


/// Static Slab allocator instance.
static SLAB_ALLOCATOR: SlabAllocator = SlabAllocator {
    caches: [
        Spinlock::new(SlabCache::new(8)),
        Spinlock::new(SlabCache::new(16)),
        Spinlock::new(SlabCache::new(32)),
        Spinlock::new(SlabCache::new(64)),
        Spinlock::new(SlabCache::new(128)),
        Spinlock::new(SlabCache::new(256)),
        Spinlock::new(SlabCache::new(512)),
        Spinlock::new(SlabCache::new(1024)),
        Spinlock::new(SlabCache::new(2048)),
        Spinlock::new(SlabCache::new(4096)),
    ],
    pages: core::cell::UnsafeCell::new(SlabPages::new(0, 0)),
    initialized: AtomicUsize::new(0),
};

impl SlabAllocator {
    /// Initialize Slab allocator.
    ///
    /// # Safety
    /// `init()` must be called exactly once, before any concurrent `kmalloc` /
    /// `kfree` calls.  It writes through a raw pointer to initialize the
    /// `SlabPages` fields that are immutable afterwards.  No other CPU may
    /// access `SLAB_ALLOCATOR` concurrently during this call.
    pub fn init(base_addr: usize, max_pages: usize) {
        // init() runs once during boot before secondary CPUs start and
        // before any kmalloc/kfree call (INV-MM-4 init arm).
        super::edges::slab_pages_init(base_addr, max_pages);
        SLAB_ALLOCATOR.initialized.store(1, Ordering::Release);
    }

    /// Check if initialized
    fn is_initialized() -> bool {
        SLAB_ALLOCATOR.initialized.load(Ordering::Acquire) == 1
    }

    /// Get shared reference to pages (safe after init).
    fn pages() -> &'static SlabPages {
        // Pages are only written once during init(); after init all
        // accesses are reads or atomic operations (INV-MM-4 shared arm).
        super::edges::slab_pages()
    }

    /// Find appropriate cache index
    pub(crate) fn find_cache_index(size: usize) -> Option<usize> {
        if size == 0 || size > MAX_OBJECT_SIZE {
            return None;
        }

        for (i, &obj_size) in OBJECT_SIZES.iter().enumerate() {
            if size <= obj_size {
                return Some(i);
            }
        }
        None
    }
}

/// Allocate memory
///
/// # Arguments
/// - `size`: Requested memory size
///
/// # Returns
/// Memory pointer on success, null on failure
/// rux:allocwatch (retired dfx=allocwatch) probe: live lock-word state of every slab cache lock
/// (bit i = caches[i] held at sample time); see debug/allocwatch.rs.
pub fn audit_cache_locks() -> u16 {
    let mut m = 0u16;
    for (i, c) in SLAB_ALLOCATOR.caches.iter().enumerate() {
        if c.is_locked() {
            m |= 1 << i;
        }
    }
    m
}

pub fn kmalloc(size: usize) -> *mut u8 {
    if !SlabAllocator::is_initialized() {
        return core::ptr::null_mut();
    }

    // Find appropriate cache
    let cache_idx = match SlabAllocator::find_cache_index(size) {
        Some(idx) => idx,
        None => return core::ptr::null_mut(),
    };

    // Use lock_irqsave: kmalloc can be called from interrupt context,
    // and an interrupt firing while we hold the slab lock would self-deadlock
    // if the handler also allocates memory.
    let mut cache = SLAB_ALLOCATOR.caches[cache_idx].lock_irqsave();
    // rux:allocwatch (retired dfx=allocwatch): cross-CPU holder stamp (see debug/allocwatch.rs).
    let _aw = crate::debug::allocwatch::guard(
        crate::debug::allocwatch::SITE_SLAB,
        cache_idx as u8,
    );
    let ptr = cache.alloc(SlabAllocator::pages());
    if !ptr.is_null() {
        // Store cache_idx in slab header for O(1) kfree lookup
        let page_addr = (ptr as usize) & !(PAGE_SIZE - 1);
        let header = page_addr as *mut SlabHeader;
        // page_addr is page-aligned and within the slab region; we
        // hold the cache lock (INV-MM-4).
        super::edges::slab_header_mut(page_addr).cache_idx = cache_idx as u8;
        return ptr;
    }

    // DIRECT RECLAIM (the reference kernel's try_to_free_pages in the
    // allocation path): this cache's slab slots are exhausted. The
    // OH service storm's page-cache pages live in exactly these caches
    // (c1024/c4096 = the CachedPage structs and their data buffers), so
    // evicting clean page-cache pages returns slots to THIS freelist —
    // 2026-12-11: without this hook the slab path never woke the
    // reclaim engine (the kswapd wake lived only in the page
    // allocator), the heap hit free=0K and the boot died with
    // ALLOCTHROW. The reclaim allocates/frees through the same caches,
    // so the cache lock must be released first; and it must not run
    // from interrupt context (an IRQ-triggered allocation wakes kswapd
    // only — the task-context retry owns the synchronous pass).
    drop(cache);
    crate::mm::kswapd::wakeup_kswapd(0);
    // The synchronous pass takes the page cache's own locks, so it is a
    // sleeping-class operation: run it only where might_sleep() allows
    // sleeping — preempt_count() == 0. in_interrupt() alone misses the
    // common case: a task-context caller that holds a spinlock (or has
    // IRQs disabled) and allocates inside the critical section. Its
    // reclaim then re-entered the page cache, whose flush parks entries
    // under the `retired` lock the caller itself holds — the self-deadlock
    // behind the boot DEADLOCK reports of 2026-12-12 (the PAGE_CACHE
    // `retired` lock, waiter in flush_parked: 4/4 OH boots and the
    // Ubuntu desktop boot on main).
    if crate::interrupt::preempt::preempt_count() == 0 {
        // The kernel-heap exhaustion is invisible to the zone
        // watermarks (the zones track the USER page allocator; the
        // page-cache pages live in THIS heap). The reclaim that
        // refills this freelist is the page cache's own shrink:
        // evicting clean CachedPages kfrees their structs and data
        // buffers — the slots return to exactly the cache that is
        // exhausted. The zone reclaimer (try_to_free_pages) sees a
        // different pool and frees nothing here.
        let pc_freed = crate::fs::page_cache::get_page_cache().shrink(256);
        let freed = crate::mm::vmscan::try_to_free_pages(0) + pc_freed;
        if freed > 0 {
            let mut cache = SLAB_ALLOCATOR.caches[cache_idx].lock_irqsave();
            let ptr = cache.alloc(SlabAllocator::pages());
            if !ptr.is_null() {
                let page_addr = (ptr as usize) & !(PAGE_SIZE - 1);
                super::edges::slab_header_mut(page_addr).cache_idx = cache_idx as u8;
            }
            return ptr;
        }
    }
    core::ptr::null_mut()
}

/// Free memory
///
/// # Arguments
/// - `ptr`: Memory pointer to free
pub fn kfree(ptr: *mut u8) {
    if ptr.is_null() || !SlabAllocator::is_initialized() {
        return;
    }

    // O(1) lookup: read cache_idx from slab header
    let page_addr = (ptr as usize) & !(PAGE_SIZE - 1);
    let base = SlabAllocator::pages().base_addr();
    let max_pages = SlabAllocator::pages().max_pages();
    let slab_end = base + max_pages * PAGE_SIZE;

    // Check if pointer is within slab region
    if page_addr >= base && page_addr < slab_end {
        let header = page_addr as *const SlabHeader;
        // page_addr is within the slab region (checked above); the slab
        // header was written by kmalloc and is stable (INV-MM-4).
        let idx = super::edges::slab_header_cache_idx(page_addr) as usize;
        if idx < NUM_CACHES {
            let mut cache = SLAB_ALLOCATOR.caches[idx].lock_irqsave();
            if cache.free(ptr, SlabAllocator::pages()) {
                return;
            }
        }
    }

    // Fallback: linear search for non-slab pointers or corrupted header
    for i in 0..NUM_CACHES {
        let mut cache = SLAB_ALLOCATOR.caches[i].lock_irqsave();
        // rux:allocwatch (retired dfx=allocwatch): cross-CPU holder stamp (see debug/allocwatch.rs).
        let _aw = crate::debug::allocwatch::guard(
            crate::debug::allocwatch::SITE_SLAB,
            i as u8,
        );
        if cache.free(ptr, SlabAllocator::pages()) {
            return;
        }
    }
}

/// Allocate and zero memory
///
/// # Arguments
/// - `size`: Requested memory size
///
/// # Returns
/// Zeroed memory pointer on success, null on failure
pub fn kzalloc(size: usize) -> *mut u8 {
    let ptr = kmalloc(size);
    if !ptr.is_null() {
        // ptr was returned by kmalloc, size matches the allocation
        // (INV-MM-4 owned arm).
        super::edges::slab_zero(ptr, size);
    }
    ptr
}

/// Initialize Slab allocator
///
/// # Arguments
/// - `base_addr`: Slab memory region start address
/// - `size`: Slab memory region size
pub fn init_slab(base_addr: usize, size: usize) {
    let max_pages = size / PAGE_SIZE;
    SlabAllocator::init(base_addr, max_pages);
}

/// Check if Slab allocator is initialized
pub fn is_slab_initialized() -> bool {
    SlabAllocator::is_initialized()
}

/// Get the slab region's actual bounds as configured by init_slab()
/// — (base_addr, base + max_pages * PAGE_SIZE), or None before init.
///
/// Consumers that must distinguish slab pointers from heap pointers
/// (CombinedAllocator::dealloc) should use this instead of guessing
/// "heap_end + hardcoded 4MB" (review 4.8: dual-source drifted).
pub fn slab_region() -> Option<(usize, usize)> {
    if !SlabAllocator::is_initialized() {
        return None;
    }
    let pages = SlabAllocator::pages();
    let base = pages.base_addr();
    let end = base + pages.max_pages() * PAGE_SIZE;
    Some((base, end))
}

/// Forensic span for an address inside the STATIC SLAB region — the
/// missing third leg of the lock-scribble resolver pair
/// (small_alloc::object_span + buddy_block_span cover the buddy heap;
/// every slab-resident object previously resolved to "no live allocator
/// span", the scribble-hunt face). Returns
/// `(object_base, object_size, cache_idx)` when `addr` lies inside a
/// populated slab page's object array. Read-only over the page header
/// (torn-tolerant probe — same diagnostic contract as object_span); no
/// locks, safe from any context.
pub fn slab_region_span(addr: usize) -> Option<(usize, usize, u8)> {
    let (base, end) = slab_region()?;
    let page = addr & !(PAGE_SIZE - 1);
    if page < base || page >= end {
        return None;
    }
    let slab_idx = SlabAllocator::pages().find_slab_by_addr(page)?;
    let (cache_idx, object_size, total_objects) =
        super::edges::slab_header_probe(page);
    if cache_idx as usize >= NUM_CACHES
        || object_size == 0
        || object_size as usize > PAGE_SIZE
        || total_objects == 0
    {
        return None; // torn/garbage header
    }
    let hdr_size = core::mem::size_of::<SlabHeader>();
    if addr - page < hdr_size {
        return None; // inside the page header, not an object
    }
    let off = addr - page - hdr_size;
    if off >= total_objects as usize * object_size as usize {
        return None; // past the object array
    }
    let obj_idx = off / object_size as usize;
    Some((
        page + hdr_size + obj_idx * object_size as usize,
        object_size as usize,
        cache_idx,
    ))
}

/// Get Slab statistics
pub fn slab_stats() -> SlabStats {
    let mut stats = SlabStats::default();

    if !SlabAllocator::is_initialized() {
        return stats;
    }

    // Use lock_irqsave: interrupts must be disabled while holding slab locks.
    // A timer interrupt firing mid-lock can invoke kmalloc (which uses
    // lock_irqsave on the same cache), causing a self-deadlock on the
    // current CPU since the IRQ handler spins forever waiting for the
    // lock held by the preempted context.
    for i in 0..NUM_CACHES {
        let mut cache = SLAB_ALLOCATOR.caches[i].lock_irqsave();
        stats.cache_stats[i] = CacheStats {
            object_size: cache.object_size,
            alloc_count: cache.alloc_count.load(Ordering::Relaxed),
            free_count: cache.free_count.load(Ordering::Relaxed),
        };
    }
    stats.total_pages = SlabAllocator::pages().allocated_pages.load(Ordering::Relaxed);

    stats
}

/// Cache statistics
#[derive(Debug, Clone, Copy, Default)]
pub struct CacheStats {
    pub object_size: usize,
    pub alloc_count: usize,
    pub free_count: usize,
}

/// Slab statistics
#[derive(Debug, Clone, Copy, Default)]
pub struct SlabStats {
    pub cache_stats: [CacheStats; NUM_CACHES],
    pub total_pages: usize,
}

