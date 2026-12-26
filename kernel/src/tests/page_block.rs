//! Boot-time unit tests of the blocks the page allocator gives the
//! kernel heap (mm/page_block.rs).
//!
//! The rows need the state the soak of 2026-12-27 ended in: a heap with
//! free memory and no block of 64 KB or more. The setup makes that state
//! for real, through the buddy's own allocation: it takes every block of
//! the heap that could hold 64 KB (half of the heap's free memory stays
//! in the lower orders) and gives them back at the end.

use alloc::vec::Vec;
use core::alloc::Layout;
use core::sync::atomic::Ordering;

use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::mm::buddy_allocator::{
    HEAP_ALLOCATOR, buddy_free_census_lockfree, dealloc_direct, dealloc_untracked_pub,
};
use crate::mm::deferred_free::defer_dealloc;
use crate::mm::page_block;

const GROUP: &str = "page-block";
const BLOCK: usize = 64 * 1024;

fn high_orders_free() -> usize {
    let (_, _, blocks) = buddy_free_census_lockfree();
    blocks.iter().skip(4).map(|&n| n as usize).sum()
}

/// Take every block of the heap that could hold `BLOCK` bytes.
fn take_high_orders() -> Vec<(*mut u8, Layout)> {
    let layout = Layout::from_size_align(BLOCK, 4096).unwrap();
    let mut held = Vec::new();
    while high_orders_free() > 0 && held.len() < (1 << 17) {
        let ptr = HEAP_ALLOCATOR.alloc(layout);
        if ptr.is_null() {
            break;
        }
        held.push((ptr, layout));
    }
    held
}

fn give_back(held: Vec<(*mut u8, Layout)>) {
    for (ptr, layout) in held {
        HEAP_ALLOCATOR.dealloc(ptr, layout);
    }
}

/// Live blocks, their bytes, the blocks taken since boot.
fn live() -> (usize, usize, u64) {
    (
        page_block::LIVE.load(Ordering::Relaxed),
        page_block::LIVE_BYTES.load(Ordering::Relaxed),
        page_block::TAKEN.load(Ordering::Relaxed),
    )
}

fn in_heap_or_slab(p: usize) -> bool {
    let (lo, hi) = HEAP_ALLOCATOR.heap_bounds();
    (p >= lo && p < hi)
        || crate::mm::slab::slab_region()
            .map(|(s, e)| p >= s && p < e)
            .unwrap_or(false)
}

fn block_frame(p: usize) -> bool {
    page_block::is_block_frame(crate::mm::page_alloc::virt_to_pfn(p))
}

/// Fill the whole of `v` and read it back.
fn whole_range(v: &mut [u8]) -> bool {
    for (i, b) in v.iter_mut().enumerate() {
        *b = (i.wrapping_mul(31).wrapping_add(7)) as u8;
    }
    v.iter()
        .enumerate()
        .all(|(i, &b)| b == (i.wrapping_mul(31).wrapping_add(7)) as u8)
}

/// Fill the whole of `v`, a word each, and read it back.
fn whole_words(v: &mut [u64]) -> bool {
    for (i, w) in v.iter_mut().enumerate() {
        *w = (i as u64).wrapping_mul(0x9E3779B9).wrapping_add(7);
    }
    v.iter()
        .enumerate()
        .all(|(i, &w)| w == (i as u64).wrapping_mul(0x9E3779B9).wrapping_add(7))
}

/// A block of `BLOCK` bytes as a raw pointer with its layout; the value
/// it came in is forgotten, the free is the caller's.
fn raw_block() -> (*mut u8, Layout) {
    let mut v: Vec<u8> = alloc::vec![0u8; BLOCK];
    let raw = v.as_mut_ptr();
    core::mem::forget(v);
    (raw, Layout::from_size_align(BLOCK, 1).unwrap())
}

