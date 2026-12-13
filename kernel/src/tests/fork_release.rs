//! A page-table copy that stops releases the part of the child's tree it
//! had built.
//!
//! Regression: a failure inside the fork's page-table copy after the
//! child's root was allocated returned without releasing the partial
//! tree. The references the copy had taken on the parent's pages, the
//! page-cache pins, the swap slot references and the page-table pages
//! stayed taken, so a fork that failed for want of memory under memory
//! pressure made the pressure worse, on every fork.
//!
//! The failure is driven with a stale swap entry, an entry that names a
//! slot carrying no reference: the copy stops at it (the reference's
//! copy_page_range fails the fork when swap_duplicate() reports one),
//! after every page below it was copied.

use super::{test_fail, test_pass, test_skip, test_group_start};

/// Leaf tables of the parent's tree: one page in each, one gigabyte
/// apart. A tree with 64 tables exercises the upper levels too (one
/// table per level per gigabyte on the four-level architectures).
const TABLES: u64 = 64;
/// 8 GiB: user space on every architecture, above every cloned low
/// identity or device subtree.
const BASE: u64 = 0x2_0000_0000;

/// Frames that carry a live page-table stamp.
fn page_table_frames() -> usize {
    use crate::arch::mm::mmu_init::PT_LEDGER;
    #[cfg(feature = "aarch64")]
    {
        PT_LEDGER.live_count()
    }
    #[cfg(not(feature = "aarch64"))]
    {
        crate::arch::mm::mmu_init::PtLedger::live_count()
    }
}

/// The leaf table of `va` in the tree rooted at `root_ppn`, and the
/// index of `va`'s entry in it. Every table on the way down exists: the
/// address was mapped first.
fn leaf_table(root_ppn: u64, va: u64) -> Option<(crate::arch::mm::unsafe_edges::PtTable, usize)> {
    // riscv64 is 9-9-12; x86_64 and aarch64 are 9-9-9-12.
    #[cfg(feature = "riscv64")]
    let shifts: [u64; 2] = [30, 21];
    #[cfg(not(feature = "riscv64"))]
    let shifts: [u64; 3] = [39, 30, 21];

    use crate::arch::mm::unsafe_edges::PtTable;
    let mut table = PtTable::from_phys(root_ppn << 12)?;
    for shift in shifts {
        let entry = table.get(((va >> shift) & 0x1FF) as usize);
        table = PtTable::from_phys(entry.ppn() << 12)?;
    }
    Some((table, ((va >> 12) & 0x1FF) as usize))
}

/// The page at `phys`: its reference count and its map count.
fn counts(phys: usize) -> (i32, i32) {
    use crate::mm::page_desc::page_desc;
    page_desc(phys >> 12).map_or((-1, -1), |page| (page.refcount(), page.mapcount()))
}

pub fn test_fork_copy_release() {
    test_group_start("fork copy failure");

    use crate::arch::mm::PageTableEntry;
    use crate::arch::mm::mm_ops::{create_user_address_space, map_user_region};
    use crate::mm::mm_struct::MmStruct;
    use crate::mm::page_alloc::{free_page, get_zeroed_page};
    use crate::mm::zone::GfpFlags;

    let Some(root_ppn) = create_user_address_space() else {
        test_skip("fork copy failure", "no address-space allocator in test context");
        return;
    };

    // The parent: one private, writable page in each leaf table. The tree
    // has an owner from here: its drop releases the tree and every page
    // mapped into it.
    let parent = MmStruct::new_user(root_ppn);
    let flags = PageTableEntry::V
        | PageTableEntry::R
        | PageTableEntry::W
        | PageTableEntry::U
        | PageTableEntry::A
        | PageTableEntry::D;
    let mut pages = [0usize; TABLES as usize];
    let mut ok = true;
    for (i, phys) in pages.iter_mut().enumerate() {
        let page = get_zeroed_page(GfpFlags::GFP_KERNEL);
        *phys = page;
        if page == 0 {
            ok = false;
            break;
        }
        let va = BASE + ((i as u64) << 30);
        map_user_region(
            root_ppn,
            va,
            page as u64,
            crate::mm::PAGE_SIZE as u64,
            flags,
        );
        let installed = leaf_table(root_ppn, va).is_some_and(|(table, idx)| {
            let entry = table.get(idx);
            entry.is_valid() && entry.ppn() == (page >> 12) as u64
        });
        if !installed {
            free_page(page);
            *phys = 0;
            ok = false;
            break;
        }
    }
    if !ok {
        test_skip(
            "fork copy failure",
            "no page or table for the parent's tree",
        );
        return;
    }
    let before: [(i32, i32); TABLES as usize] = pages.map(counts);
    // Allocated once and mapped nowhere: the map count's -1.
    let alone = before
        .iter()
        .all(|&(r, m)| r == 1 && m == crate::mm::page_desc::PAGE_MAPCOUNT_BIAS);

    // The stale entry, in the last leaf table: the copy reaches it after
    // the 64 pages. Type 3 is a swap device that does not exist, so the
    // slot carries no reference whatever the boot swap device holds.
    let stale_va = BASE + ((TABLES - 1) << 30) + crate::mm::PAGE_SIZE as u64;
    let stale_written = match leaf_table(root_ppn, stale_va) {
        Some((table, idx)) => {
            table.set(
                idx,
                PageTableEntry::from_bits(crate::mm::swap::make_swap_entry(3, 0)),
            );
            true
        }
        None => false,
    };

    let tables_before = page_table_frames();

    // 1. The copy stops at the stale entry: the fork fails.
    let failed = stale_written && parent.fork().is_err();

    // 2. Nothing of the part it built stays: the page references and the
    //    map counts it took are gone, and the page-table pages returned.
    let refs_released = pages.map(counts) == before;
    let tables_released = page_table_frames() == tables_before;

    // 3. The parent is intact: without the stale entry the copy runs to
    //    the end, the child carries every page, and its exit releases
    //    the child's tree.
    let mut intact = false;
    if stale_written {
        if let Some((table, idx)) = leaf_table(root_ppn, stale_va) {
            table.set(idx, PageTableEntry::from_bits(0));
        }
        if let Ok(child) = parent.fork() {
            let shared = pages
                .iter()
                .zip(before)
                .all(|(&phys, (r, m))| counts(phys) == (r + 1, m + 1));
            let tables_taken = page_table_frames() > tables_before;
            drop(child);
            intact = shared
                && tables_taken
                && pages.map(counts) == before
                && page_table_frames() == tables_before;
        }
    }

    if alone && failed && refs_released && tables_released && intact {
        test_pass("a page-table copy that stops releases the part of the child's tree it built");
    } else {
        test_fail(
            "fork copy failure",
            &alloc::format!(
                "alone={} failed={} refs_released={} tables_released={} intact={} (tables {} before, {} after the failed fork)",
                alone, failed, refs_released, tables_released, intact, tables_before, page_table_frames(),
            ),
        );
    }
}
