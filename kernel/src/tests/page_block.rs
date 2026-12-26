//! Boot-time unit tests of the blocks the page allocator gives the
//! kernel heap (mm/page_block.rs).
//!
//! The rows need the state the soak of 2026-12-27 ended in: a heap with
//! free memory and no block of 64 KB or more. The setup makes that state
//! for real, through the buddy's own allocation: it takes every block of
//! the heap that could hold 64 KB (half of the heap's free memory stays
//! in the lower orders) and gives them back at the end.
//!
//! The counts are compared around each step, never against their value
//! at the start: while the heap has no large block, any allocation of
//! the kernel's own may take a block from the page allocator. And the
//! heap gets large blocks back while the rows run (frees of the
//! kernel's own join their buddies), so every row drains it again
//! first: a block it then takes out of the heap is the row's own
//! failure, named as such.

use alloc::string::String;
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

/// Live blocks, their bytes, the blocks taken since boot.
type Counts = (usize, usize, u64);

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

/// Drain again: take the large blocks the heap got back since the last
/// call; false when one is left that cannot be taken.
fn keep_drained(held: &mut Vec<(*mut u8, Layout)>) -> bool {
    held.extend(take_high_orders());
    high_orders_free() == 0
}

fn give_back(held: Vec<(*mut u8, Layout)>) {
    for (ptr, layout) in held {
        HEAP_ALLOCATOR.dealloc(ptr, layout);
    }
}

fn live() -> Counts {
    (
        page_block::LIVE.load(Ordering::Relaxed),
        page_block::LIVE_BYTES.load(Ordering::Relaxed),
        page_block::TAKEN.load(Ordering::Relaxed),
    )
}

/// The block at `p`, of `bytes`, came from the page allocator since `t`:
/// one more taken, one more live of at least its size, outside the heap,
/// on a marked frame.
fn came_from_pages(t: Counts, p: usize, bytes: usize) -> bool {
    let now = live();
    now.2 >= t.2 + 1
        && now.0 >= t.0 + 1
        && now.1 >= t.1 + bytes
        && !in_heap_or_slab(p)
        && block_frame(p)
}

