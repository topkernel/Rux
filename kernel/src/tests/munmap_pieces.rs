//! The teardown of a mapping costs what its page tables hold, not what
//! its range spans.
//!
//! Regression (LTP mallocstress, 2026-12-19): a munmap paid one
//! writer-lock cycle, one remove and re-add in the VMA tree and one
//! reschedule point per 256 pages of its range, as soon as one page of
//! the range had page-table state. The C library's allocator maps a
//! block of the size it is asked for and unmaps it on free, so the
//! test, which frees blocks of up to terabytes of which one word was
//! written, did not end: 324 ms for 1.2 TB, 16 s for 62 TB. The
//! reference walks its page tables and steps over what an absent entry
//! of an upper level covers.
//!
//! x86_64: page tables built here from allocated pages under an address
//! space that is never loaded into a CPU. Two pages, one at 8 GiB and
//! one 200 GiB further (two second-level slots of one first-level
//! slot), stand for the state; everything between them carries none.

#![cfg(feature = "x86_64")]

use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::arch::mm::mm_ops::{create_user_address_space, map_user_region};
use crate::arch::mm::unsafe_edges::PtTable;
use crate::mm::mm_struct::MmStruct;
use crate::mm::page::{PAGE_SIZE, VirtAddr as PageVirtAddr};
use crate::mm::page_alloc::get_zeroed_page;
use crate::mm::zone::GfpFlags;

const GROUP: &str = "the pieces of a mapping's teardown";
/// 8 GiB: above every cloned low identity or device subtree.
const BASE: usize = 0x2_0000_0000;
/// 200 GiB further: another second-level slot of the same first-level
/// slot.
const FAR: usize = 200 << 30;
/// 64 TiB: the first half of an absent run of first-level slots.
const HIGH: usize = 64 << 40;
const GB: usize = 1 << 30;

/// The raw leaf entry of `va` in the tree rooted at `root_ppn`: every
/// table on the way down exists.
fn leaf_raw(root_ppn: u64, va: usize) -> Option<u64> {
    let mut table = PtTable::from_phys(root_ppn << 12)?;
    for shift in [39u64, 30, 21] {
        let entry = table.get(((va as u64 >> shift) & 0x1FF) as usize);
        table = PtTable::from_phys(entry.ppn() << 12)?;
    }
    Some(table.get_raw(((va as u64 >> 12) & 0x1FF) as usize))
}

pub fn test_munmap_pieces() {
    test_group_start(GROUP);

    use crate::arch::mm::PageTableEntry;

    let Some(root_ppn) = create_user_address_space() else {
        test_skip(GROUP, "no address-space allocator in test context");
        return;
    };
    // The tree has an owner from here: its drop releases the tree and
    // every page still mapped into it.
    let mm = MmStruct::new_user(root_ppn);
    let flags = PageTableEntry::V
        | PageTableEntry::R
        | PageTableEntry::W
        | PageTableEntry::U
        | PageTableEntry::A
        | PageTableEntry::D;

    let near = get_zeroed_page(GfpFlags::GFP_KERNEL);
    let far = get_zeroed_page(GfpFlags::GFP_KERNEL);
    if near == 0 || far == 0 {
        test_skip(GROUP, "no page for the two mapped pages");
        return;
    }
    for (va, phys) in [(BASE, near), (BASE + FAR, far)] {
        map_user_region(root_ppn, va as u64, phys as u64, PAGE_SIZE as u64, flags);
    }
    let mapped = [(BASE, near), (BASE + FAR, far)]
        .iter()
        .all(|&(va, phys)| {
            leaf_raw(root_ppn, va)
                .is_some_and(|raw| PageTableEntry::from_bits(raw).ppn() == (phys >> 12) as u64)
        });
    if !mapped {
        test_skip(GROUP, "the two pages did not map");
        return;
    }

    // 1. Where the page-table state of a range is.
    let scan = mm.pte_state_at(BASE + PAGE_SIZE, FAR - PAGE_SIZE, false) == None
        && mm.pte_state_at(BASE, FAR, false) == Some(BASE)
        && mm.pte_state_at(BASE + PAGE_SIZE, FAR + PAGE_SIZE, false) == Some(BASE + FAR)
        && mm.pte_state_at(BASE, PAGE_SIZE, false) == Some(BASE);

    // 2. An absent first-level entry covers its whole 512 GB slot: the
    //    upper half of the user range is one step per slot. (A tree
    //    that carries something up there is not this test's tree.)
    let root = PtTable::from_phys(root_ppn << 12);
    let high_absent = root.is_some_and(|t| {
        let first = t.get((HIGH >> 39) as usize);
        let last = t.get(((HIGH + 64 * GB - 1) >> 39) as usize);
        !first.is_valid() && !last.is_valid()
    });
    let high_scan = !high_absent
        || (mm.pte_state_at(HIGH, 64 * GB, false) == None
            && mm.range_is_pte_empty(HIGH, 64 * GB, false));

    // 3. The pieces: 256 pages while the state is where the piece
    //    starts, up to where it resumes behind a stretch without it.
    let chunk = 256 * PAGE_SIZE;
    let pieces = mm.next_piece_end(BASE, BASE + chunk) == BASE + chunk
        && mm.next_piece_end(BASE, BASE + GB) == BASE + GB
        && mm.next_piece_end(BASE + 100 * GB, BASE + FAR + GB) == BASE + FAR
        && mm.next_piece_end(BASE + FAR - chunk, BASE + FAR + GB) == BASE + FAR
        && mm.next_piece_end(BASE + FAR - 3 * PAGE_SIZE, BASE + FAR + GB)
            == BASE + FAR + GB;

    // 4. The zap of a long stretch reaches the page behind the empty
    //    part and leaves the one before it.
    let zapped = mm
        .unmap_pages(PageVirtAddr::new(BASE + PAGE_SIZE), FAR, true, false)
        .is_ok()
        && leaf_raw(root_ppn, BASE + FAR) == Some(0)
        && leaf_raw(root_ppn, BASE) != Some(0)
        // The stretch carries no state any more, and a second pass
        // over the same range changes nothing.
        && mm.pte_state_at(BASE + PAGE_SIZE, FAR + PAGE_SIZE, false) == None
        && mm
            .unmap_pages(PageVirtAddr::new(BASE + PAGE_SIZE), FAR + PAGE_SIZE, true, false)
            .is_ok()
        && leaf_raw(root_ppn, BASE) != Some(0);

    if scan && high_scan && pieces && zapped {
        test_pass("the teardown's scan, pieces and zap follow the page tables");
    } else {
        test_fail(
            GROUP,
            &alloc::format!(
                "scan={} high_scan={} (absent {}) pieces={} zapped={}",
                scan,
                high_scan,
                high_absent,
                pieces,
                zapped
            ),
        );
    }
}
