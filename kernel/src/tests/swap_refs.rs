//! Swap slot references: one per page-table entry that holds the
//! slot's swap entry.
//!
//! Regression for the fork that skipped every non-present PTE: a child
//! of a process with pages in swap got blank pages where the parent
//! kept its data, and a slot was released by the first of several
//! entries that referenced it. Slots carry a reference count since (the
//! reference's swap_map[]); this pins its arithmetic on the boot swap
//! device. Only the slot table is exercised — no page is written.

use crate::mm::swap::{swap_alloc_slot, swap_duplicate, swap_free_slot, swap_slot_refs, swap_stats};
use super::{test_pass, test_fail, test_skip, test_group_start};

pub fn test_swap_slot_refs() {
    test_group_start("swap slot references");

    let (ty, off) = match swap_alloc_slot() {
        Some(s) => s,
        None => {
            test_skip("swap slot references", "no swap slot available");
            return;
        }
    };
    // The slot is ours alone: the reference the allocation carries.
    let alone = swap_slot_refs(ty, off) == 1;

    // 1. Every PTE that takes the entry adds one reference (fork copying
    //    a swapped-out page, a swap-out that replaced several PTEs).
    let added = swap_duplicate(ty, off) && swap_duplicate(ty, off) && swap_duplicate(ty, off);
    let four = swap_slot_refs(ty, off) == 4;

    // 2. A reference is dropped per entry that goes away (swap-in,
    //    munmap, exit); the slot stays allocated for the others.
    swap_free_slot(ty, off);
    swap_free_slot(ty, off);
    swap_free_slot(ty, off);
    let last_stays = swap_slot_refs(ty, off) == 1;

    // 3. The last reference releases the slot; a further release is a
    //    no-op (the free count does not move twice).
    swap_free_slot(ty, off);
    let released = swap_slot_refs(ty, off) == 0;
    let free_before = swap_stats().swap_free;
    swap_free_slot(ty, off);
    let idempotent = swap_slot_refs(ty, off) == 0 && swap_stats().swap_free == free_before;

    // 4. A released slot takes no reference: an entry that still names
    //    it is stale and must not be copied anywhere (swap_duplicate
    //    says so; fork fails instead of handing out a blank page).
    let stale_refused = !swap_duplicate(ty, off) && swap_slot_refs(ty, off) == 0;

    // 5. A page shared by many processes (a parent and hundreds of
    //    children that inherited the mapping) takes that many
    //    references: there is no ceiling a PTE can fail to get past.
    let shared = match swap_alloc_slot() {
        Some((t2, o2)) => {
            let mut all = true;
            for _ in 0..1000 {
                all &= swap_duplicate(t2, o2);
            }
            let many = all && swap_slot_refs(t2, o2) == 1001;
            for _ in 0..1000 {
                swap_free_slot(t2, o2);
            }
            many && swap_slot_refs(t2, o2) == 1 && {
                swap_free_slot(t2, o2);
                swap_slot_refs(t2, o2) == 0
            }
        }
        None => false,
    };

    if alone && added && four && last_stays && released && idempotent && stale_refused && shared {
        test_pass("a swap slot carries one reference per entry and is released with the last");
    } else {
        test_fail(
            "swap slot references",
            &alloc::format!(
                "alone={} added={} four={} last_stays={} released={} idempotent={} stale_refused={} shared={}",
                alone, added, four, last_stays, released, idempotent, stale_refused, shared
            ),
        );
    }
}
