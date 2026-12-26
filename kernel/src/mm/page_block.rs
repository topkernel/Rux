//! Blocks of the kernel heap that the page allocator gives.
//!
//! The kernel heap is a fixed region cut by a buddy allocator, and
//! nothing in it ever moves. Under load its free memory ends up in
//! pieces: in the 72-hour soak of 2026-12-27 the heap had 583 MB free
//! and no block above 256 KB after two minutes, 122 MB free and no block
//! above 32 KB after three. From then on every allocation above the
//! largest block failed, with most of the heap and all of the rest of
//! memory free; an allocation made under a lock (interrupts off) ended in
//! a panic, because a failed one there has no caller to return to.
//!
//! The reference has no such class: its kmalloc above the slab's largest
//! object is an allocation of the page allocator, which reclaims and
//! compacts. Here a block the heap cannot give comes from the page
//! allocator the same way: `alloc_pages` without waiting (the caller may
//! hold a lock), reached through the kernel's linear mapping. The first
//! frame of such a block carries the page type [`PageType::PageBlock`],
//! which tells its free apart from a pointer that belongs to nobody; the
//! type is back to Normal before the block is returned.
//!
//! Layouts of at most 4096 bytes aligned to at most 8, the slab's, never
//! come here: a page for a small object is many times its size, and the
//! heap's reclaim is their way out.

#![forbid(unsafe_code)]

use core::alloc::Layout;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::mm::page_desc::{PageType, PHYS_MEMORY_BASE, nr_descs};
use crate::mm::zone::GfpFlags;

const PAGE_SIZE: usize = 4096;

/// Blocks taken from the page allocator since boot, live ones, and the
/// bytes of the live ones.
pub static TAKEN: AtomicU64 = AtomicU64::new(0);
pub static LIVE: AtomicUsize = AtomicUsize::new(0);
pub static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

/// The kernel's linear mapping of the frames that have a descriptor
/// (zero until the first block was taken): a block handed out here lies
/// inside it, and no pointer outside it is looked at.
static WINDOW_LO: AtomicUsize = AtomicUsize::new(0);
static WINDOW_HI: AtomicUsize = AtomicUsize::new(0);

/// Whether the slab takes a shot at `layout` first: the combined
/// allocator's fast path asks this, and a layout it refuses is the one
/// that ends up here when the heap has no block.
#[inline]
pub(crate) fn slab_first(layout: &Layout) -> bool {
    layout.size() <= 4096 && layout.align() <= 8
}

/// A block of `order` for `layout`, when the heap has none. `order` is
/// the heap's own for the layout (the size and the alignment, whichever
/// is larger), so the free computes the same.
pub(crate) fn alloc(layout: Layout, order: usize) -> *mut u8 {
    if order > crate::mm::zone::MAX_ORDER {
        return core::ptr::null_mut();
    }
    let phys = crate::mm::page_alloc::alloc_pages(GfpFlags::GFP_ATOMIC, order);
    if phys == 0 {
        return core::ptr::null_mut();
    }
    if let Some(page) = crate::mm::edges::page_ref_of(phys / PAGE_SIZE) {
        page.set_page_type(PageType::PageBlock);
    }
    note_window();
    TAKEN.fetch_add(1, Ordering::Relaxed);
    LIVE.fetch_add(1, Ordering::Relaxed);
    LIVE_BYTES.fetch_add(PAGE_SIZE << order, Ordering::Relaxed);
    crate::arch::mm::phys_to_virt(crate::arch::mm::PhysAddr::new(phys as u64)).0 as *mut u8
}

/// Give back a block that came from here; false when `ptr` is not one
/// (a caller hands over every pointer outside the heap and the slab, and
/// those are left alone, as before).
pub(crate) fn free(ptr: *mut u8, order: usize) -> bool {
    let addr = ptr as usize;
    let lo = WINDOW_LO.load(Ordering::Acquire);
    let hi = WINDOW_HI.load(Ordering::Acquire);
    if lo == 0 || addr < lo || addr >= hi {
        return false;
    }
    let phys = crate::arch::mm::virt_to_phys(crate::arch::mm::VirtAddr::new(addr as u64))
        .bits() as usize;
    let Some(page) = crate::mm::edges::page_ref_of(phys / PAGE_SIZE) else {
        return false;
    };
    if page.page_type() != PageType::PageBlock {
        return false;
    }
    page.set_page_type(PageType::Normal);
    LIVE.fetch_sub(1, Ordering::Relaxed);
    LIVE_BYTES.fetch_sub(PAGE_SIZE << order, Ordering::Relaxed);
    crate::mm::page_alloc::free_pages(phys, order);
    true
}

/// The block on the first frame `pfn`, when it is one: the state a free
/// leaves or finds, for the tests.
pub(crate) fn is_block_frame(pfn: usize) -> bool {
    crate::mm::edges::page_ref_of(pfn)
        .map(|page| page.page_type() == PageType::PageBlock)
        .unwrap_or(false)
}

/// Whether the byte at `addr` lies in a block the page allocator gave.
/// A kernel object in such a block is of the same standing as one in the
/// heap, and the screens that tell a kernel pointer from a corrupted one
/// ask this for the addresses outside the heap (the stack top a context
/// switch publishes, a stack bottom on its way back, a task). The type
/// sits on the first frame of the block, which lies up to sixteen frames
/// below the frame of `addr` for the blocks a task or a stack takes; the
/// block's order says whether `addr` is inside it.
pub fn holds(addr: usize) -> bool {
    let lo = WINDOW_LO.load(Ordering::Acquire);
    let hi = WINDOW_HI.load(Ordering::Acquire);
    if lo == 0 || addr < lo || addr >= hi {
        return false;
    }
    let phys = crate::arch::mm::virt_to_phys(crate::arch::mm::VirtAddr::new(addr as u64))
        .bits() as usize;
    let mut pfn = phys / PAGE_SIZE;
    for _ in 0..16 {
        if let Some(page) = crate::mm::edges::page_ref_of(pfn) {
            if page.page_type() == PageType::PageBlock {
                let base = pfn * PAGE_SIZE;
                return phys >= base && phys - base < (PAGE_SIZE << page.order());
            }
        }
        if pfn == 0 {
            break;
        }
        pfn -= 1;
    }
    false
}

fn note_window() {
    if WINDOW_LO.load(Ordering::Acquire) != 0 {
        return;
    }
    let lo = crate::arch::mm::phys_to_virt(crate::arch::mm::PhysAddr::new(PHYS_MEMORY_BASE as u64))
        .0 as usize;
    let end = PHYS_MEMORY_BASE + nr_descs() * PAGE_SIZE;
    let hi = crate::arch::mm::phys_to_virt(crate::arch::mm::PhysAddr::new(end as u64)).0 as usize;
    if lo != 0 && lo < hi {
        WINDOW_LO.store(lo, Ordering::Release);
        WINDOW_HI.store(hi, Ordering::Release);
    }
}