pub fn test_page_block() {
    test_group_start(GROUP);

    let before = live();
    let held = take_high_orders();
    if high_orders_free() != 0 {
        give_back(held);
        test_skip(
            "with no block of 64 KB in the heap, the allocation comes from the page allocator",
            "the heap still has a large block after they were all taken",
        );
        return;
    }

    let name = "with no block of 64 KB in the heap, the allocation comes from the page allocator";
    let mut v: Vec<u8> = alloc::vec![0u8; BLOCK];
    let p = v.as_mut_ptr() as usize;
    if v.len() == BLOCK
        && live() == (before.0 + 1, before.1 + BLOCK, before.2 + 1)
        && !in_heap_or_slab(p)
        && p % 4096 == 0
        && block_frame(p)
        && whole_range(&mut v)
    {
        test_pass(name);
    } else {
        test_fail(name, "the block did not come from the page allocator");
    }
    drop(v);
    let name = "the free of the block returns it to the page allocator";
    if live() == (before.0, before.1, before.2 + 1) && !block_frame(p) {
        test_pass(name);
    } else {
        test_fail(name, "the block is still counted, or its frame still marked");
    }

    let name = "a block of a megabyte comes the same way";
    let mut big: Vec<u8> = alloc::vec![0u8; 1 << 20];
    if live() == (before.0 + 1, before.1 + (1 << 20), before.2 + 2)
        && !in_heap_or_slab(big.as_mut_ptr() as usize)
        && whole_range(&mut big)
    {
        test_pass(name);
    } else {
        test_fail(name, "the block did not come from the page allocator");
    }
    drop(big);

    let name = "a block aligned to a word comes the same way";
    let mut words: Vec<u64> = alloc::vec![0u64; BLOCK / 8];
    let wp = words.as_mut_ptr() as usize;
    if live() == (before.0 + 1, before.1 + BLOCK, before.2 + 3)
        && !in_heap_or_slab(wp)
        && wp % 8 == 0
        && whole_words(&mut words)
    {
        test_pass(name);
    } else {
        test_fail(name, "the block did not come from the page allocator");
    }
    drop(words);

    let name = "a growth past the block moves it to a new one from the page allocator";
    // The growth doubles the capacity: the new block is 128 KB.
    let mut v: Vec<u8> = Vec::with_capacity(BLOCK);
    v.resize(BLOCK + 4096, 5);
    if v.len() == BLOCK + 4096
        && v.iter().all(|&b| b == 5)
        && live() == (before.0 + 1, before.1 + 2 * BLOCK, before.2 + 5)
    {
        test_pass(name);
    } else {
        test_fail(name, "the grown block is not one from the page allocator");
    }
    drop(v);

    let name = "a small object still comes from the heap";
    let mut v: Vec<u8> = alloc::vec![0u8; 64];
    v[0] = 1;
    if in_heap_or_slab(v.as_mut_ptr() as usize) && live() == (before.0, before.1, before.2 + 5) {
        test_pass(name);
    } else {
        test_fail(name, "a 64-byte object came from the page allocator");
    }
    drop(v);

    let mut returned = true;
    for path in 0..3 {
        let (raw, layout) = raw_block();
        if live() != (before.0 + 1, before.1 + BLOCK, before.2 + 6 + path as u64) {
            returned = false;
        }
        match path {
            0 => dealloc_direct(raw, layout),
            1 => dealloc_untracked_pub(raw, layout),
            _ => defer_dealloc(raw as usize, layout),
        }
        if live() != (before.0, before.1, before.2 + 6 + path as u64) {
            returned = false;
        }
    }
    let name = "the other free paths return such a block";
    if returned && live() == (before.0, before.1, before.2 + 8) {
        test_pass(name);
    } else {
        test_fail(name, "a free path did not return the block to the page allocator");
    }

    let name = "a second free of the block is refused";
    let (raw, layout) = raw_block();
    dealloc_direct(raw, layout);
    let at = live();
    dealloc_direct(raw, layout);
    dealloc_untracked_pub(raw, layout);
    defer_dealloc(raw as usize, layout);
    if at == (before.0, before.1, before.2 + 9) && live() == at {
        test_pass(name);
    } else {
        test_fail(name, "a frame that is not a block was passed to the page allocator");
    }

    let name = "a pointer of the heap is not taken for one";
    let mut v: Vec<u8> = alloc::vec![0u8; 8192];
    let refused = !page_block::free(v.as_mut_ptr(), 1);
    v[..].fill(9);
    if in_heap_or_slab(v.as_mut_ptr() as usize) && refused && live() == at && v[8191] == 9 {
        test_pass(name);
    } else {
        test_fail(name, "a heap pointer was taken for a block of the page allocator");
    }
    drop(v);

    give_back(held);
    let name = "the blocks the setup took are back in the heap";
    if high_orders_free() > 0 && live() == (before.0, before.1, before.2 + 9) {
        test_pass(name);
    } else {
        test_fail(name, "the heap has no large block after they were given back");
    }
}
