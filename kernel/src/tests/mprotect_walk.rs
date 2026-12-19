//! mprotect's walk skips what an absent upper level covers.
//!
//! x86_64: the walk is `arch::mm::mm_ops::mprotect_step`, driven over
//! page tables built here from zeroed frames. The per-page walk it
//! replaces read four table entries per 4 KiB of the range, under the
//! PTE lock with interrupts off: 214 ms for 1 TB that was never
//! touched (the allocator's large blocks reserve such ranges and
//! protect their front; LTP mallocstress did not end).

#![cfg(feature = "x86_64")]

use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::arch::mm::memory_layout::{PMD_SIZE, PUD_SIZE};
use crate::arch::mm::mm_ops::{mprotect_pte_range, mprotect_step};
use crate::arch::mm::pagetable::PageTableEntry;
use crate::arch::x86_64::mm::unsafe_edges::PtTable;
use crate::mm::page_alloc::{alloc_pages, free_page};
use crate::mm::zone::GfpFlags;

const GROUP: &str = "mprotect's walk";
const PAGE: u64 = 4096;
const READ: u32 = 0x1;
const READ_WRITE: u32 = 0x3;

/// A zeroed frame as a page table: its page number and the handle.
fn table() -> Option<(u64, PtTable)> {
    let phys = alloc_pages(GfpFlags::GFP_KERNEL, 0);
    if phys == 0 {
        return None;
    }
    let t = PtTable::from_phys(phys as u64)?;
    t.zero_entries();
    Some(((phys as u64) >> 12, t))
}

/// A frame for a data page: its page number.
fn data_page() -> Option<u64> {
    let phys = alloc_pages(GfpFlags::GFP_KERNEL, 0);
    (phys != 0).then(|| (phys as u64) >> 12)
}

fn check(name: &str, ok: bool) {
    if ok {
        test_pass(name);
    } else {
        test_fail(name, "the walk answered differently");
    }
}

pub fn test_mprotect_walk() {
    test_group_start(GROUP);

    // root[0] → pud[0] → pmd[0] → pt (two data pages) and
    // pmd[300] → pt2 (one data page at its last entry). Every other
    // entry of every table stays absent.
    let (root, r) = match table() {
        Some(x) => x,
        None => {
            test_skip(GROUP, "no frame for a table");
            return;
        }
    };
    let Some((pud, u)) = table() else { return };
    let Some((pmd, d)) = table() else { return };
    let Some((pt, t)) = table() else { return };
    let Some((pt2, t2)) = table() else { return };
    let Some(a) = data_page() else { return };
    let Some(b) = data_page() else { return };
    let frames = [root, pud, pmd, pt, pt2, a, b];
    r.set(0, PageTableEntry::new_table(pud));
    u.set(0, PageTableEntry::new_table(pmd));
    d.set(0, PageTableEntry::new_table(pt));
    d.set(300, PageTableEntry::new_table(pt2));
    t.set(0, PageTableEntry::new_page_user(a));
    t.set(1, PageTableEntry::new_page_user(b));
    t2.set(511, PageTableEntry::new_page_user(b));

    // A present writable leaf is rewritten; the step is one page.
    let step = mprotect_step(root, 0, READ);
    check(
        "a writable leaf becomes read-only and the step is one page",
        step == 1 && t.get(0).is_valid() && !t.get(0).is_writable(),
    );

    // A leaf that is not there: one page, the neighbor keeps its bits.
    let va = 7 * PAGE;
    check(
        "an absent leaf costs one page and touches nothing",
        mprotect_step(root, va, READ) == 1 && t.get(1).is_writable(),
    );

    // An absent entry of the third level covers the rest of its 2 MB
    // slot: from the start of the slot the whole slot, from five pages
    // in what is left of it.
    let second_slot = PMD_SIZE;
    check(
        "an absent third-level entry skips its slot",
        mprotect_step(root, second_slot, READ) == PMD_SIZE / PAGE,
    );
    check(
        "the skip ends at the slot's edge",
        mprotect_step(root, second_slot + 5 * PAGE, READ) == PMD_SIZE / PAGE - 5,
    );

    // The second table sits 300 slots up; its last entry is reached.
    let far = 300 * PMD_SIZE + 511 * PAGE;
    check(
        "a leaf beyond the absent slots is rewritten",
        mprotect_step(root, far, READ) == 1 && !t2.get(511).is_writable(),
    );

    // An absent entry of the second level covers its 1 GB slot, one of
    // the first level its 512 GB slot.
    check(
        "an absent second-level entry skips its slot",
        mprotect_step(root, PUD_SIZE + 17 * PAGE, READ) == PUD_SIZE / PAGE - 17,
    );
    check(
        "an absent first-level entry skips its slot",
        mprotect_step(root, 512 * PUD_SIZE, READ) == 512 * PUD_SIZE / PAGE,
    );

    // The walk over a range that spans the absent slots: every present
    // leaf of it is rewritten, the rest is left as it was.
    t.set(0, PageTableEntry::new_page_user(a));
    mprotect_pte_range(root, 0, 300 * (PMD_SIZE / PAGE) + 512, READ);
    check(
        "the walk over the range rewrites every present leaf",
        !t.get(0).is_writable() && !t.get(1).is_writable() && !t2.get(511).is_writable(),
    );
    mprotect_pte_range(root, 0, 512, READ_WRITE);
    check(
        "the walk grants the protection it is given",
        t.get(0).is_writable() && t.get(1).is_writable() && !t2.get(511).is_writable(),
    );
    check(
        "the absent entries stay absent",
        t2.get(0).bits() == 0 && d.get(1).bits() == 0 && u.get(1).bits() == 0 && r.get(1).bits() == 0,
    );

    for f in frames {
        free_page((f << 12) as usize);
    }
}