/// The block at `p`, of `bytes`, went back to the page allocator since
/// `held`: one live block fewer, its frame unmarked.
fn went_back(held: Counts, p: usize) -> bool {
    live().0 < held.0 && !block_frame(p)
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

fn counts(a: Counts, b: Counts) -> String {
    alloc::format!("{:?} then {:?}", a, b)
}

pub fn test_page_block() {
    test_group_start(GROUP);

    let mut held = take_high_orders();
    if !keep_drained(&mut held) {
        give_back(held);
        test_skip(
            "with no block of 64 KB in the heap, the allocation comes from the page allocator",
            "the heap still has a large block after they were all taken",
        );
        return;
    }

    let name = "with no block of 64 KB in the heap, the allocation comes from the page allocator";
    keep_drained(&mut held);
    let t = live();
    let mut v: Vec<u8> = alloc::vec![0u8; BLOCK];
    let p = v.as_mut_ptr() as usize;
    let ok = came_from_pages(t, p, BLOCK) && p % 4096 == 0 && whole_range(&mut v);
    let held_now = live();
    if ok {
        test_pass(name);
    } else {
        test_fail(name, &alloc::format!("block {:#x}, counts {}", p, counts(t, live())));
    }
    drop(v);
    let name = "the free of the block returns it to the page allocator";
    if ok && went_back(held_now, p) {
        test_pass(name);
    } else {
        test_fail(name, &counts(held_now, live()));
    }

    let name = "a block of a megabyte comes the same way";
    keep_drained(&mut held);
    let t = live();
    let mut big: Vec<u8> = alloc::vec![0u8; 1 << 20];
    let big_p = big.as_mut_ptr() as usize;
    let ok = came_from_pages(t, big_p, 1 << 20) && whole_range(&mut big);
    let held_now = live();
    if ok {
        test_pass(name);
    } else {
        test_fail(name, &alloc::format!("block {:#x}, counts {}", big_p, counts(t, live())));
    }
    drop(big);
    if !went_back(held_now, big_p) {
        test_fail(name, "the megabyte did not go back");
    }

    let name = "a block aligned to a word comes the same way";
    keep_drained(&mut held);
    let t = live();
    let mut words: Vec<u64> = alloc::vec![0u64; BLOCK / 8];
    let words_p = words.as_mut_ptr() as usize;
    let ok = came_from_pages(t, words_p, BLOCK) && words_p % 8 == 0 && whole_words(&mut words);
    let held_now = live();
    if ok {
        test_pass(name);
    } else {
        test_fail(name, &alloc::format!("block {:#x}, counts {}", words_p, counts(t, live())));
    }
    drop(words);
    if !went_back(held_now, words_p) {
        test_fail(name, "the block did not go back");
    }

    let name = "a growth past the block moves it to a new one from the page allocator";
    // The growth doubles the capacity: the new block is 128 KB.
    keep_drained(&mut held);
    let t = live();
    let mut v: Vec<u8> = Vec::with_capacity(BLOCK);
    v.resize(BLOCK + 4096, 5);
    let grew_p = v.as_mut_ptr() as usize;
    let now = live();
    let ok = v.len() == BLOCK + 4096
        && v.iter().all(|&b| b == 5)
        && now.2 >= t.2 + 2
        && now.0 >= t.0 + 1
        && now.1 >= t.1 + 2 * BLOCK
        && !in_heap_or_slab(grew_p)
        && block_frame(grew_p);
    let held_now = now;
    if ok {
        test_pass(name);
    } else {
        test_fail(name, &alloc::format!("block {:#x}, counts {}", grew_p, counts(t, now)));
    }
    drop(v);
    if !went_back(held_now, grew_p) {
        test_fail(name, "the grown block did not go back");
    }

    let name = "a small object still comes from the heap";
    let mut v: Vec<u8> = alloc::vec![0u8; 64];
    v[0] = 1;
    if in_heap_or_slab(v.as_mut_ptr() as usize) {
        test_pass(name);
    } else {
        test_fail(name, "a 64-byte object came from the page allocator");
    }
    drop(v);

    let mut why = String::new();
    for path in 0..3 {
        keep_drained(&mut held);
        let taken_at = live();
        let (raw, layout) = raw_block();
        let held_now = live();
        let marked = block_frame(raw as usize) && !in_heap_or_slab(raw as usize);
        let after = match path {
            0 => {
                dealloc_direct(raw, layout);
                live()
            }
            1 => {
                dealloc_untracked_pub(raw, layout);
                live()
            }
            _ => {
                defer_dealloc(raw as usize, layout);
                live()
            }
        };
        if !(held_now.2 >= taken_at.2 + 1
            && held_now.0 >= taken_at.0 + 1
            && held_now.1 >= taken_at.1 + BLOCK
            && marked)
            || after.0 >= held_now.0
            || block_frame(raw as usize)
        {
            why = alloc::format!(
                "path {}: before {:?}, held {:?}, after {:?}, marked {}",
                path, taken_at, held_now, after, marked
            );
        }
    }
    let name = "the other free paths return such a block";
    if why.is_empty() {
        test_pass(name);
    } else {
        test_fail(name, &why);
    }

    let name = "a second free of the block is refused";
    keep_drained(&mut held);
    let (raw, layout) = raw_block();
    let held_now = live();
    let marked = block_frame(raw as usize);
    dealloc_direct(raw, layout);
    let at = live();
    dealloc_direct(raw, layout);
    dealloc_untracked_pub(raw, layout);
    defer_dealloc(raw as usize, layout);
    let now = live();
    if !(marked && at.0 < held_now.0 && !block_frame(raw as usize)) || now.0 != at.0 {
        test_fail(
            name,
            &alloc::format!(
                "marked {}, the counts around the free {} and after the stale frees {}",
                marked,
                counts(held_now, at),
                counts(at, now)
            ),
        );
    } else {
        test_pass(name);
    }

    let name = "a pointer of the heap is not taken for one";
    let mut v: Vec<u8> = alloc::vec![0u8; 8192];
    let refused = !page_block::free(v.as_mut_ptr(), 1);
    v[..].fill(9);
    if in_heap_or_slab(v.as_mut_ptr() as usize) && refused && v[8191] == 9 {
        test_pass(name);
    } else {
        test_fail(name, "a heap pointer was taken for a block of the page allocator");
    }
    drop(v);

    let name = "a block is told from its inside, and nothing else is";
    keep_drained(&mut held);
    let mut v: Vec<u8> = alloc::vec![0u8; BLOCK];
    let p = v.as_mut_ptr() as usize;
    static OUTSIDE: u64 = 0;
    let told = (
        page_block::holds(p),
        page_block::holds(p + BLOCK - 1),
        page_block::holds(p + 12345),
        page_block::holds(&OUTSIDE as *const u64 as usize),
        page_block::holds(0),
        in_heap_or_slab(p),
    );
    if told == (true, true, true, false, false, false) {
        test_pass(name);
    } else {
        test_fail(
            name,
            &alloc::format!(
                "block {:#x}: inside {:?}, last byte {:?}, middle {:?}, a kernel static {:?}, zero {:?}, in the heap or slab {:?}",
                p, told.0, told.1, told.2, told.3, told.4, told.5
            ),
        );
    }
    drop(v);

    give_back(held);
    let name = "the blocks the setup took are back in the heap";
    if high_orders_free() > 0 {
        test_pass(name);
    } else {
        test_fail(name, "the heap has no large block after they were given back");
    }
}
