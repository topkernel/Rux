//! The kernel heap's watermarks and reclaim (tests/heap_reclaim.rs).
//!
//! The kernel heap (mm/buddy_allocator.rs) keeps a band above its min
//! watermark for the allocations made under a lock, which cannot
//! reclaim: a task that can reclaim puts the heap back above the band
//! when its allocation came out of it, and kswapd and the direct
//! reclaimers free what nobody uses (the dentries and inodes of a
//! lookup). Until 2026-12-12 nothing freed a dentry and a walk over a
//! large tree filled the heap until the next allocation failed (the
//! stock OH boot ran out of heap during init's recursive restorecon
//! walk).
//!
//! The code under test: the allocator's free-page count, its
//! watermarks, and the band rule of `combined_alloc`. The runner is the
//! root task, so its allocations run in task context with no lock held.

use alloc::format;

use super::{test_fail, test_group_start, test_pass};

const NAME: &str = "mm: kernel heap watermarks and reclaim";

pub fn test_heap_reclaim() {
    test_group_start(NAME);
    macro_rules! check {
        ($name:expr, $cond:expr, $($arg:tt)*) => {
            if $cond {
                test_pass($name);
            } else {
                test_fail($name, &format!($($arg)*));
            }
        };
    }

    // The kernel heap's free bytes are the free-page count the allocator
    // keeps with its bitmap. The count and the bitmap are read without
    // the allocator lock, so a page taken in between can split one
    // reading: try until they agree. The allocator's census walks the
    // free lists, the same way.
    let heap_size = crate::mm::buddy_free_census_lockfree().0;
    let mut agreed = 0u32;
    let mut seen = (0usize, 0usize, 0usize);
    for _ in 0..8 {
        let counter = crate::mm::buddy_allocator::heap_free_bytes();
        let bitmap = crate::mm::buddy_allocator::heap_free_pages_of_bitmap() * 4096;
        let census = crate::mm::buddy_free_census_lockfree().1;
        seen = (counter, bitmap, census);
        if counter == bitmap {
            agreed |= 1;
        }
        if counter == census {
            agreed |= 2;
        }
        if agreed == 3 {
            break;
        }
    }
    check!("kernel heap: the free bytes are the free bitmap's population count",
        agreed & 1 != 0, "counter {} K, bitmap {} K, heap {} K", seen.0 / 1024, seen.1 / 1024,
        heap_size / 1024);
    check!("kernel heap: the free bytes agree with the free-list census",
        agreed & 2 != 0, "counter {} K, census {} K, heap {} K", seen.0 / 1024, seen.2 / 1024,
        heap_size / 1024);
    let (low, high) = (
        crate::mm::buddy_allocator::heap_watermark(crate::mm::zone::WMARK_LOW),
        crate::mm::buddy_allocator::heap_watermark(crate::mm::zone::WMARK_HIGH),
    );
    check!("kernel heap: the watermarks are a sixty-fourth of the heap and up, and this heap is above them",
        low == heap_size / 64 + heap_size / 64 / 4
            && high == heap_size / 64 + heap_size / 64 / 2
            && !crate::mm::buddy_allocator::heap_below_watermark(crate::mm::zone::WMARK_LOW),
        "low {} K, high {} K, heap {} K, free {} K", low / 1024, high / 1024, heap_size / 1024,
        seen.0 / 1024);

    // The band above the min watermark is what the allocations made
    // under a lock have to live on: a task that allocates out of it puts
    // the heap back above it first (a reclaim pass), a task under a lock
    // takes from it. The heap is put in its band by the min watermark.
    let min = crate::mm::buddy_allocator::heap_watermark(crate::mm::zone::WMARK_MIN);
    crate::mm::buddy_allocator::heap_min_watermark_set(seen.0 + 1024 * 1024);
    let passes = crate::mm::buddy_allocator::HEAP_RECLAIM_PASSES.load(core::sync::atomic::Ordering::Relaxed);
    let from_task = core::hint::black_box(alloc::boxed::Box::new([0u8; 256]));
    let task_passes = crate::mm::buddy_allocator::HEAP_RECLAIM_PASSES.load(core::sync::atomic::Ordering::Relaxed)
        - passes;
    drop(from_task);
    static BAND_LOCK: crate::sync::spinlock::Spinlock<u32> = crate::sync::spinlock::Spinlock::new(0);
    let passes = crate::mm::buddy_allocator::HEAP_RECLAIM_PASSES.load(core::sync::atomic::Ordering::Relaxed);
    let under_lock = {
        let _held = BAND_LOCK.lock();
        core::hint::black_box(alloc::boxed::Box::new([0u8; 256]))
    };
    let locked_passes = crate::mm::buddy_allocator::HEAP_RECLAIM_PASSES.load(core::sync::atomic::Ordering::Relaxed)
        - passes;
    drop(under_lock);
    crate::mm::buddy_allocator::heap_min_watermark_set(min);
    check!("kernel heap: an allocation out of the band above the min watermark runs a reclaim pass, and one under a lock takes from the band",
        task_passes == 1 && locked_passes == 0,
        "passes for the task's allocation {}, for the one under a lock {}; reclaim allowed {}, in band {}, \
         free {} K, min {} K",
        task_passes, locked_passes, crate::mm::buddy_allocator::heap_reclaim_allowed(),
        crate::mm::buddy_allocator::heap_in_band(0),
        crate::mm::buddy_allocator::heap_free_bytes() / 1024,
        crate::mm::buddy_allocator::heap_watermark(crate::mm::zone::WMARK_MIN) / 1024);
}
