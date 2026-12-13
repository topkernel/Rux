//! `__GFP_ZERO`: the page allocator hands back the block zeroed.
//!
//! Regression: the flag was defined, named in the allocation trace event
//! and ignored. Every caller that asked for zeroed pages got the block
//! with its previous owner's bytes in it.

use super::{test_fail, test_pass, test_skip, test_group_start};

/// Bytes in the block under test (order 4).
const BLOCK: usize = 64 * 1024;
const PAGES: usize = BLOCK / 4096;

/// Whether every byte of the block at `phys` equals `byte`.
fn block_is(phys: usize, byte: u8) -> bool {
    (0..PAGES).all(|i| {
        let virt = crate::arch::mm::phys_to_virt(crate::arch::mm::PhysAddr::new(
            (phys + i * 4096) as u64,
        ));
        crate::mm::edges::page_slice_mut(virt.0 as usize)
            .iter()
            .all(|&b| b == byte)
    })
}

fn fill(phys: usize, byte: u8) {
    for i in 0..PAGES {
        let virt = crate::arch::mm::phys_to_virt(crate::arch::mm::PhysAddr::new(
            (phys + i * 4096) as u64,
        ));
        crate::mm::edges::page_slice_mut(virt.0 as usize).fill(byte);
    }
}

pub fn test_gfp_zero() {
    test_group_start("__GFP_ZERO");

    use crate::mm::page_alloc::{alloc_pages, free_pages};
    use crate::mm::zone::GfpFlags;

    // Take order-4 blocks until two are buddies. A freed block cannot
    // merge while its buddy is allocated, so the first of the pair goes
    // back onto its free list as itself and is the next order-4 block
    // handed out: the block checked below is the one dirtied here.
    let zeroed = GfpFlags(GfpFlags::GFP_KERNEL.0 | GfpFlags::__GFP_ZERO.0);
    let mut held: alloc::vec::Vec<usize> = alloc::vec::Vec::new();
    let mut pair = None;
    for _ in 0..512 {
        let block = alloc_pages(GfpFlags::GFP_KERNEL, 4);
        if block == 0 {
            break;
        }
        if let Some(buddy) = held.iter().copied().find(|&b| b ^ block == BLOCK) {
            pair = Some((buddy, block));
            break;
        }
        held.push(block);
    }
    let Some((dirty, _buddy)) = pair else {
        for block in held {
            free_pages(block, 4);
        }
        test_skip("__GFP_ZERO", "no pair of buddy blocks in test context");
        return;
    };

    // 1. Without the flag the block carries what its previous owner left.
    fill(dirty, 0x5A);
    free_pages(dirty, 4);
    let plain = alloc_pages(GfpFlags::GFP_KERNEL, 4);
    let same_block = plain == dirty;
    let kept = plain != 0 && block_is(plain, 0x5A);
    if plain != 0 {
        fill(plain, 0x5A);
        free_pages(plain, 4);
    }

    // 2. With the flag the same block comes back zeroed.
    let block = alloc_pages(zeroed, 4);
    let zero = block != 0 && block_is(block, 0);
    if block != 0 {
        free_pages(block, 4);
    }

    // 3. A higher order is zeroed whole.
    let big = alloc_pages(zeroed, 6);
    let big_zero = big != 0 && {
        let all = (0..64).all(|i| {
            let virt = crate::arch::mm::phys_to_virt(crate::arch::mm::PhysAddr::new(
                (big + i * 4096) as u64,
            ));
            crate::mm::edges::page_slice_mut(virt.0 as usize).iter().all(|&b| b == 0)
        });
        free_pages(big, 6);
        all
    };

    // 4. One page, as the demand path asks for it.
    let one = alloc_pages(zeroed, 0);
    let one_zero = one != 0 && {
        let virt = crate::arch::mm::phys_to_virt(crate::arch::mm::PhysAddr::new(one as u64));
        let all = crate::mm::edges::page_slice_mut(virt.0 as usize).iter().all(|&b| b == 0);
        free_pages(one, 0);
        all
    };

    for block in held {
        free_pages(block, 4);
    }

    if same_block && kept && zero && big_zero && one_zero {
        test_pass("a block allocated with __GFP_ZERO is zeroed, whole");
    } else {
        test_fail(
            "__GFP_ZERO",
            &alloc::format!(
                "same_block={} kept={} zero={} big_zero={} one_zero={}",
                same_block, kept, zero, big_zero, one_zero
            ),
        );
    }
}
